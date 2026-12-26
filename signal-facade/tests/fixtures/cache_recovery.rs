// Once the provider has issued a search, the search anchor is durable before
// the load result. Only the commit containing the receipt can change the set.
async fn save_search(
    owner: &impl desk_diagnose_core::seam::SessionSeam,
    session: &mut desk_diagnose_core::session::PersistedAgentSession,
    committed: bool,
) {
    use desk_agent_protocol::agent_event::ToolStatus;
    use desk_diagnose_core::{
        ai_agent::ai_agent_provider_registry_ref,
        capability_disclosure::{
            CapabilityLoadContext, LOAD_CAPABILITY_DETAILS_TOOL_NAME, apply_load_call,
        },
        chat::{ChatMessage, ToolCall},
        model_profile::WireProtocol,
        replay::{ProviderReplayEnvelope, ReplayCodec, ReplayDisposition, SourceContextKey},
        schedule::proposal,
    };
    use serde_json::json;

    let call = ToolCall {
        id: "search-1".into(),
        name: LOAD_CAPABILITY_DETAILS_TOOL_NAME.into(),
        arguments_json: json!({"tool_names":[proposal::REQUEST_SCHEDULE]}).to_string(),
    };
    let envelope = ProviderReplayEnvelope::new(
        ReplayCodec::OpenAiResponsesItems,
        SourceContextKey::derive_for_endpoint(
            WireProtocol::OpenAiResponses,
            "connection",
            "https://fixture.invalid",
            "model-id",
            "model",
        ),
        json!({"contract":"deepseek_responses","native":true,"items":[{
           "type":"tool_search_call","execution":"client","status":"completed","call_id":call.id
        }]}),
    );
    let mut search = ChatMessage::agent_tool_calls_with_replay(
        "search",
        "",
        vec![call.to_ref()],
        ReplayDisposition::Present { envelope },
    );
    search.turn_id.clone_from(&session.current_turn_id);
    search.data_envelope = desk_diagnose_core::model_message_labels::named_envelope(
        &desk_diagnose_core::model_content::ModelContent::builder()
            .unverified(&desk_diagnose_core::model_content::Unverified::new(
                &call.arguments_json,
            ))
            .build(),
        session
            .conversation
            .first()
            .and_then(|m| m.data_envelope.as_ref()),
        &call.id,
        "test_search",
        false,
    )
    .unwrap();
    session.conversation.push(search);
    owner.save(session).await.unwrap();

    let receipt = apply_load_call(
        &call,
        &mut session.capability_disclosure,
        session.input_revision,
        &CapabilityLoadContext {
            registry: ai_agent_provider_registry_ref(),
            inventory: &[],
            max_context_tokens: 262_144,
            callable_tools: &[],
            permission_candidates: &[],
            deferred_builtin_tools: &proposal::registry(),
        },
    )
    .unwrap();
    let mut result = ChatMessage::tool_result_from(
        "receipt",
        &call.id,
        &desk_diagnose_core::model_content::ModelContent::server_text(receipt),
        session.conversation.last().unwrap().data_envelope.as_ref(),
        desk_diagnose_core::model_message_labels::ServerResultSource::DescribeTools,
    )
    .unwrap()
    .with_tool_status(ToolStatus::Completed);
    result.turn_id.clone_from(&session.current_turn_id);
    result.tool_ok = Some(true);
    session.conversation.push(result);
    if committed {
        owner.save(session).await.unwrap();
    }
}

fn recovered_search<'a>(
    staged: &desk_diagnose_core::session::PersistedAgentSession,
    recovered: &'a desk_diagnose_core::session::PersistedAgentSession,
    committed: bool,
) -> &'a desk_diagnose_core::chat::ChatMessage {
    use desk_agent_protocol::agent_event::ToolStatus;
    use desk_diagnose_core::schedule::proposal::REQUEST_SCHEDULE;

    let search = staged
        .conversation
        .iter()
        .find(|m| m.message_id == "search")
        .unwrap();
    assert_eq!(
        recovered
            .conversation
            .iter()
            .find(|m| m.message_id == "search"),
        Some(search)
    );
    let mut results = recovered
        .conversation
        .iter()
        .filter(|message| message.tool_call_id.as_deref() == Some("search-1"));
    let only = results.next().expect("recovery must close the search");
    assert!(results.next().is_none());
    if committed {
        assert_eq!(Some(only), staged.conversation.last());
        assert_eq!(
            recovered.capability_disclosure.loaded_tool_names,
            [REQUEST_SCHEDULE]
        );
    } else {
        assert_ne!(only.tool_status, Some(ToolStatus::Completed));
        assert_ne!(only.tool_ok, Some(true));
        assert!(recovered.capability_disclosure.loaded_tool_names.is_empty());
    }
    only
}
