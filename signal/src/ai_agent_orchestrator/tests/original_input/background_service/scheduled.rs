//! The task tools of a scheduled turn in a personal conversation without a
//! fixed device, driven through the host's real tool entries: they reach the
//! owner's service on the bound device only while the turn's run still holds
//! the conversation. After the run alone was cancelled, the main session was
//! stopped or a later turn began, `read_task_output` sends the device nothing
//! and `stop_task` writes no stop.
use super::super::command_exemption::device_received_frame;
use super::*;
use crate::schedule_store::{ClaimedContinuation, ContinuationClaim, ScheduleStore};
use desk_agent_protocol::schedule::{
    ScheduleCreation, ScheduleCreationSource, ScheduleRule, ScheduleSpec, ScheduleUntil,
    ScheduledTaskKind,
};
use desk_diagnose_core::session::PersistedAgentSession;
use sea_orm::{ActiveModelTrait, Set};

fn utc(ms: i64) -> String {
    sea_orm::prelude::DateTimeUtc::from_timestamp_millis(ms)
        .unwrap()
        .format("%Y-%m-%dT%H:%M:%SZ")
        .to_string()
}

/// A periodic AI-created continuation of the host's conversation on its
/// device, materialized and claimed while the owner's service runs.
async fn claim_scheduled_turn(host: &Host) -> (ScheduleStore, ClaimedContinuation) {
    let store = ScheduleStore::new(host.db.clone());
    let now = store.database_time().await.unwrap();
    let source = PersistedAgentSession::decode_json(
        &crate::entity::agent_session::Entity::find()
            .one(&host.db)
            .await
            .unwrap()
            .unwrap()
            .state_json,
    )
    .unwrap();
    // The fixture's input has no ledger entry or delegation group: the timer
    // continues the conversation as an input-free source.
    let mut unledgered = source.clone();
    unledgered.latest_input_seq = 0;
    unledgered.handled_input_seq = 0;
    save_state(host, &unledgered).await;
    let task = store
        .create_pending_task(
            1,
            &ScheduleCreation {
                time_confirmation: None,
                client_create_key: "scheduled-service".into(),
                kind: ScheduledTaskKind::ConversationResume,
                target_device_id: DEVICE.into(),
                title: "Sample the service".into(),
                prompt: "Sample the service output".into(),
                locale: None,
                model_id: None,
                spec: ScheduleSpec {
                    until: None,
                    schema_version: 1,
                    rule: ScheduleRule::Once {
                        at: utc(now + 600_000),
                    },
                },
                source_conversation_id: Some(RUN.into()),
                requirement_revision: Some(source.input_revision),
                creation_source: ScheduleCreationSource::Manual,
            },
            now,
        )
        .await
        .unwrap();
    let anchor = (now - 1_000) / 1000 * 1000;
    let mut active: crate::entity::agent_schedule::ActiveModel = task.into();
    active.status = Set("active".into());
    active.creation_source = Set("ai_proposal".into());
    active.spec_json = Set(serde_json::to_string(&ScheduleSpec {
        schema_version: 1,
        rule: ScheduleRule::Interval {
            every_seconds: 600,
            anchor_at: utc(anchor),
        },
        until: Some(ScheduleUntil {
            end_at: Some(utc(anchor + 3_600_000)),
            max_runs: Some(3),
        }),
    })
    .unwrap());
    active.next_run_at = Set(Some(anchor));
    let active = active.update(&host.db).await.unwrap();
    let queued = store
        .materialize_due(&active.schedule_id, active.revision)
        .await
        .unwrap()
        .unwrap();
    let claimed = store
        .claim_conversation_resume(ContinuationClaim {
            owner: 1,
            run_id: &queued.run_id,
            node_id: "scheduled-service",
            lease_seconds: 90,
            policy_revision: source.policy_revision,
            scope: source.scope_snapshot,
        })
        .await
        .unwrap();
    (store, claimed)
}

async fn save_state(host: &Host, session: &PersistedAgentSession) {
    let row = crate::entity::agent_session::Entity::find()
        .one(&host.db)
        .await
        .unwrap()
        .unwrap();
    let mut row: crate::entity::agent_session::ActiveModel = row.into();
    row.state_json = Set(session.encode_json_for_storage().unwrap());
    row.update(&host.db).await.unwrap();
}

#[actix_web::test]
async fn a_scheduled_turns_task_tools_reach_the_device_only_while_its_run_holds_the_conversation() {
    use desk_agent_protocol::exec::ExecRunMode;
    let _fixture = HOST_FIXTURE.lock().await;
    for case in ["live", "cancelled", "stopped", "next_turn"] {
        let (host, mut device) = new_host_with(Parent::Current, background_call()).await;
        let tools = host.tools(host.destination.clone());
        let Ok(ExecOutcome::Dispatched(action)) =
            dispatch(&host, &tools, &mut device, duplicate()).await
        else {
            panic!("expected the task id");
        };
        end_turn_with(&host, &action, ExecRunMode::Background).await;
        let (store, claimed) = claim_scheduled_turn(&host).await;
        let turn = claimed.session.clone();
        assert!(turn.scheduled_request.is_some());
        let service = task_of(&host).await;
        match case {
            "cancelled" => {
                store.cancel_run(1, &claimed.run.run_id).await.unwrap();
            }
            "stopped" => {
                crate::agent_subagent_store::SubAgentStore::new(host.db.clone())
                    .stop_for_owner(
                        RUN,
                        "1",
                        "",
                        &desk_agent_protocol::ai_agent::subagent::AiAgentStopControl {
                            client_request_id: "stop-scheduled-service".into(),
                            expected_input_revision: turn.input_revision,
                            expected_control_revision: turn.control_revision,
                            subagent_choice: None,
                        },
                    )
                    .await
                    .unwrap();
            }
            "next_turn" => {
                // Another turn holds the conversation now.
                let row = crate::entity::agent_session::Entity::find()
                    .one(&host.db)
                    .await
                    .unwrap()
                    .unwrap();
                let mut next = PersistedAgentSession::decode_json(&row.state_json).unwrap();
                next.current_turn_id = Some("next-turn".into());
                save_state(&host, &next).await;
            }
            _ => {}
        }
        if case == "live" {
            let (read, control) = tokio::join!(
                tools.command_read_output(&turn, &service.exec_request_id, 1024),
                answer_control(
                    &host,
                    &mut device,
                    ExecState::Running,
                    None,
                    Some(ExecOutputTail {
                        stdout: "sampled\n".into(),
                        stdout_total_bytes: 8,
                        ..Default::default()
                    })
                )
            );
            assert_eq!(control, ExecControlAction::ReadOutput { max_bytes: 1024 });
            let content: serde_json::Value =
                serde_json::from_str(&read.unwrap().output.content).unwrap();
            assert_eq!(content["stdout"], "sampled\n");
            continue;
        }
        let error = tools
            .command_read_output(&turn, &service.exec_request_id, 1024)
            .await
            .unwrap_err();
        assert!(
            error.message.contains("no longer holds"),
            "{case}: {error:?}"
        );
        assert!(!device_received_frame(&mut device).await, "{case}");
        let error = tools
            .command_stop(&turn, &service.exec_request_id)
            .await
            .unwrap_err();
        assert!(error.message.contains("not requested"), "{case}: {error:?}");
        assert!(!device_received_frame(&mut device).await, "{case}");
        let after = task_of(&host).await;
        assert!(after.cancel_requested_at.is_none(), "{case}");
        assert_eq!(after.status, service.status, "{case}");
    }
}
