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
        None,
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
    session.surface = crate::session::AgentSessionSurface::Unknown;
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
                    covered_start_index: 0,
                    summary_omitted_through_index: None,
                    covered_message_count: 1,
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
            tools: Default::default(),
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
        None,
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
        None,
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
        None,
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
        None,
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
        crate::MIN_MODEL_CONTEXT_TOKENS,
        0,
    )
    .unwrap();
    ai_session.model_context_state = crate::model_context::ModelContextState {
        schema_version: crate::model_context::MODEL_CONTEXT_STATE_SCHEMA_VERSION,
        entries: vec![crate::model_context::ModelContextEntry {
            policy_key: policy.key(),
            floor_group_head_message_id: None,
            floor_after_group_head_message_id: None,
            tools: Default::default(),
            last_used_session_version: 1,
            checkpoint: Some(crate::model_context::ContextCheckpoint::V1(
                crate::model_context::ContextCheckpointV1 {
                    generation: 1,
                    policy_key: policy.key(),
                    creation_policy: policy.clone(),
                    covered_from_message_id: "u1".into(),
                    covered_through_message_id: "u1".into(),
                    summary_omitted_through_message_id: None,
                    covered_start_index: 0,
                    summary_omitted_through_index: None,
                    covered_message_count: 1,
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
            None,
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
        None,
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

struct EgressPolicyModel {
    inner: ScriptModel,
    policy: Option<crate::model_egress::ModelEgressPolicy>,
}

#[async_trait(?Send)]
impl ModelSeam for EgressPolicyModel {
    fn model_output_token_limit(&self, request: &ModelRequest) -> Result<i64, AgentError> {
        self.inner.model_output_token_limit(request)
    }

    fn model_egress_policy(
        &self,
    ) -> Result<Option<crate::model_egress::ModelEgressPolicy>, AgentError> {
        Ok(self.policy.clone())
    }

    async fn context_policy(
        &self,
        requirements: crate::model_capability::ModelRequirements,
    ) -> Result<crate::model_context::PinnedContextPolicy, AgentError> {
        self.inner.context_policy(requirements).await
    }

    async fn call(
        &self,
        request: ModelRequest,
        sink: &mut dyn TurnSink,
    ) -> Result<ModelTurn, AgentError> {
        self.inner.call(request, sink).await
    }
}

fn egress_policy(
    now_unix_ms: u64,
    connection_id: &str,
    model_id: &str,
) -> crate::model_egress::ModelEgressPolicy {
    crate::model_egress::ModelEgressPolicy {
        destination: desk_agent_protocol::data_lineage::DestinationIdentity::Model {
            connection_id: connection_id.into(),
            connection_revision: 1,
            model_id: model_id.into(),
            profile_revision: 1,
        },
        selected_source_tools: [crate::tool_names::READ_CURRENT_SCREEN.to_owned()]
            .into_iter()
            .collect(),
        export_authorization_id: "send".into(),
        now_unix_ms,
        byte_cap: crate::sink_authorizer::MAX_SINK_BYTES,
        permission_resume: false,
    }
}

fn prepared_image_attachment(
    session: &mut PersistedAgentSession,
    policy: &crate::model_egress::ModelEgressPolicy,
    attachment_id: &str,
    tool_call_id: &str,
    pixel_len: usize,
    text_body: &str,
) -> crate::conversation_attachment::batch::PreparedAttachment {
    use base64::Engine as _;
    use desk_agent_protocol::data_lineage::*;
    use desk_agent_protocol::visual_evidence::{
        VisualEvidenceFrame, VisualEvidencePhase, VisualEvidenceStatus,
    };

    let mut pixels = vec![0x42u8; pixel_len];
    if pixels.len() >= 4 {
        pixels[..4].copy_from_slice(&[0xFF, 0xD8, 0xFF, 0xE0]);
    }
    let data_url = format!(
        "data:image/jpeg;base64,{}",
        base64::engine::general_purpose::STANDARD.encode(&pixels)
    );
    let mut source_message =
        ChatMessage::tool_result("src-img", tool_call_id, text_body).with_image(data_url);
    let payload = crate::model_egress::message_content_bytes(&source_message).unwrap();
    let digest = format!("{:x}", sha2::Sha256::digest(&pixels));
    let mut src_env = DataEnvelope {
        schema_version: DATA_ENVELOPE_SCHEMA_VERSION,
        envelope_id: format!("env-{attachment_id}"),
        content: ContentRef::EphemeralObservation {
            observation_id: format!("obs-{attachment_id}"),
            size_bytes: payload.len() as u64,
            expires_at_unix_ms: 600_000,
        },
        provenance: DataProvenance {
            source_provider_id: "screen.current".into(),
            source_tool_name: crate::tool_names::READ_CURRENT_SCREEN.into(),
            source_object_id: Some(session.device_id.clone()),
            source_envelope_ids: vec![],
        },
        sensitivity: Sensitivity::Sensitive,
        allowed_destinations: vec![],
        retention: RetentionBoundary {
            expires_at_unix_ms: None,
            delete_with_run: true,
        },
    };
    src_env.content = ContentRef::EphemeralObservation {
        observation_id: format!("obs-{attachment_id}"),
        size_bytes: payload.len() as u64,
        expires_at_unix_ms: 600_000,
    };
    source_message.data_envelope = Some(src_env);

    // Prepare with a temporary conversation containing `source_message` so
    // `ImageAttachment::prepare` authorizes and exports its gateway envelope cleanly.
    let mut prep_session = session.clone();
    prep_session.conversation.push(source_message);
    let frame = VisualEvidenceFrame {
        schema_version: desk_agent_protocol::visual_evidence::VISUAL_EVIDENCE_SCHEMA_VERSION,
        evidence_id: attachment_id.into(),
        conversation_id: session.conversation_id.clone(),
        device_id: session.device_id.clone(),
        turn_id: session
            .current_turn_id
            .clone()
            .unwrap_or_else(|| "turn".into()),
        tool_call_id: tool_call_id.into(),
        focus_input_revision: session.input_revision,
        captured_at_unix_ms: 300_000,
        frame_id: "frame-1".into(),
        phase: VisualEvidencePhase::Observation,
        status: VisualEvidenceStatus::Available,
        content: None,
        digest_sha256: Some(digest),
        media_type: Some("image/jpeg".into()),
        size_bytes: pixels.len() as u64,
        preview_data_url: None,
        frame_observation: None,
        display_summary: Some("screen".into()),
        application_summary: None,
        expires_at_unix_ms: None,
    };
    let (prepared, raw) =
        crate::conversation_image::ImageAttachment::prepare(&prep_session, &frame, Some(policy))
            .unwrap();
    prepared.attachment_record(session, &raw).unwrap()
}

fn push_read_attachment_call(
    session: &mut PersistedAgentSession,
    producer_id: &str,
    call_id: &str,
    attachment_id: &str,
) -> ToolCall {
    let mut call = read(
        call_id,
        crate::conversation_attachment::READ_ATTACHMENT_TOOL,
    );
    call.arguments_json = serde_json::json!({ "attachment_id": attachment_id }).to_string();
    session.conversation.push(ChatMessage::agent_tool_calls(
        producer_id,
        "",
        vec![ToolCallRef {
            id: call.id.clone(),
            name: call.name.clone(),
            arguments_json: call.arguments_json.clone(),
        }],
    ));
    call
}

#[tokio::test]
async fn image_attachment_reads_large_jpeg_under_32k_limit_and_replays_cleanly_after_strip() {
    let policy = egress_policy(300_000, "test", "test-model");
    for pixel_len in [90_000usize, crate::image_input::MAX_IMAGE_DECODED_BYTES] {
        let mut session = personal_session("actor", "root", "device");
        let part = prepared_image_attachment(
            &mut session,
            &policy,
            "att-img",
            "src-screen-call",
            pixel_len,
            r#"{"ReadContext":{"ScreenCaptureCurrent":{"width":1920,"height":1080}}}"#,
        );
        let store = MemSession {
            attachment: Some(part),
            ..Default::default()
        };
        let model = EgressPolicyModel {
            inner: model(),
            policy: Some(policy.clone()),
        };
        let tools = tools();
        let clock = || "2026-10-20T00:00:00Z".into();
        let deps = deps(&store, &model, &tools, &[], &clock);
        let obs = crate::model_observability::tool::ToolObservation::default();
        let call = push_read_attachment_call(&mut session, "prod-1", "call-img-1", "att-img");
        let mut attachment_budget = 32_768;

        let res = accounting::dispatch_legacy(
            None,
            &deps,
            &mut session,
            &call,
            "prod-1",
            "res-img-1".into(),
            None,
            &mut attachment_budget,
            &obs,
        )
        .await
        .unwrap();
        assert!(res.ok);
        assert!(!res.replayed);
        assert!(!res.message.image_data_urls.is_empty());
        let expected_settled =
            u64::from(serialized_tool_response_bytes(&call.id, &res.message.text, None).unwrap());
        let budget = &session.agent_data.as_ref().unwrap().retrieval_budget;
        assert_eq!(budget.read_calls, 1);
        assert_eq!(budget.read_bytes, expected_settled);
        assert!(expected_settled < 32_768);
        let expected_cost = crate::trim::model_context_cost(&res.message);
        assert_eq!(attachment_budget, 32_768 - expected_cost);

        // Emulate `step_calls.rs`: append message and run `retain_latest_session_image`,
        // then verify `Settled` replay returns the committed message without re-reading or re-billing.
        session.conversation.push(*res.message);
        crate::image_input::retain_latest_session_image(&mut session.conversation).unwrap();
        let replay_same = accounting::dispatch_legacy(
            None,
            &deps,
            &mut session,
            &call,
            "prod-1",
            "res-img-dup".into(),
            None,
            &mut attachment_budget,
            &obs,
        )
        .await
        .unwrap();
        assert!(replay_same.ok);
        assert!(replay_same.replayed);
        assert!(!replay_same.message.image_data_urls.is_empty());
        assert_eq!(
            session
                .agent_data
                .as_ref()
                .unwrap()
                .retrieval_budget
                .read_calls,
            1
        );
        assert_eq!(
            session
                .agent_data
                .as_ref()
                .unwrap()
                .retrieval_budget
                .read_bytes,
            expected_settled
        );

        // Strip pixels on turn settlement and replay again: must NOT resurrect pixels or re-bill.
        crate::image_input::strip_session_images(&mut session.conversation);
        let replay_stripped = accounting::dispatch_legacy(
            None,
            &deps,
            &mut session,
            &call,
            "prod-1",
            "res-img-dup2".into(),
            None,
            &mut attachment_budget,
            &obs,
        )
        .await
        .unwrap();
        assert!(replay_stripped.ok);
        assert!(replay_stripped.replayed);
        assert!(replay_stripped.message.image_data_urls.is_empty());
        assert_eq!(
            session
                .agent_data
                .as_ref()
                .unwrap()
                .retrieval_budget
                .read_calls,
            1
        );
        assert_eq!(
            session
                .agent_data
                .as_ref()
                .unwrap()
                .retrieval_budget
                .read_bytes,
            expected_settled
        );
    }
}

#[tokio::test]
async fn image_attachment_rejects_oversized_or_unauthorized_reads_and_keeps_text_full_frame() {
    let policy = egress_policy(300_000, "test", "test-model");
    // 1) 400,001 bytes exceeds MAX_IMAGE_DECODED_BYTES and fails preparation/verification.
    let mut session = personal_session("actor", "root", "device");
    let over_pixels = vec![0x42u8; crate::image_input::MAX_IMAGE_DECODED_BYTES + 1];
    assert!(
        crate::conversation_attachment::AttachmentMetadata {
            attachment_id: "att-over".into(),
            conversation_id: session.conversation_id.clone(),
            actor_id: session.actor_id.clone(),
            device_id: session.device_id.clone(),
            message_id: "m-over".into(),
            source: crate::conversation_attachment::AttachmentSource::ToolResult {
                tool_call_id: "src".into(),
            },
            part: "image".into(),
            kind: crate::conversation_attachment::ContentKind::Image,
            media_type: "image/jpeg".into(),
            original_bytes: over_pixels.len() as u64,
            size_bytes: over_pixels.len() as u64,
            source_truncated: false,
            storage_truncated: false,
            created_at_unix_ms: 1_000,
            last_accessed_at_unix_ms: 1_000,
            availability: crate::conversation_attachment::Availability::Available,
            image_source: None,
            source_envelope: None,
        }
        .verify(&over_pixels)
        .is_err()
    );

    // 2) Stored image authorized for model A cannot be read when egress policy targets model B.
    let part = prepared_image_attachment(
        &mut session,
        &policy,
        "att-auth",
        "src-auth",
        90_000,
        r#"{"ReadContext":{"ScreenCaptureCurrent":{"width":800,"height":600}}}"#,
    );
    let wrong_policy = egress_policy(300_000, "other-gateway", "other-model");
    let store = MemSession {
        attachment: Some(part),
        ..Default::default()
    };
    let model_wrong = EgressPolicyModel {
        inner: model(),
        policy: Some(wrong_policy),
    };
    let tools = tools();
    let clock = || "2026-10-20T00:00:00Z".into();
    let deps_wrong = deps(&store, &model_wrong, &tools, &[], &clock);
    let obs = crate::model_observability::tool::ToolObservation::default();
    let call_wrong =
        push_read_attachment_call(&mut session, "prod-wrong", "call-wrong", "att-auth");
    let err_res = accounting::dispatch_legacy(
        None,
        &deps_wrong,
        &mut session,
        &call_wrong,
        "prod-wrong",
        "res-wrong".into(),
        None,
        &mut 32_768,
        &obs,
    )
    .await
    .unwrap();
    assert!(!err_res.ok);
    assert!(err_res.message.image_data_urls.is_empty());
    assert!(err_res.message.text.contains("not authorized"));

    // 3) Text attachments still honor `response_bytes` strictly.
    let mut text_session = personal_session("actor", "root", "device");
    let mut text_env = part_envelope_for_text(&policy);
    let big_text = "alpha-beta-gamma-line\n".repeat(2_000);
    text_env.content = desk_agent_protocol::data_lineage::ContentRef::Artifact {
        artifact_id: "att-text".into(),
        sha256: format!("{:x}", sha2::Sha256::digest(big_text.as_bytes())),
        size_bytes: big_text.len() as u64,
        media_type: "text/plain".into(),
    };
    let text_meta = crate::conversation_attachment::AttachmentMetadata {
        attachment_id: "att-text".into(),
        conversation_id: text_session.conversation_id.clone(),
        actor_id: text_session.actor_id.clone(),
        device_id: text_session.device_id.clone(),
        message_id: "m-text".into(),
        source: crate::conversation_attachment::AttachmentSource::ToolResult {
            tool_call_id: "src-text".into(),
        },
        part: "result".into(),
        kind: crate::conversation_attachment::ContentKind::Text,
        media_type: "text/plain".into(),
        original_bytes: big_text.len() as u64,
        size_bytes: big_text.len() as u64,
        source_truncated: false,
        storage_truncated: false,
        created_at_unix_ms: 300_000,
        last_accessed_at_unix_ms: 300_000,
        availability: crate::conversation_attachment::Availability::Available,
        image_source: None,
        source_envelope: Some(text_env),
    };
    let text_store = MemSession {
        attachment: Some(crate::conversation_attachment::batch::PreparedAttachment {
            metadata: text_meta,
            content: big_text.into_bytes(),
        }),
        ..Default::default()
    };
    let model_ok = EgressPolicyModel {
        inner: model(),
        policy: Some(policy),
    };
    let deps_text = deps(&text_store, &model_ok, &tools, &[], &clock);
    let call_text =
        push_read_attachment_call(&mut text_session, "prod-text", "call-text", "att-text");
    let text_res = accounting::dispatch_legacy(
        None,
        &deps_text,
        &mut text_session,
        &call_text,
        "prod-text",
        "res-text".into(),
        None,
        &mut 64_000,
        &obs,
    )
    .await
    .unwrap();
    assert!(text_res.ok, "{}", text_res.message.text);
    let text_framed =
        serialized_tool_response_bytes(&call_text.id, &text_res.message.text, None).unwrap();
    assert!(text_framed <= 32_768);
}

fn part_envelope_for_text(
    policy: &crate::model_egress::ModelEgressPolicy,
) -> desk_agent_protocol::data_lineage::DataEnvelope {
    use desk_agent_protocol::data_lineage::*;
    DataEnvelope {
        schema_version: DATA_ENVELOPE_SCHEMA_VERSION,
        envelope_id: "env-text".into(),
        content: ContentRef::Artifact {
            artifact_id: "att-text".into(),
            sha256: "0".repeat(64),
            size_bytes: 0,
            media_type: "text/plain".into(),
        },
        provenance: DataProvenance {
            source_provider_id: "screen.current".into(),
            source_tool_name: crate::tool_names::READ_CURRENT_SCREEN.into(),
            source_object_id: Some("device".into()),
            source_envelope_ids: vec![],
        },
        sensitivity: Sensitivity::UserContent,
        allowed_destinations: vec![policy.destination.clone()],
        retention: RetentionBoundary {
            expires_at_unix_ms: None,
            delete_with_run: true,
        },
    }
}

#[tokio::test]
async fn read_attachment_enforces_effective_upper_floor_and_image_error_fallback() {
    let policy = egress_policy(300_000, "test", "test-model");
    let model_ok = EgressPolicyModel {
        inner: model(),
        policy: Some(policy.clone()),
    };
    let tools = tools();
    let clock = || "2026-10-20T00:00:00Z".into();
    let obs = crate::model_observability::tool::ToolObservation::default();

    for call_id in ["a", "very-long-attachment-tool-call-id-0123456789abcdef"] {
        let min_err = serialized_tool_response_bytes(
            call_id,
            &crate::model_input::describe_error(
                crate::conversation_attachment::READ_ATTACHMENT_TOOL,
                "budget exhausted",
            ),
            None,
        )
        .unwrap();

        // 1) Even with huge remaining `read_bytes`, `response_bytes = 49 < min_err` and
        // `response_bytes = min_err - 1` must reject BEFORE reserving InFlight.
        for small_limit in [49u32, min_err - 1] {
            let mut session = personal_session("actor", "root", "device");
            {
                let limits = &mut session.agent_data.as_mut().unwrap().retrieval_budget.limits;
                limits.response_bytes = small_limit;
                limits.read_bytes = 128 * 1024;
            }
            let store = MemSession::default();
            let deps = deps(&store, &model_ok, &tools, &[], &clock);
            let call = push_read_attachment_call(&mut session, "prod", call_id, "att-any");
            let res = accounting::dispatch_legacy(
                None,
                &deps,
                &mut session,
                &call,
                "prod",
                "res-floor".into(),
                None,
                &mut 32_768,
                &obs,
            )
            .await
            .unwrap();
            assert!(!res.ok);
            assert!(res.message.text.contains("exhausted"));
            assert_eq!(
                session
                    .agent_data
                    .as_ref()
                    .unwrap()
                    .retrieval_budget
                    .read_calls,
                0
            );
            assert!(
                session
                    .agent_data
                    .as_ref()
                    .unwrap()
                    .retrieval_budget
                    .reservations
                    .is_empty()
            );
            assert_eq!(*store.saves.borrow(), 0);
        }

        // 2) At exact `response_bytes = min_err`, an image whose metadata overflows
        // settles cleanly onto the shortest `"budget exhausted"` error.
        let mut session_exact = personal_session("actor", "root", "device");
        session_exact
            .agent_data
            .as_mut()
            .unwrap()
            .retrieval_budget
            .limits
            .response_bytes = min_err;
        let part = prepared_image_attachment(
            &mut session_exact,
            &policy,
            "att-min",
            "src-min",
            4_000,
            &"m".repeat(512),
        );
        let store_exact = MemSession {
            attachment: Some(part),
            ..Default::default()
        };
        let deps_exact = deps(&store_exact, &model_ok, &tools, &[], &clock);
        let call_exact =
            push_read_attachment_call(&mut session_exact, "prod-exact", call_id, "att-min");
        let res_exact = accounting::dispatch_legacy(
            None,
            &deps_exact,
            &mut session_exact,
            &call_exact,
            "prod-exact",
            "res-exact".into(),
            None,
            &mut 32_768,
            &obs,
        )
        .await
        .unwrap();
        assert!(!res_exact.ok);
        assert!(res_exact.message.text.contains("budget exhausted"));
        assert!(!res_exact.message.text.contains("narrow the source window"));
        session_exact
            .agent_data
            .as_ref()
            .unwrap()
            .retrieval_budget
            .validate()
            .unwrap();
        // Settled replay works even after remaining `read_bytes` reaches 0.
        assert_eq!(
            session_exact
                .agent_data
                .as_ref()
                .unwrap()
                .retrieval_budget
                .read_bytes,
            u64::from(min_err)
        );
        session_exact
            .agent_data
            .as_mut()
            .unwrap()
            .retrieval_budget
            .limits
            .read_bytes = u64::from(min_err);
        session_exact.conversation.push(*res_exact.message);
        let replayed = accounting::dispatch_legacy(
            None,
            &deps_exact,
            &mut session_exact,
            &call_exact,
            "prod-exact",
            "res-exact-dup".into(),
            None,
            &mut 32_768,
            &obs,
        )
        .await
        .unwrap();
        assert!(replayed.replayed);
        assert!(!replayed.ok);
    }

    // 3) Between `narrow_bytes` and `img_meta_err_bytes` (e.g. ~156..171 B for id="a"),
    // an image metadata budget overflow must skip the text-paging hint and settle as `"budget exhausted"`.
    let narrow_bytes = serialized_tool_response_bytes(
        "a",
        &crate::model_input::describe_error(
            crate::conversation_attachment::READ_ATTACHMENT_TOOL,
            "Response exceeds the framed byte limit; narrow the source window. No source content was returned.",
        ),
        None,
    )
    .unwrap();
    let img_err_bytes = serialized_tool_response_bytes(
        "a",
        &crate::model_input::describe_error(
            crate::conversation_attachment::READ_ATTACHMENT_TOOL,
            crate::agent_loop::IMAGE_ATTACHMENT_METADATA_BUDGET_ERROR,
        ),
        None,
    )
    .unwrap();
    assert!(img_err_bytes > narrow_bytes);
    let mid_limit = narrow_bytes + 4;
    assert!(mid_limit < img_err_bytes);

    let mut mid_session = personal_session("actor", "root", "device");
    mid_session
        .agent_data
        .as_mut()
        .unwrap()
        .retrieval_budget
        .limits
        .response_bytes = mid_limit;
    let part = prepared_image_attachment(
        &mut mid_session,
        &policy,
        "att-mid",
        "src-mid",
        4_000,
        &"m".repeat(512),
    );
    let store = MemSession {
        attachment: Some(part),
        ..Default::default()
    };
    let deps = deps(&store, &model_ok, &tools, &[], &clock);
    let call = push_read_attachment_call(&mut mid_session, "prod-mid", "a", "att-mid");
    let res = accounting::dispatch_legacy(
        None,
        &deps,
        &mut mid_session,
        &call,
        "prod-mid",
        "res-mid".into(),
        None,
        &mut 32_768,
        &obs,
    )
    .await
    .unwrap();
    assert!(!res.ok);
    assert!(res.message.text.contains("budget exhausted"));
    assert!(!res.message.text.contains("narrow the source window"));
}
