use super::*;
use desk_agent_protocol::{Capability, computer_use::*};
use desk_signal_facade::model::os::OperationSystemEnum;
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
use serde_json::json;

#[actix_web::test]
async fn legacy_file_calls_are_refused_before_approval_or_dispatch_on_signal() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let db = crate::config::test_support::Database::connect("sqlite::memory:")
        .await
        .unwrap();
    crate::db::initialize_schema(&db).await.unwrap();
    crate::ai_agent_gate::enable_test_host();
    crate::model_provider::save(
        &db,
        crate::model_provider::ModelProviderConfig {
            wire_protocol: Some(
                desk_diagnose_core::model_profile::WireProtocol::OpenAiChatCompletions,
            ),
            model: Some("legacy-file-fixture".into()),
            base_url: Some(format!("http://{}", listener.local_addr().unwrap())),
            api_key: Some("test-only-key".into()),
            max_context_bytes: Some(131_072),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let target = "legacy-file-device";
    let connection = format!("live-{target}");
    let connections = web::Data::new(SharedConnectionMap::new_oss());
    crate::device_code_store::get_or_create(&db, target)
        .await
        .unwrap();
    let mut edge = register_request_device(&connections, target, target, OperationSystemEnum::Mac)
        .await
        .into_body();
    let now = jiff::Timestamp::now();
    let report = serde_json::from_value(json!({
        "schema_version":COMPUTER_USE_SCHEMA_VERSION,"revision":1,
        "observed_at":desk_utils::datetime::rfc3339(now),
        "expires_at":desk_utils::datetime::rfc3339(now + jiff::SignedDuration::from_mins(5)),
        "server_api_version":1,"os":"macos","interactive_session_incarnation":"worker",
        "local_ceiling_revision":1,"exec_sandbox":{"state":"supported"},
        "exec_identity":{"elevated":false,"system":false,"root":false},
        "capabilities":[{"capability":Capability::FileContentRead,"adapter":{"kind":"file_system",
            "version":desk_diagnose_core::ai_agent::FILE_WORKSPACE_ADAPTER_VERSION},"supported":true,"ready":true,"reason":null}]
    })).unwrap();
    let readiness = crate::computer_use_readiness::global_computer_use_readiness_cache();
    readiness.update(&connection, report, now).unwrap();
    let owner = crate::control_authorizer::SINGLE_ACCOUNT_USER_ID;
    let registry = desk_diagnose_core::ai_agent::ai_agent_provider_registry();
    let read = registry.capability_for_tool("read_text_file").unwrap();
    let provider = registry
        .provider_for_capability(&read.wire.capability_id)
        .unwrap();
    for (index, (exact, nested)) in [
        (json!({}), false),
        (json!({"file_result_call_id":"res1"}), false),
        (json!({}), true),
        (json!({"file_result_call_id":"res1"}), true),
    ]
    .into_iter()
    .enumerate()
    {
        let tool = if nested {
            "request_permissions"
        } else {
            "read_text_file"
        };
        let args = if nested {
            json!({"items":[{"item_id":"read","provider_id":provider.wire.provider_id,"tool_name":"read_text_file",
                "expected_effect":read.wire.effect,"exact_input":exact,"suggested_ttl_seconds":60,
                "suggested_max_uses":1,"reason":"Read the requested file"}]})
        } else {
            exact
        };
        let call = format!("obsolete-{index}");
        let client = format!("legacy-file-conversation-{index}");
        let run = derive_conversation_key(&owner.to_string(), target, Some(&client), &call);
        let selection = serde_json::from_value(json!({
            "subject":{"actor_id":owner.to_string(),"device_id":target,"conversation_id":run},
            "client_conversation_id":client,"client_request_id":"selected-folder","expected_revision":0,
            "mutation":{"kind":"select","proposal":{"request_id":"selected-folder",
                "requested_path":"/fixture-files","canonical_path":"/fixture-files","purpose":"Inspect my files",
                "source":"owner_selection","directory":{"token":"fixture-dir","snapshot_id":"fixture-root",
                "object_kind":"directory","expires_at":""}}}
        })).unwrap();
        crate::agent_session_store::SignalAgentSessionStore::new(db.clone())
            .with_client_metadata(
                Some(client.clone()),
                desk_diagnose_core::session::AgentSessionSurface::AiAgent,
            )
            .update_file_scope(&selection, desk_agent_data_store::datetime::utc_now())
            .await
            .unwrap();
        let device_turn = run_turn(
            connections.clone(),
            db.clone(),
            call.clone(),
            "owner-browser".into(),
            connection.clone(),
            owner,
            target.into(),
            AiAgentAsk {
                question: "Read the file".into(),
                client_message_id: format!("input-{index}"),
                conversation_id: Some(client),
                client_timezone: "UTC".into(),
                ..Default::default()
            },
        );
        let model = async {
            let discover = super::super::permission_object::tool_reply_with_id(
                "load-read",
                "describe_tools",
                json!({"tool_names":["read_text_file"]}),
            );
            capture_one_openai_request_with_sse(&listener, &discover).await;
            let reply =
                super::super::permission_object::tool_reply_with_id(&call, tool, args.clone());
            capture_one_openai_request_with_sse(&listener, &reply).await;
            let answer = memory_sse(json!({"content":"Please select the file."}), "stop");
            capture_openai_answer_with_title(&listener, &answer).await;
        };
        tokio::time::timeout(SCENARIO_TIMEOUT, async { tokio::join!(device_turn, model) })
            .await
            .unwrap();
        use crate::entity::agent_session;
        let row = agent_session::Entity::find()
            .filter(agent_session::Column::ConversationId.eq(&run))
            .one(&db)
            .await
            .unwrap()
            .unwrap();
        let session =
            desk_diagnose_core::session::PersistedAgentSession::decode_json(&row.state_json)
                .unwrap();
        let rejected = desk_diagnose_core::ui_model_ids::resolve_session_call_with_context(
            &desk_diagnose_core::chat::ToolCall {
                id: call.clone(),
                name: tool.into(),
                arguments_json: args.to_string(),
            },
            &session,
            jiff::Timestamp::now().as_millisecond() as u64,
            None,
        )
        .unwrap_err();
        assert!(rejected.message.contains("handle"), "{rejected:?}");
        let result = session
            .conversation
            .iter()
            .find(|m| m.tool_call_id.as_deref() == Some(&call))
            .unwrap();
        let source = &result
            .data_envelope
            .as_ref()
            .unwrap()
            .provenance
            .source_tool_name;
        assert!(
            match source.as_str() {
                "invalid_tool_arguments" | "invalid_desktop_id" => true,
                "unloaded_tool_call" => nested,
                _ => false,
            },
            "{result:?}"
        );
        assert!(session.permission_requests.is_empty());
        assert!(
            tokio::time::timeout(
                std::time::Duration::from_millis(25),
                receive_device_frame_from(&mut edge)
            )
            .await
            .is_err()
        );
    }
    readiness.remove_connection(&connection);
}
