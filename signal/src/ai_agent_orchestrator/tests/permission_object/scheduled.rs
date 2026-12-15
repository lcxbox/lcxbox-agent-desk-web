//! Original model-proposed permission resumed through a durable timer.
use super::*;
use crate::schedule_store::{ContinuationClaim, ContinuationLease, ScheduleStore};
use desk_agent_protocol::schedule::*;
use desk_diagnose_core::{
    seam::SessionSeam,
    session::{PersistedAgentSession, TurnState},
};

#[actix_web::test]
async fn scheduled_approval_does_not_reopen_terminal_output() {
    Box::pin(run_case(Some("scheduled_terminal"), ResumeMode::Scheduled)).await;
}

#[actix_web::test]
async fn scheduled_approval_reads_original_live_document_over_websocket() {
    Box::pin(run_case_with_live(None, ResumeMode::Scheduled, true)).await;
}

pub(super) async fn wait_for_permission(
    db: &DatabaseConnection,
    conversation: &str,
    request: &str,
) -> String {
    let row = crate::entity::agent_session::Entity::find()
        .filter(crate::entity::agent_session::Column::ConversationId.eq(conversation))
        .one(db)
        .await
        .unwrap()
        .unwrap();
    let session = PersistedAgentSession::decode_json(&row.state_json).unwrap();
    let store = ScheduleStore::new(db.clone());
    let task = store
        .create_pending_task(
            1,
            &ScheduleCreation {
                time_confirmation: None,
                client_create_key: "scheduled-read".into(),
                kind: ScheduledTaskKind::ConversationResume,
                target_device_id: "device".into(),
                title: "Continue original read".into(),
                prompt: "Continue".into(),
                locale: None,
                model_id: None,
                source_conversation_id: Some(conversation.into()),
                requirement_revision: Some(session.input_revision),
                creation_source: ScheduleCreationSource::Manual,
                spec: ScheduleSpec {
                    until: None,
                    schema_version: 1,
                    rule: ScheduleRule::Once {
                        at: format!(
                            "{:.0}",
                            jiff::Timestamp::now() + jiff::SignedDuration::from_secs(3)
                        ),
                    },
                },
            },
            store.database_time().await.unwrap(),
        )
        .await
        .unwrap();
    let task = store
        .activate_pending_for_test(1, &task.schedule_id, task.revision)
        .await
        .unwrap();
    let wait = task.next_run_at.unwrap() - store.database_time().await.unwrap() + 20;
    tokio::time::sleep(Duration::from_millis(wait.max(0) as u64)).await;
    let run = store
        .materialize_due(&task.schedule_id, task.revision)
        .await
        .unwrap()
        .unwrap();
    // The fixture reuses the owner turn's request as the run's own: a first
    // claim yields to an owner still waiting on a decision, so the request
    // and the owner turn's pause are set aside until the run holds the
    // conversation.
    let row = crate::entity::agent_session::Entity::find()
        .filter(crate::entity::agent_session::Column::ConversationId.eq(conversation))
        .one(db)
        .await
        .unwrap()
        .unwrap();
    let mut waiting = PersistedAgentSession::decode_json(&row.state_json).unwrap();
    let requests = std::mem::take(&mut waiting.permission_requests);
    waiting.terminal_permission_request_id = None;
    waiting
        .close_awaiting_permission(desk_diagnose_core::session::AWAITING_PERMISSION_INTERRUPTED)
        .unwrap();
    let mut set_aside: crate::entity::agent_session::ActiveModel = row.into();
    set_aside.state_json = sea_orm::Set(waiting.encode_json_for_storage().unwrap());
    sea_orm::ActiveModelTrait::update(set_aside, db)
        .await
        .unwrap();
    let mut claimed = store
        .claim_conversation_resume(ContinuationClaim {
            owner: 1,
            run_id: &run.run_id,
            node_id: "oss-scheduler",
            lease_seconds: 90,
            policy_revision: session.policy_revision,
            scope: session.scope_snapshot,
        })
        .await
        .unwrap();
    claimed.session.permission_requests = requests;
    claimed.session.finish_turn(
        TurnState::Idle,
        desk_utils::datetime::rfc3339(jiff::Timestamp::now()),
    );
    claimed.session.handled_input_seq = claimed.session.latest_input_seq;
    crate::agent_session_store::SignalAgentSessionStore::new(db.clone())
        .save(&mut claimed.session)
        .await
        .unwrap();
    store
        .await_continuation_permission(
            ContinuationLease {
                owner: 1,
                run_id: &run.run_id,
                node_id: "oss-scheduler",
                run_epoch: claimed.run.lease_epoch,
                session_token: claimed.session.lease_token,
            },
            request,
        )
        .await
        .unwrap();
    run.run_id
}
#[actix_web::test]
async fn scheduled_approval_revoked_after_claim_never_reads_from_the_device() {
    Box::pin(run_case_with_live(
        Some("scheduled_revoke"),
        ResumeMode::Scheduled,
        true,
    ))
    .await;
}

#[actix_web::test]
async fn scheduled_executor_scans_approval_and_reads_original_object_once() {
    Box::pin(run_case_with_live(None, ResumeMode::ScheduledScan, true)).await;
}

#[actix_web::test]
async fn scheduled_executor_periodic_loop_resumes_without_controller_wakeup() {
    Box::pin(run_case_with_live(None, ResumeMode::ScheduledLoop, true)).await;
}
