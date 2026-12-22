use super::*;
use crate::{
    chat::{StopReason, ToolCallRef},
    model_message_labels::model_bound_user_message,
    model_profile::WireProtocol,
    replay::SourceContextKey,
};
use desk_agent_protocol::data_lineage::{DestinationIdentity, Sensitivity};

fn policy() -> ModelEgressPolicy {
    ModelEgressPolicy {
        destination: DestinationIdentity::Model {
            connection_id: "gateway".into(),
            connection_revision: 1,
            model_id: "model".into(),
            profile_revision: 1,
        },
        selected_source_tools: BTreeSet::from(["read_processes".into()]),
        export_authorization_id: "selected-send".into(),
        now_unix_ms: 1000,
        byte_cap: crate::sink_authorizer::MAX_SINK_BYTES,
        permission_resume: false,
    }
}

fn context_policy() -> PinnedContextPolicy {
    PinnedContextPolicy::checkpoint_summary(
        SourceContextKey::derive(
            WireProtocol::OpenAiChatCompletions,
            "gateway",
            "model",
            "test",
        ),
        1,
        crate::MIN_MODEL_CONTEXT_BYTES * 8,
        1,
    )
    .unwrap()
    .with_request_overhead_bytes(crate::MIN_MODEL_CONTEXT_BYTES * 4)
    .unwrap()
}

fn user(id: &str, size: usize) -> ChatMessage {
    model_bound_user_message(id.into(), "x".repeat(size), policy().destination)
        .unwrap()
        .with_turn_id(format!("turn-{id}"))
}

fn history() -> Vec<ChatMessage> {
    vec![user("old", 9000), user("recent", 8000)]
}

#[test]
fn time_alone_never_advances_history_floor() {
    {
        let mut conversation = vec![user("old", 100), user("recent", 100)];
        let mut output = user("background-result", 100);
        output.role = ChatRole::UntrustedOutput;
        output.turn_id = None;
        conversation.insert(1, output);
        for message in &mut conversation {
            message
                .data_envelope
                .as_mut()
                .unwrap()
                .retention
                .expires_at_unix_ms = Some(500);
        }
        let original = conversation.clone();
        let state = ModelContextState::default();
        let pinned = context_policy();
        let mut protection = ContextProtectionSet::default();
        protection.protect_message("recent");
        for now in [499, 500, 1_000_000, 86_400_000] {
            let mut later = policy();
            later.now_unix_ms = now;
            assert!(
                reconcile_context_eligibility(
                    &later,
                    &conversation,
                    &state,
                    &pinned,
                    &protection,
                    7
                )
                .unwrap()
                .is_none()
            );
            let ContextBuildPlan::Ready(ready) =
                plan_model_context(&conversation, &state, &pinned, 7).unwrap()
            else {
                panic!("small history must fit");
            };
            assert_eq!(ready.view.messages, conversation);
            assert_eq!(
                later
                    .authorize_request(ModelRequest::text_only(
                        ready.view.messages,
                        ResponseFormatSpec::None
                    ))
                    .unwrap()
                    .request
                    .messages
                    .len(),
                3
            );
        }
        assert_eq!(conversation, original);
    }
}

#[test]
fn completed_tool_call_and_result_remain_paired_on_next_day_followup() {
    let mut question = user("question", 100);
    question.turn_id = Some("first".into());
    let mut call = user("call", 100);
    call.role = ChatRole::Assistant;
    call.turn_id = Some("first".into());
    call.text.clear();
    call.replay_disposition = Some(crate::replay::ReplayDisposition::NotRequired {
        source_context_key: context_policy().source_context_key,
    });
    call.tool_calls = vec![ToolCallRef {
        id: "read-1".into(),
        name: "read_processes".into(),
        arguments_json: "{}".into(),
    }];
    let mut result = user("result", 100);
    result.role = ChatRole::Tool;
    result.turn_id = Some("first".into());
    result.tool_call_id = Some("read-1".into());
    let mut answer = user("answer", 100);
    answer.role = ChatRole::Assistant;
    answer.turn_id = Some("first".into());
    let mut conversation = vec![question, call, result, answer, user("followup", 100)];
    for message in &mut conversation {
        let bytes = crate::model_egress::message_content_bytes(message).unwrap();
        let envelope = message.data_envelope.as_mut().unwrap();
        envelope.content = ContentRef::EphemeralObservation {
            observation_id: message.message_id.clone(),
            size_bytes: bytes.len() as u64,
            expires_at_unix_ms: 120_000,
        };
        envelope.retention.expires_at_unix_ms = Some(120_000);
        if message.role == ChatRole::Tool {
            envelope.provenance.source_tool_name = "read_processes".into();
            envelope.allowed_destinations.clear();
        }
    }
    let mut later = policy();
    later.now_unix_ms = 86_400_000;
    later.selected_source_tools.clear();
    let mut restricted = ModelContextState::default();
    restricted.entries.push(ModelContextEntry {
        policy_key: context_policy().key(),
        floor_group_head_message_id: Some("followup".into()),
        floor_after_group_head_message_id: None,
        checkpoint: None,
        tools: Default::default(),
        last_used_session_version: 1,
    });
    let repair = reconcile_context_eligibility(
        &later,
        &conversation,
        &restricted,
        &context_policy(),
        &ContextProtectionSet::default(),
        2,
    )
    .unwrap()
    .unwrap();
    assert_eq!(repair.notice_kind, ContextNoticeKind::Refreshed);
    let repaired = repair.next_state.clone();
    assert!(repaired.entries[0].floor_group_head_message_id.is_none());
    let ContextBuildPlan::Ready(restored) =
        plan_model_context(&conversation, &repaired, &context_policy(), 2).unwrap()
    else {
        panic!("restored history fits without compression");
    };
    assert_eq!(restored.view.messages, conversation);
    let sources = vec![ContextSummarySourceV1 {
        message_id: conversation[2].message_id.clone(),
        envelope_id: conversation[2]
            .data_envelope
            .as_ref()
            .unwrap()
            .envelope_id
            .clone(),
        tool_ok: conversation[2].tool_ok,
    }];
    assert_eq!(
        authorize_sources(&later, &sources, &conversation, &OnceCell::new())
            .unwrap()
            .len(),
        1
    );
    {
        let pinned = context_policy();
        let state = ModelContextState::default();
        assert!(
            reconcile_context_eligibility(
                &later,
                &conversation,
                &state,
                &pinned,
                &ContextProtectionSet::default(),
                1
            )
            .unwrap()
            .is_none()
        );
        let ContextBuildPlan::Ready(ready) =
            plan_model_context(&conversation, &state, &pinned, 1).unwrap()
        else {
            panic!("short completed turn must fit");
        };
        assert!(!ready.view.floor_advanced);
        let authorized = later
            .authorize_request(ModelRequest::text_only(
                ready.view.messages,
                ResponseFormatSpec::None,
            ))
            .unwrap();
        assert_eq!(authorized.request.messages.len(), 5);
        assert_eq!(
            authorized.request.messages[1].tool_calls[0].id,
            authorized.request.messages[2]
                .tool_call_id
                .as_ref()
                .unwrap()
                .as_str()
        );
    }
}

#[test]
fn checkpoint_survives_elapsed_time_without_reopening_covered_prefix() {
    let conversation = history();
    let (state, _) = checkpoint(&conversation);
    let original = state.clone();
    let mut later = policy();
    later.now_unix_ms = 86_400_000;
    assert!(
        reconcile_context_eligibility(
            &later,
            &conversation,
            &state,
            &context_policy(),
            &ContextProtectionSet::default(),
            8
        )
        .unwrap()
        .is_none()
    );
    assert!(
        authorize_context_checkpoint(&later, &state, &context_policy().key(), &conversation)
            .is_ok()
    );
    assert_eq!(state, original);
}

fn plan(conversation: &[ChatMessage], state: &ModelContextState) -> CompressionPlan {
    match plan_model_context(conversation, state, &context_policy(), 7).unwrap() {
        ContextBuildPlan::NeedsCompression(plan) => *plan,
        other => panic!("expected compression, got {other:?}"),
    }
}

fn provenance() -> CompressorProvenanceV1 {
    CompressorProvenanceV1 {
        source_context_key: context_policy().source_context_key.as_str().into(),
        connection_revision: 1,
        model_profile_revision: 1,
        prompt_version: CONTEXT_SUMMARY_PROMPT_VERSION.into(),
        schema_version: CONTEXT_SUMMARY_SCHEMA_VERSION,
        provider_call_key: "c".repeat(64),
        created_at: "2026-08-30T00:00:00Z".into(),
        created_turn_id: "current".into(),
    }
}

fn response(input: &AuthorizedCompressionInput) -> ModelTurn {
    response_for(&policy(), input)
}

fn response_for(policy: &ModelEgressPolicy, input: &AuthorizedCompressionInput) -> ModelTurn {
    let mut turn = ModelTurn {
        text: r#"{ "goals": [{"text": "Earlier goal", "source_message_ids": ["old"]}] }"#.into(),
        stop_reason: StopReason::EndTurn,
        ..Default::default()
    };
    let projected = policy
        .authorize_request(ModelRequest::text_only(
            input.messages.clone(),
            ResponseFormatSpec::None,
        ))
        .unwrap();
    turn.provider_meta.data_envelope = Some(
        policy
            .derive_model_output_envelope(&turn, &projected.input_envelopes)
            .unwrap(),
    );
    turn
}

fn checkpoint(conversation: &[ChatMessage]) -> (ModelContextState, ModelContextView) {
    let plan = plan(conversation, &ModelContextState::default());
    let input = authorize_compression_input(&policy(), &plan, conversation).unwrap();
    let turn = response(&input);
    let mut validated = parse_validated_context_summary(&turn.text, &plan, provenance()).unwrap();
    bind_context_summary_lineage(&policy(), &mut validated, &turn, &input).unwrap();
    let (state, view, _) = apply_validated_checkpoint(
        &plan,
        validated,
        conversation,
        &ModelContextState::default(),
        7,
    )
    .unwrap();
    (state, view)
}

#[test]
fn compression_and_reloaded_checkpoint_keep_exact_lineage_and_lens_dependencies() {
    let conversation = history();
    let (state, view) = checkpoint(&conversation);
    let encoded = serde_json::to_string(&state).unwrap();
    assert!(!encoded.contains(&"x".repeat(100)));
    let restored: ModelContextState = serde_json::from_str(&encoded).unwrap();
    assert_eq!(restored, state);
    authorize_context_checkpoint(&policy(), &restored, &context_policy().key(), &conversation)
        .unwrap();
    let lineage = restored.entries[0]
        .checkpoint
        .as_ref()
        .unwrap()
        .v1()
        .lineage
        .as_ref()
        .unwrap();
    assert_eq!(
        lineage
            .sources
            .iter()
            .map(|source| source.message_id.as_str())
            .collect::<Vec<_>>(),
        vec!["old", "recent"]
    );
    let summary = &view.messages[0];
    assert_eq!(summary.role, ChatRole::ContextSummary);
    assert_eq!(summary.data_envelope.as_ref(), Some(&lineage.envelope));
    assert_eq!(
        lineage.envelope.content_sha256(),
        Some(sha256_hex(summary.text.as_bytes()).as_str())
    );
    assert_eq!(
        lineage.envelope.allowed_destinations,
        vec![policy().destination]
    );
    policy()
        .authorize_request(ModelRequest::text_only(
            view.messages,
            ResponseFormatSpec::None,
        ))
        .unwrap();
    assert_eq!(lineage.derivations.len(), 1);
    let trace = &lineage.derivations[0];
    assert_eq!(
        trace.export_authorization_id,
        policy().export_authorization_id
    );
    assert_eq!(trace.compressor, provenance());
    assert_eq!(trace.summary, lineage.envelope);
    for case in 0..5 {
        let mut changed = lineage.clone();
        match case {
            0 => changed.derivations.clear(),
            1 => changed.derivations[0].compression_sources.clear(),
            2 => changed.derivations[0].model_output.envelope_id = "model-output-other".into(),
            3 => changed.derivations[0].summary.retention.delete_with_run = false,
            _ => changed.derivations[0]
                .compression_input
                .provenance
                .source_envelope_ids
                .clear(),
        }
        assert!(
            validate_summary_derivations(&changed, &conversation).is_err(),
            "case {case}"
        );
    }
    let mut missing = serde_json::to_value(lineage).unwrap();
    missing.as_object_mut().unwrap().remove("derivations");
    assert!(serde_json::from_value::<ContextSummaryLineageV1>(missing).is_err());
    // A rewritten body always carries a new label; completion status is bound too.
    for case in 0..2 {
        let mut changed_lens = conversation.clone();
        if case == 0 {
            changed_lens[1].data_envelope.as_mut().unwrap().envelope_id =
                "user-message-rewritten".into();
        } else {
            changed_lens[1].tool_ok = Some(false);
        }
        assert!(
            authorize_context_checkpoint(
                &policy(),
                &restored,
                &context_policy().key(),
                &changed_lens
            )
            .is_err(),
            "case {case}"
        );
    }
}

#[test]
fn required_inputs_cannot_be_pruned_rebound_or_mutated_before_compression() {
    for mutate in [
        |messages: &mut Vec<ChatMessage>| messages[0].data_envelope = None,
        |messages: &mut Vec<ChatMessage>| {
            messages[0]
                .data_envelope
                .as_mut()
                .unwrap()
                .allowed_destinations
                .clear()
        },
        |messages: &mut Vec<ChatMessage>| {
            messages[0].data_envelope.as_mut().unwrap().sensitivity = Sensitivity::Secret
        },
        |messages: &mut Vec<ChatMessage>| messages[1].data_envelope = None,
    ] {
        let mut conversation = history();
        mutate(&mut conversation);
        let plan = plan(&conversation, &ModelContextState::default());
        assert!(authorize_compression_input(&policy(), &plan, &conversation).is_err());
    }
    let mut conversation = history();
    let frozen = plan(&conversation, &ModelContextState::default());
    conversation[0].text.push('!');
    assert!(authorize_compression_input(&policy(), &frozen, &conversation).is_err());
}

fn completed_read_history(tool_name: &str) -> Vec<ChatMessage> {
    let mut conversation = history();
    let mut agent = ChatMessage::agent_tool_calls(
        "call-message",
        "",
        vec![ToolCallRef {
            id: "read-1".into(),
            name: tool_name.into(),
            arguments_json: "{}".into(),
        }],
    );
    // Label the exact agent/tool bytes through the same model gate helpers.
    let mut tool = ChatMessage::tool_result("read-message", "read-1", "process observation");
    let mut envelope =
        model_bound_user_message("read-label".into(), tool.text.clone(), policy().destination)
            .unwrap()
            .data_envelope
            .unwrap();
    envelope.provenance.source_tool_name = tool_name.into();
    envelope.allowed_destinations.clear();
    tool.data_envelope = Some(envelope);
    tool.turn_id = Some("turn-old".into());
    let mut output = ModelTurn {
        tool_calls: vec![crate::chat::ToolCall {
            id: "read-1".into(),
            name: tool_name.into(),
            arguments_json: "{}".into(),
        }],
        ..Default::default()
    };
    output.provider_meta.data_envelope = Some(
        policy()
            .derive_model_output_envelope(
                &output,
                &[conversation[0].data_envelope.clone().unwrap()],
            )
            .unwrap(),
    );
    agent.data_envelope = output.provider_meta.data_envelope;
    agent.turn_id = Some("turn-old".into());
    conversation.insert(1, agent);
    conversation.insert(2, tool);
    conversation
}

#[test]
fn released_attachment_preserves_covered_history_after_reload_and_strict_egress() {
    use crate::conversation_attachment::{READ_ATTACHMENT_TOOL, model_read};
    let mut conversation = completed_read_history(READ_ATTACHMENT_TOOL);
    let page = &mut conversation[2];
    page.attachment_read = Some(Box::new(model_read::ReadReceipt {
        input: serde_json::from_value(serde_json::json!({"attachment_id":"attachment"})).unwrap(),
        projection_version: 2,
        body_bytes: page.text.len(),
        original_envelope: page.data_envelope.clone(),
        consumed: true,
        released: false,
    }));
    let (state, _) = checkpoint(&conversation);
    let saved = &state.entries[0].checkpoint.as_ref().unwrap().v1();
    assert!(
        conversation
            .iter()
            .position(|m| m.message_id == saved.covered_through_message_id)
            .unwrap()
            >= 2
    );
    assert_eq!(
        model_read::release_consumed(&mut conversation, &Default::default()).unwrap(),
        1
    );
    let encoded = serde_json::to_vec(&(state, conversation)).unwrap();
    let (state, conversation): (ModelContextState, Vec<ChatMessage>) =
        serde_json::from_slice(&encoded).unwrap();
    authorize_context_checkpoint(&policy(), &state, &context_policy().key(), &conversation)
        .unwrap();
    let ContextBuildPlan::Ready(ready) =
        plan_model_context(&conversation, &state, &context_policy(), 8).unwrap()
    else {
        panic!("released page invalidated the covered prefix");
    };
    assert!(
        ready
            .view
            .messages
            .iter()
            .any(|m| m.role == ChatRole::ContextSummary)
    );
}

#[test]
fn checkpoint_keeps_completed_receipts_without_new_read_selection() {
    let conversation = completed_read_history("read_processes");
    let (state, _) = checkpoint(&conversation);
    let mut deselected = policy();
    deselected.selected_source_tools.clear();
    assert!(
        authorize_context_checkpoint(&deselected, &state, &context_policy().key(), &conversation)
            .is_ok()
    );
}

#[test]
fn canonical_summary_retains_receipt_metadata_without_expiring_history() {
    let mut conversation = history();
    let envelope = conversation[0].data_envelope.as_mut().unwrap();
    envelope.sensitivity = Sensitivity::Sensitive;
    envelope.content = ContentRef::EphemeralObservation {
        observation_id: "old-observation".into(),
        size_bytes: 9000,
        expires_at_unix_ms: 5000,
    };
    let plan = plan(&conversation, &ModelContextState::default());
    let input = authorize_compression_input(&policy(), &plan, &conversation).unwrap();
    let turn = response(&input);
    let mut validated = parse_validated_context_summary(&turn.text, &plan, provenance()).unwrap();
    bind_context_summary_lineage(&policy(), &mut validated, &turn, &input).unwrap();
    let lineage = validated.lineage.as_ref().unwrap();
    assert_eq!(lineage.envelope.sensitivity, Sensitivity::Sensitive);
    assert_eq!(lineage.envelope.retention.expires_at_unix_ms, Some(5000));
    let mut expired = policy();
    expired.now_unix_ms = 5000;
    assert!(bind_context_summary_lineage(&expired, &mut validated, &turn, &input).is_ok());
    let (state, _) = checkpoint(&conversation);
    assert!(
        authorize_context_checkpoint(&expired, &state, &context_policy().key(), &conversation)
            .is_ok()
    );
}

#[test]
fn legacy_checkpoint_remains_readable_but_never_gains_strict_export_authority() {
    let conversation = history();
    let frozen = plan(&conversation, &ModelContextState::default());
    let input = authorize_compression_input(&policy(), &frozen, &conversation).unwrap();
    let turn = response(&input);
    let validated = parse_validated_context_summary(&turn.text, &frozen, provenance()).unwrap();
    let (state, _, _) = apply_validated_checkpoint(
        &frozen,
        validated,
        &conversation,
        &ModelContextState::default(),
        7,
    )
    .unwrap();
    assert!(matches!(
        plan_model_context(&conversation, &state, &context_policy(), 8).unwrap(),
        ContextBuildPlan::Ready(_)
    ));
    assert!(
        authorize_context_checkpoint(&policy(), &state, &context_policy().key(), &conversation)
            .is_err()
    );
    let encoded = serde_json::to_string(&state).unwrap();
    assert!(!encoded.contains("lineage"));
}

#[test]
fn summary_output_and_persisted_dependency_tampering_are_rejected() {
    let conversation = history();
    let frozen = plan(&conversation, &ModelContextState::default());
    let input = authorize_compression_input(&policy(), &frozen, &conversation).unwrap();
    let mut turn = response(&input);
    let mut validated = parse_validated_context_summary(&turn.text, &frozen, provenance()).unwrap();
    turn.text.push(' ');
    assert!(bind_context_summary_lineage(&policy(), &mut validated, &turn, &input).is_err());
    // A persisted checkpoint whose lineage lost a source binding cannot be
    // reused or sent again.
    let (mut state, _) = checkpoint(&conversation);
    let Some(ContextCheckpoint::V1(persisted)) = state.entries[0].checkpoint.as_mut() else {
        unreachable!()
    };
    persisted.lineage.as_mut().unwrap().sources.pop();
    assert!(
        authorize_context_checkpoint(&policy(), &state, &context_policy().key(), &conversation)
            .is_err()
    );
    let (mut state, _) = checkpoint(&conversation);
    let Some(ContextCheckpoint::V1(checkpoint)) = state.entries[0].checkpoint.as_mut() else {
        unreachable!()
    };
    checkpoint.summary.goals[0].text = "modified after compression".into();
    assert!(
        authorize_context_checkpoint(&policy(), &state, &context_policy().key(), &conversation)
            .is_err()
    );
}

#[test]
fn exports_are_built_only_for_an_authorization_with_bound_sources() {
    let history = history();
    let (state, _) = checkpoint(&history);
    let key = context_policy().key();
    EXPORT_BUILDS.set(0);
    SOURCE_CHECKS.set(0);
    authorize_context_checkpoint(&policy(), &ModelContextState::default(), &key, &history).unwrap();
    assert!(authorize_context_checkpoint(&policy(), &state, &key, &history[1..]).is_err());
    assert_eq!((EXPORT_BUILDS.get(), SOURCE_CHECKS.get()), (0, 0));
    for requests in 1..=2 {
        authorize_context_checkpoint(&policy(), &state, &key, &history).unwrap();
        assert_eq!(
            (EXPORT_BUILDS.get(), SOURCE_CHECKS.get()),
            (requests, requests * 2)
        );
    }
}

#[test]
fn another_compression_generation_keeps_prior_retention_and_all_dependencies() {
    let mut conversation = history();
    let (state, _) = checkpoint(&conversation);
    let previous_expiry = state.entries[0]
        .checkpoint
        .as_ref()
        .unwrap()
        .v1()
        .lineage
        .as_ref()
        .unwrap()
        .envelope
        .retention
        .expires_at_unix_ms;
    conversation.push(user("next-a", 9000));
    conversation.push(user("next-b", 8000));
    let next_plan = plan(&conversation, &state);
    assert_eq!(next_plan.generation, 2);
    assert!(next_plan.input.prior_checkpoint.is_some());
    EXPORT_BUILDS.set(0);
    SOURCE_CHECKS.set(0);
    let input = authorize_compression_input(&policy(), &next_plan, &conversation).unwrap();
    assert_eq!((EXPORT_BUILDS.get(), SOURCE_CHECKS.get()), (1, 4));
    let turn = response(&input);
    let mut validated =
        parse_validated_context_summary(&turn.text, &next_plan, provenance()).unwrap();
    bind_context_summary_lineage(&policy(), &mut validated, &turn, &input).unwrap();
    let (next_state, _, _) =
        apply_validated_checkpoint(&next_plan, validated, &conversation, &state, 7).unwrap();
    let lineage = next_state.entries[0]
        .checkpoint
        .as_ref()
        .unwrap()
        .v1()
        .lineage
        .as_ref()
        .unwrap();
    assert_eq!(lineage.derivations.len(), 2);
    assert_eq!(lineage.derivations[0].generation, 1);
    assert_eq!(lineage.derivations[1].generation, 2);
    assert!(
        lineage.derivations[1]
            .compression_sources
            .contains(&lineage.derivations[0].summary)
    );
    let encoded = serde_json::to_string(lineage).unwrap();
    let restored: ContextSummaryLineageV1 = serde_json::from_str(&encoded).unwrap();
    assert_eq!(&restored, lineage);
    validate_summary_derivations(&restored, &conversation).unwrap();
    let mut missing_prior = restored.clone();
    missing_prior.derivations.remove(0);
    assert!(validate_summary_derivations(&missing_prior, &conversation).is_err());
    let mut broken = restored;
    broken.derivations.swap(0, 1);
    assert!(validate_summary_derivations(&broken, &conversation).is_err());
    assert_eq!(
        lineage.envelope.retention.expires_at_unix_ms,
        previous_expiry
    );
    assert_eq!(
        lineage.derivations[0]
            .sources
            .iter()
            .map(|source| source.message_id.as_str())
            .collect::<Vec<_>>(),
        vec!["old", "recent"]
    );
    assert_eq!(
        lineage
            .sources
            .iter()
            .map(|source| source.message_id.as_str())
            .collect::<Vec<_>>(),
        vec!["next-a", "next-b"]
    );
    authorize_context_checkpoint(
        &policy(),
        &next_state,
        &context_policy().key(),
        &conversation,
    )
    .unwrap();
    assert_eq!((EXPORT_BUILDS.get(), SOURCE_CHECKS.get()), (2, 8));
    // Revoking an earlier-generation source must still block egress even though
    // `lineage.sources` only stores the latest generation's bindings.
    let mut revoked = conversation.clone();
    revoked[0]
        .data_envelope
        .as_mut()
        .unwrap()
        .allowed_destinations
        .clear();
    assert!(
        authorize_context_checkpoint(&policy(), &next_state, &context_policy().key(), &revoked)
            .is_err()
    );
}

#[test]
fn next_generation_admits_prior_summary_after_same_gateway_revision() {
    exercise_revised_destination_generation();
}

#[test]
fn revised_destination_generation_fits_small_stacks() {
    for bytes in [1024 * 1024, 2 * 1024 * 1024] {
        std::thread::Builder::new()
            .stack_size(bytes)
            .spawn(exercise_revised_destination_generation)
            .unwrap()
            .join()
            .unwrap();
    }
}

fn exercise_revised_destination_generation() {
    let mut conversation = history();
    let (state, _) = checkpoint(&conversation);
    // The connection and model profile of the same gateway were revised after
    // the first checkpoint, so new history carries only the revised destination.
    let mut revised = policy();
    revised.destination = DestinationIdentity::Model {
        connection_id: "gateway".into(),
        connection_revision: 3,
        model_id: "model".into(),
        profile_revision: 3,
    };
    revised.export_authorization_id = "revised-send".into();
    conversation.push(
        model_bound_user_message(
            "next-a".into(),
            "x".repeat(9000),
            revised.destination.clone(),
        )
        .unwrap()
        .with_turn_id("turn-next"),
    );
    conversation.push(
        model_bound_user_message(
            "next-b".into(),
            "x".repeat(8000),
            revised.destination.clone(),
        )
        .unwrap()
        .with_turn_id("turn-next"),
    );
    let next_plan = plan(&conversation, &state);
    assert!(next_plan.input.prior_checkpoint.is_some());
    let input = authorize_compression_input(&revised, &next_plan, &conversation).unwrap();
    let turn = response_for(&revised, &input);
    let mut validated =
        parse_validated_context_summary(&turn.text, &next_plan, provenance()).unwrap();
    bind_context_summary_lineage(&revised, &mut validated, &turn, &input).unwrap();
    let (next_state, _, _) =
        apply_validated_checkpoint(&next_plan, validated, &conversation, &state, 7).unwrap();
    let lineage = next_state.entries[0]
        .checkpoint
        .as_ref()
        .unwrap()
        .v1()
        .lineage
        .as_ref()
        .unwrap();
    let prior = &lineage.derivations[0].summary;
    let step = &lineage.derivations[1];
    let admitted = step
        .compression_sources
        .iter()
        .find(|source| source.provenance.source_envelope_ids == [prior.envelope_id.clone()])
        .unwrap();
    assert!(!step.compression_sources.contains(prior));
    assert!(admitted.allowed_destinations.contains(&revised.destination));
    assert_eq!(
        (&admitted.retention, admitted.sensitivity),
        (&prior.retention, prior.sensitivity)
    );
    assert!(summary_admitted_as(prior, admitted, step));
    validate_summary_derivations(lineage, &conversation).unwrap();
    authorize_context_checkpoint(
        &revised,
        &next_state,
        &context_policy().key(),
        &conversation,
    )
    .unwrap();

    // Only the projection made under the step's own authorization for one
    // added destination stands in for the prior summary.
    let mut other_authorization = step.clone();
    other_authorization.export_authorization_id = "another-send".into();
    assert!(!summary_admitted_as(prior, admitted, &other_authorization));
    let mut widened = admitted.clone();
    widened
        .allowed_destinations
        .push(DestinationIdentity::Model {
            connection_id: "gateway".into(),
            connection_revision: 4,
            model_id: "model".into(),
            profile_revision: 4,
        });
    widened.allowed_destinations.sort();
    assert!(!summary_admitted_as(prior, &widened, step));
    let mut foreign = prior.clone();
    foreign.envelope_id = admitted.envelope_id.clone();
    foreign.provenance.source_envelope_ids = admitted.provenance.source_envelope_ids.clone();
    foreign
        .allowed_destinations
        .push(DestinationIdentity::Model {
            connection_id: "another-gateway".into(),
            connection_revision: 1,
            model_id: "model".into(),
            profile_revision: 1,
        });
    foreign.allowed_destinations.sort();
    assert!(!summary_admitted_as(prior, &foreign, step));
    let mut extended = admitted.clone();
    extended.retention.expires_at_unix_ms = Some(u64::MAX);
    assert!(!summary_admitted_as(prior, &extended, step));
    let mut rewritten = admitted.clone();
    rewritten.content = step.compression_input.content.clone();
    assert!(!summary_admitted_as(prior, &rewritten, step));
}

#[test]
fn compression_input_rebuilds_the_plan_with_its_own_planning_options() {
    let conversation = history();
    let options = crate::model_context::ContextPlanningOptions {
        compression_history_target_percent: 30,
    };
    let ContextBuildPlan::NeedsCompression(frozen) = plan_model_context_with_options(
        &conversation,
        &ModelContextState::default(),
        &context_policy(),
        7,
        options,
    )
    .unwrap() else {
        panic!("expected compression");
    };
    assert_ne!(frozen.planning_options, Default::default());
    authorize_compression_input(&policy(), &frozen, &conversation).unwrap();
}

#[test]
fn restored_checkpoint_rejects_removed_dependencies_and_changed_model() {
    let conversation = history();
    let (state, _) = checkpoint(&conversation);
    let mut changed_model = policy();
    changed_model.destination = DestinationIdentity::Model {
        connection_id: "another-gateway".into(),
        connection_revision: 1,
        model_id: "another-model".into(),
        profile_revision: 1,
    };
    assert!(
        authorize_context_checkpoint(
            &changed_model,
            &state,
            &context_policy().key(),
            &conversation
        )
        .is_err()
    );
    let mut corrupted = state;
    let Some(ContextCheckpoint::V1(checkpoint)) = corrupted.entries[0].checkpoint.as_mut() else {
        unreachable!()
    };
    checkpoint.lineage.as_mut().unwrap().sources.pop();
    assert!(
        authorize_context_checkpoint(
            &policy(),
            &corrupted,
            &context_policy().key(),
            &conversation
        )
        .is_err()
    );
}

#[test]
fn prompt_permission_resume_keeps_fresh_history_without_a_notice() {
    let mut conversation = vec![user("requirement", 100), user("decision", 100)];
    conversation[0]
        .data_envelope
        .as_mut()
        .unwrap()
        .retention
        .expires_at_unix_ms = Some(300_000);
    let mut egress = policy();
    egress.permission_resume = true;
    {
        let pinned = context_policy();
        assert!(
            reconcile_context_eligibility(
                &egress,
                &conversation,
                &ModelContextState::default(),
                &pinned,
                &ContextProtectionSet::default(),
                1
            )
            .unwrap()
            .is_none()
        );
        let ContextBuildPlan::Ready(ready) =
            plan_model_context(&conversation, &ModelContextState::default(), &pinned, 1).unwrap()
        else {
            panic!("fresh short history must fit");
        };
        assert!(!ready.view.floor_advanced);
        assert_eq!(ready.view.messages, conversation);
    }
}

#[test]
fn unauthorized_history_is_preserved_and_blocks_egress_in_both_strategies() {
    let mut conversation = vec![user("old", 100), user("current", 100)];
    conversation[0]
        .data_envelope
        .as_mut()
        .unwrap()
        .allowed_destinations
        .clear();
    {
        let pinned = context_policy();
        let state = ModelContextState::default();
        assert!(
            reconcile_context_eligibility(
                &policy(),
                &conversation,
                &state,
                &pinned,
                &ContextProtectionSet::default(),
                1
            )
            .unwrap()
            .is_none()
        );
        let ContextBuildPlan::Ready(ready) =
            plan_model_context(&conversation, &state, &pinned, 1).unwrap()
        else {
            panic!("short history must fit");
        };
        assert_eq!(ready.view.messages, conversation);
        assert!(
            policy()
                .authorize_request(ModelRequest::text_only(
                    ready.view.messages,
                    ResponseFormatSpec::None,
                ))
                .is_err()
        );
    }
}

#[test]
fn delayed_permission_resume_keeps_history_in_both_strategies() {
    let mut conversation = vec![user("old", 100), user("decision", 100)];
    conversation[0]
        .data_envelope
        .as_mut()
        .unwrap()
        .retention
        .expires_at_unix_ms = Some(61_000);
    let mut egress = policy();
    egress.permission_resume = true;
    {
        let pinned = context_policy();
        let repair = reconcile_context_eligibility(
            &egress,
            &conversation,
            &ModelContextState::default(),
            &pinned,
            &ContextProtectionSet::default(),
            1,
        )
        .unwrap();
        assert!(repair.is_none());
        assert_eq!(
            conversation[0]
                .data_envelope
                .as_ref()
                .unwrap()
                .retention
                .expires_at_unix_ms,
            Some(61_000)
        );
    }
}
