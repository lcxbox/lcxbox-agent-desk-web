//! Exercise task admission through the real audited seam and a loopback gateway.
use super::*;
use crate::agent_model::{FreshTaskModelContext, MeteredModel, ModelExportSource, model_export_id};
use desk_diagnose_core::{
    model_message_labels::model_bound_user_message,
    prompt::ResponseFormatSpec,
    seam::{ModelRequest, ModelSeam, NullTurnSink},
};
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};

#[actix_web::test]
async fn fresh_task_gateway_accounts_usage_and_rejects_invalid_authority() {
    use desk_diagnose_core::model_profile::{OutputLimitField, WireProtocol};
    for (with_usage, rejected) in [(true, false), (false, false), (true, true)] {
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let address = listener.local_addr().unwrap();
        let count = Arc::new(AtomicU64::new(0));
        let captured = count.clone();
        let server = actix_web::HttpServer::new(move || {
            let count = captured.clone();
            let path = if rejected { "/v1/responses" } else { "/v1/chat/completions" };
            actix_web::App::new().route(path, actix_web::web::post().to(
                move |_: actix_web::web::Json<serde_json::Value>| {
                    count.fetch_add(1, Ordering::Relaxed);
                    async move {
                        if rejected {
                            let event = serde_json::json!({"type":"response.failed","response":{
                                "id":"r","status":"failed","error":{"message":"rejected"},
                                "usage":{"input_tokens":5,"input_tokens_details":{"cached_tokens":2},"output_tokens":2}
                            }});
                            return actix_web::HttpResponse::Ok().content_type("text/event-stream")
                                .body(format!("data: {event}\n\ndata: {event}\n\n"));
                        }
                        let delta = serde_json::json!({"choices":[{"delta":{"content":"task answer"},"finish_reason":"stop"}]});
                        let usage = if with_usage { "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":5,\"completion_tokens\":2}}\n\n" } else { "" };
                        actix_web::HttpResponse::Ok().content_type("text/event-stream")
                            .body(format!("data: {delta}\n\n{usage}data: [DONE]\n\n"))
                    }
                }))
        }).disable_signals().workers(1).listen(listener).unwrap().run();
        let handle = server.handle();
        let server_task = actix_web::rt::spawn(server);
        let db = crate::config::test_support::Database::connect("sqlite::memory:")
            .await
            .unwrap();
        crate::db::initialize_schema(&db).await.unwrap();
        let (store, task) =
            crate::schedule_store::tests::enabled_fresh_task_on(db.clone(), None, 1, None).await;
        let config = crate::model_provider::ModelProviderConfig {
            wire_protocol: Some(if rejected {
                WireProtocol::OpenAiResponses
            } else {
                WireProtocol::OpenAiChatCompletions
            }),
            output_limit_field: if rejected {
                OutputLimitField::MaxOutputTokens
            } else {
                OutputLimitField::MaxTokens
            },
            model: Some("task-test".into()),
            base_url: Some(format!("http://{address}/v1")),
            api_key: Some("local-fixture-key".into()),
            max_context_tokens: Some(131_072),
            // Keep the model explicit within this fixture's finite task quota.
            runtime_max_output_tokens: 4096,
            ..Default::default()
        };
        crate::model_provider::save(&db, config).await.unwrap();
        let config = crate::model_provider::load(&db).await.unwrap();
        let run = store
            .enqueue_manual(1, &task.schedule_id, "task-model-gateway")
            .await
            .unwrap();
        let connections = actix_web::web::Data::new(SharedConnectionMap::new());
        connections.write().await.insert(
            "target".into(),
            peer("target", &task.target_device_id).await,
        );
        let settings = AiAgentSettings {
            revision: 1,
            enabled: true,
        };
        let gate = Arc::new(AiAgentGate::new(settings));
        let claimed = store
            .claim_fresh_task(
                &connections,
                &gate,
                FreshTaskClaim {
                    owner: 1,
                    run_id: &run.run_id,
                    node_id: "task-node",
                    lease_seconds: 90,
                    policy_revision: 1,
                    scope: AgentScope {
                        granted: vec![],
                        expires_at: None,
                        policy_name: None,
                    },
                },
            )
            .await
            .unwrap();
        let held = &claimed.session;
        let pinned: desk_agent_protocol::schedule::policy::ScheduleBudgetPolicy =
            serde_json::from_str(
                &crate::entity::agent_schedule_run::Entity::find()
                    .filter(crate::entity::agent_schedule_run::Column::RunId.eq(&run.run_id))
                    .one(&db)
                    .await
                    .unwrap()
                    .unwrap()
                    .budget_policy_json
                    .unwrap(),
            )
            .unwrap();
        let published_contract =
            desk_diagnose_core::schedule::definition::ScheduledTaskDefinition {
                schedule_id: task.schedule_id.clone(),
                approved_by_ai: task.approved_by_ai,
                task_revision: task.task_revision as u64,
                target_device_id: task.target_device_id.clone(),
                prompt: task.prompt.clone(),
                locale: task.locale.clone(),
                model_id: task.model_id,
                policy_revision: pinned.revision,
                budget: pinned.maximum,
            };
        let destination = config.destination_identity().unwrap();
        let mut model = MeteredModel {
            inner: crate::model_dial::SignalModelSeam::from_config(&config)
                .unwrap()
                .with_context_db(db.clone()),
            db: db.clone(),
            destination: destination.clone(),
            selected_source_tools: Default::default(),
            export_authorization_id: model_export_id(
                "1",
                &task.target_device_id,
                &run.run_id,
                ModelExportSource::Turn(held.current_turn_id.as_deref().unwrap()),
            ),
            permission_resume: false,
            completed_compression_receipt: std::cell::RefCell::new(None),
            model_call_ordinal: AtomicU64::new(0),
            collaboration: None,
            fresh_task: Some(FreshTaskModelContext {
                run_id: run.run_id.clone(),
                device_id: task.target_device_id.clone(),
                node_id: "task-node".into(),
                run_epoch: 1,
                session_token: held.lease_token,
                target_connection_id: claimed.target_connection_id,
                connections: connections.clone(),
                gate: gate.clone(),
            }),
        };
        let request = |text: &str| {
            let message = if text == task.prompt {
                desk_diagnose_core::schedule::published_input::model_bound_published_input(
                    &run.run_id,
                    text,
                    &published_contract,
                    destination.clone(),
                )
                .unwrap()
            } else {
                // Generic model-export permission cannot enlarge the occurrence quota.
                model_bound_user_message("task-input".into(), text.into(), destination.clone())
                    .unwrap()
                    .with_turn_id(held.current_turn_id.clone().unwrap())
            };
            ModelRequest::text_only(vec![message], ResponseFormatSpec::None)
        };
        let result = model.call(request(&task.prompt), &mut NullTurnSink).await;
        if rejected {
            assert!(result.is_err());
            let row = crate::entity::model_egress_receipt::Entity::find()
                .one(&db)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(row.state, crate::model_egress_store::STATE_FAILED);
            assert!(row.model_output_envelope_id.is_none());
            let usage: desk_diagnose_core::chat::TokenUsage =
                serde_json::from_str(&row.usage_json.unwrap()).unwrap();
            assert_eq!(usage.input_tokens, Some(3));
            assert_eq!(usage.cache_read_tokens, Some(2));
            assert_eq!(usage.output_tokens, Some(2));
        } else {
            assert_eq!(result.unwrap().text, "task answer");
        }
        assert_eq!(count.load(Ordering::Relaxed), 1);
        let budget = agent_task_budget_reservation::Entity::find()
            .all(&db)
            .await
            .unwrap();
        let charge = budget
            .iter()
            .find(|row| row.kind == "model_tokens")
            .unwrap();
        if with_usage {
            assert_eq!(charge.state, "settled");
            assert_eq!(charge.charged_units, 7);
        } else {
            assert_eq!(charge.state, "reserved");
            assert_eq!(charge.charged_units, charge.reserved_units);
        }
        model.model_call_ordinal.store(0, Ordering::Relaxed);
        assert!(
            model
                .call(request(&task.prompt), &mut NullTurnSink)
                .await
                .is_err()
        );
        let large = request(&"x".repeat(20_000));
        assert!(
            model
                .model_egress_policy()
                .unwrap()
                .unwrap()
                .authorize_request(large.clone())
                .is_ok()
        );
        assert!(model.call(large, &mut NullTurnSink).await.is_err());
        model.fresh_task.as_mut().unwrap().session_token += 1;
        assert!(
            model
                .call(request(&task.prompt), &mut NullTurnSink)
                .await
                .is_err()
        );
        model.fresh_task.as_mut().unwrap().session_token = held.lease_token;
        gate.replace(AiAgentSettings {
            revision: 2,
            enabled: false,
        });
        assert!(
            model
                .call(request(&task.prompt), &mut NullTurnSink)
                .await
                .is_err()
        );
        gate.replace(settings);
        connections.write().await.clear();
        assert!(
            model
                .call(request(&task.prompt), &mut NullTurnSink)
                .await
                .is_err()
        );
        connections.write().await.insert(
            "target".into(),
            peer("target", &task.target_device_id).await,
        );
        // A cancelled occurrence cannot call the model again.
        store.cancel_run(1, &run.run_id).await.unwrap();
        assert!(
            model
                .call(request(&task.prompt), &mut NullTurnSink)
                .await
                .is_err()
        );
        assert_eq!(count.load(Ordering::Relaxed), 1);
        assert_eq!(
            agent_task_budget_reservation::Entity::find()
                .all(&db)
                .await
                .unwrap(),
            budget
        );
        assert_eq!(
            crate::entity::model_egress_receipt::Entity::find()
                .all(&db)
                .await
                .unwrap()
                .len(),
            1
        );
        tokio::time::timeout(
            desk_diagnose_core::test_timing::MODEL_IO_TIMEOUT,
            handle.stop(false),
        )
        .await
        .unwrap();
        tokio::time::timeout(
            desk_diagnose_core::test_timing::MODEL_IO_TIMEOUT,
            server_task,
        )
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    }
}
