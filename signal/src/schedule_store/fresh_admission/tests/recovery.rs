//! A fresh run whose executor stopped with calls no action record answers.
use super::*;
use crate::entity::{
    agent_action_item, agent_capability_dispatch_outbox, agent_exec_task, agent_schedule_run,
};
use desk_diagnose_core::{
    chat::{ChatMessage, ToolCallRef},
    seam::SessionSeam,
    session::{ExecutionState, task_control_recovery},
};
use sea_orm::{ActiveModelTrait, PaginatorTrait, Set};

/// The run's turn asked for a `run_in_background` command, refused before
/// any authorization, and for task tools on a command task of the run;
/// its executor stopped before any of their results was saved. Recovery
/// writes the refusal, closes the task tools from the task row without
/// running them, dispatches nothing and settles the run.
#[actix_web::test]
async fn an_expired_fresh_run_closes_its_refused_service_and_task_tools() {
    for stop_recorded in [false, true] {
        let db = crate::config::test_support::Database::connect("sqlite::memory:")
            .await
            .unwrap();
        crate::db::initialize_schema(&db).await.unwrap();
        let (store, task) = enabled_fresh_task_on(db.clone(), None, 1, None).await;
        let queued = store
            .enqueue_manual(1, &task.schedule_id, "fresh-recovery")
            .await
            .unwrap();
        let connections = SharedConnectionMap::new();
        connections
            .write()
            .await
            .insert("node".into(), peer("node", &task.target_device_id).await);
        let gate = AiAgentGate::new(AiAgentSettings {
            revision: 1,
            enabled: true,
        });
        let mut session = store
            .claim_fresh_task(
                &connections,
                &gate,
                FreshTaskClaim {
                    owner: 1,
                    run_id: &queued.run_id,
                    node_id: "scheduler",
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
            .unwrap()
            .session;
        // A command task of this run settled earlier; it may hold a stop.
        let exec = crate::agent_exec_store::SignalAgentExecStore::new(db.clone());
        let finished = exec
            .create(
                "ex_finished",
                "generation-finished",
                &session.conversation_id,
                "earlier-call",
                "node",
                &task.target_device_id,
                desk_agent_data_store::datetime::utc_now(),
            )
            .await
            .unwrap();
        if stop_recorded {
            let mut stopped: agent_exec_task::ActiveModel = finished.into();
            stopped.cancel_requested_at = Set(Some(desk_agent_data_store::datetime::utc_now()));
            stopped.cancel_requested_by = Set(Some("1".into()));
            stopped.update(&db).await.unwrap();
        }
        let task_row = agent_exec_task::Entity::find().one(&db).await.unwrap();
        let calls = [
            (
                "service",
                desk_diagnose_core::command_confirmation::COMMAND_TOOL,
                r#"{"shell":"bash","command":"npm run dev","run_in_background":true}"#,
            ),
            (
                "read",
                desk_diagnose_core::wait_tools::READ_TASK_OUTPUT_TOOL_NAME,
                r#"{"background_task_id":"ex_finished"}"#,
            ),
            (
                "stop",
                desk_diagnose_core::wait_tools::STOP_TASK_TOOL_NAME,
                r#"{"background_task_id":"ex_finished"}"#,
            ),
        ];
        session.conversation.push(
            ChatMessage::agent_tool_calls(
                "step",
                "",
                calls
                    .iter()
                    .map(|(id, name, arguments)| ToolCallRef {
                        id: (*id).into(),
                        name: (*name).into(),
                        arguments_json: (*arguments).into(),
                    })
                    .collect(),
            )
            .with_turn_id(session.current_turn_id.clone().unwrap()),
        );
        crate::agent_session_store::SignalAgentSessionStore::new(db.clone())
            .save(&mut session)
            .await
            .unwrap();
        agent_schedule_run::Entity::update_many()
            .set(agent_schedule_run::ActiveModel {
                lease_deadline: Set(Some(jiff::Timestamp::now().as_millisecond() - 1)),
                ..Default::default()
            })
            .filter(agent_schedule_run::Column::Id.eq(queued.id))
            .exec(&db)
            .await
            .unwrap();
        let mut lapsed: agent_session::ActiveModel = agent_session::Entity::find()
            .one(&db)
            .await
            .unwrap()
            .unwrap()
            .into();
        lapsed.lease_deadline = Set(Some(
            desk_agent_data_store::datetime::utc_now() - std::time::Duration::from_secs(1),
        ));
        lapsed.update(&db).await.unwrap();

        assert!(
            store
                .recover_action_free_fresh_task(&queued.run_id)
                .await
                .unwrap()
        );
        let settled = agent_schedule_run::Entity::find_by_id(queued.id)
            .one(&db)
            .await
            .unwrap()
            .unwrap();
        assert!(settled.finished_at.is_some(), "{}", settled.status);
        let recovered = PersistedAgentSession::decode_json(
            &agent_session::Entity::find()
                .one(&db)
                .await
                .unwrap()
                .unwrap()
                .state_json,
        )
        .unwrap();
        let result = |call: &str| -> Vec<String> {
            recovered
                .conversation
                .iter()
                .filter(|message| message.tool_call_id.as_deref() == Some(call))
                .map(|message| message.text.clone())
                .collect()
        };
        assert_eq!(
            result("service"),
            [desk_diagnose_core::exec_tools::SCHEDULED_SERVICE_REFUSED]
        );
        assert_eq!(
            result("read"),
            [task_control_recovery::RECOVERED_READ_UNAVAILABLE]
        );
        assert_eq!(
            result("stop"),
            [if stop_recorded {
                desk_diagnose_core::wait_tools::stop_requested_content("ex_finished")
            } else {
                task_control_recovery::RECOVERED_STOP_NOT_RECORDED.to_owned()
            }]
        );
        assert!(recovered.unclosed_tool_call_ids().is_empty());
        assert_eq!(recovered.execution_state, ExecutionState::None);
        // Nothing was dispatched or run again.
        assert_eq!(
            agent_action_item::Entity::find().count(&db).await.unwrap(),
            0
        );
        assert_eq!(
            agent_capability_dispatch_outbox::Entity::find()
                .count(&db)
                .await
                .unwrap(),
            0
        );
        assert_eq!(
            agent_exec_task::Entity::find().one(&db).await.unwrap(),
            task_row
        );
    }
}
