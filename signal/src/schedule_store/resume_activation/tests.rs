use super::*;
use crate::entity::agent_session as session_row;
#[cfg(test)]
use desk_agent_data_store::entity_table::EntityTableExt;
use desk_agent_protocol::{
    AgentScope,
    schedule::{ScheduleRule, ScheduledTaskKind},
};
use desk_diagnose_core::session::{AgentSessionSurface, PersistedAgentSession};
use sea_orm::{ActiveModelTrait, ConnectionTrait, Schema};
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter, Set};

async fn fixture() -> (
    ScheduleStore,
    entity::Model,
    session_row::Model,
    PersistedAgentSession,
) {
    let store = super::super::tests::store().await;
    let schema = Schema::new(store.db.get_database_backend());
    store
        .db
        .execute(&schema.entity_table(session_row::Entity))
        .await
        .unwrap();
    crate::db::ensure_lifecycle_tables(&store.db).await;
    // A proposal may open the default AI review when a reviewer is configured.
    for mut table in [
        schema.entity_table(crate::entity::agent_approval_delegation::Entity),
        schema.entity_table(crate::entity::approval_model_probe_observation::Entity),
        schema.entity_table(crate::entity::model_probe_observation::Entity),
    ] {
        store.db.execute(table.if_not_exists()).await.unwrap();
    }
    let mut session = PersistedAgentSession::new(
        "source",
        "1",
        "device-1",
        1,
        AgentScope {
            granted: vec![],
            expires_at: None,
            policy_name: None,
        },
        "2026-09-06T00:00:00Z",
    );
    session.surface = AgentSessionSurface::AiAgent;
    session.begin_focus_epoch(1, Vec::<String>::new()).unwrap();
    session.input_revision = 1;
    session.bind_agent_input_targets(&[]).unwrap();
    let row = session_row::ActiveModel {
        conversation_id: Set("source".into()),
        actor_id: Set("1".into()),
        device_id: Set("device-1".into()),
        state_json: Set(session.encode_json_for_storage().unwrap()),
        version: Set(0),
        lease_token: Set(0),
        created_at: Set(desk_agent_data_store::datetime::utc_now()),
        updated_at: Set(desk_agent_data_store::datetime::utc_now()),
        ..Default::default()
    }
    .insert(&store.db)
    .await
    .unwrap();
    let mut draft = super::super::tests::draft();
    draft.kind = ScheduledTaskKind::ConversationResume;
    draft.source_conversation_id = Some("source".into());
    draft.requirement_revision = Some(1);
    draft.spec.rule = ScheduleRule::Once {
        at: fixture_run_at().format("%Y-%m-%dT%H:%M:%SZ").to_string(),
    };
    let task = store
        .create_pending_task(1, &draft, store.database_time().await.unwrap())
        .await
        .unwrap();
    (store, task, row, session)
}

/// Enable a pending continuation as owner creation does, with its receipt.
async fn activate(
    store: &ScheduleStore,
    owner: i32,
    schedule_id: &str,
    expected_revision: i64,
) -> Result<entity::Model, ScheduleStoreError> {
    let txn = crate::db::begin_write(&store.db, entity::Entity).await?;
    let task = find_task(&txn, owner, schedule_id, expected_revision).await?;
    let result = ScheduleStore::activate_on(&txn, owner, &task, false).await?;
    record_decision_on(&super::super::SignalScheduleHost, &txn, &result, None).await?;
    txn.commit().await?;
    Ok(result)
}

/// A pending AI fresh-task proposal from the fixture's source conversation.
async fn fresh_proposal(store: &ScheduleStore, session: &PersistedAgentSession) -> entity::Model {
    let mut draft = super::super::tests::draft();
    draft.client_create_key = "fresh-proposal".into();
    draft.creation_source = desk_agent_protocol::schedule::ScheduleCreationSource::AiProposal;
    let txn = crate::db::begin_write(&store.db, entity::Entity)
        .await
        .unwrap();
    let now = desk_agent_data_store::schedule::authority_now(&txn)
        .await
        .unwrap();
    let task = ScheduleStore::create_task_on(&txn, 1, &draft, now, Some(session))
        .await
        .unwrap();
    txn.commit().await.unwrap();
    task
}

/// Midnight UTC two days out: inside the default 30-day session retention.
fn fixture_run_at() -> sea_orm::prelude::DateTimeUtc {
    (desk_agent_data_store::datetime::utc_now()
        + desk_agent_data_store::datetime::database_interval(jiff::SignedDuration::from_hours(48)))
    .date_naive()
    .and_hms_opt(0, 0, 0)
    .unwrap()
    .and_utc()
}

#[tokio::test]
async fn confirmation_enables_once_with_receipt_without_granting_authority() {
    let (store, task, row, _) = fixture().await;
    let active = activate(&store, 1, &task.schedule_id, task.revision)
        .await
        .unwrap();
    assert_eq!(active.status, "active");
    assert_eq!(active.revision, task.revision + 1);
    assert_eq!(active.task_revision, task.task_revision);
    assert_eq!(active.requirement_revision, Some(1));
    assert_eq!(
        active.next_run_at,
        Some(fixture_run_at().timestamp_millis())
    );
    assert!(active.active_run_id.is_none());
    let updated = session_row::Entity::find_by_id(row.id)
        .one(&store.db)
        .await
        .unwrap()
        .unwrap();
    let before = PersistedAgentSession::decode_json(&row.state_json).unwrap();
    let after = PersistedAgentSession::decode_json(&updated.state_json).unwrap();
    assert_eq!(after.input_revision, before.input_revision);
    assert_eq!(after.latest_input_seq, before.latest_input_seq);
    assert_eq!(after.scope_snapshot, before.scope_snapshot);
    assert_eq!(after.conversation.len(), before.conversation.len() + 1);
    assert!(
        after
            .conversation
            .last()
            .unwrap()
            .text
            .contains("scheduled_task_activated")
    );
    assert!(matches!(
        activate(&store, 1, &task.schedule_id, task.revision).await,
        Err(ScheduleStoreError::Conflict)
    ));
    assert!(matches!(
        activate(&store, 2, &task.schedule_id, active.revision).await,
        Err(ScheduleStoreError::NotFound)
    ));
}

#[tokio::test]
async fn a_new_user_input_after_draft_creation_prevents_activation() {
    let (store, task, row, mut session) = fixture().await;
    session.begin_focus_epoch(2, Vec::<String>::new()).unwrap();
    session.input_revision = 2;
    let mut changed: session_row::ActiveModel = row.into();
    changed.state_json = Set(session.encode_json_for_storage().unwrap());
    changed.version = Set(1);
    changed.update(&store.db).await.unwrap();
    assert!(matches!(
        activate(&store, 1, &task.schedule_id, task.revision).await,
        Err(ScheduleStoreError::Conflict)
    ));
    assert_eq!(store.read(1, &task.schedule_id).await.unwrap(), task);
}

#[tokio::test]
async fn elapsed_time_rolls_back_the_confirmation_cas() {
    let (store, task, row, _) = fixture().await;
    let mut changed: entity::ActiveModel = task.clone().into();
    changed.spec_json =
        Set(r#"{"schema_version":1,"rule":{"kind":"once","at":"2000-01-01T00:00:00Z"}}"#.into());
    let expired = changed.update(&store.db).await.unwrap();
    assert!(matches!(
        activate(&store, 1, &task.schedule_id, task.revision).await,
        Err(ScheduleStoreError::ToolInput(_))
    ));
    assert_eq!(store.read(1, &task.schedule_id).await.unwrap(), expired);
    assert_eq!(
        session_row::Entity::find_by_id(row.id)
            .one(&store.db)
            .await
            .unwrap()
            .unwrap(),
        row
    );
}

#[tokio::test]
async fn activation_does_not_bypass_the_source_surface() {
    let (store, task, row, mut session) = fixture().await;
    session.surface = AgentSessionSurface::Unknown;
    let mut changed: session_row::ActiveModel = row.into();
    changed.state_json = Set(session.encode_json_for_storage().unwrap());
    changed.update(&store.db).await.unwrap();
    assert!(matches!(
        activate(&store, 1, &task.schedule_id, task.revision).await,
        Err(ScheduleStoreError::NotFound)
    ));
    assert_eq!(store.read(1, &task.schedule_id).await.unwrap(), task);
}

#[tokio::test]
async fn relative_activation_uses_confirmation_clock_and_preserves_requirement() {
    let (store, task, row, before) = fixture().await;
    entity::Entity::update_many().set(entity::ActiveModel {
        spec_json: Set(serde_json::json!({"schema_version":1,"rule":{"kind":"after_confirmation","delay_seconds":300}}).to_string()),
        ..Default::default()
    }).filter(entity::Column::Id.eq(task.id)).exec(&store.db).await.unwrap();
    let start = store.database_time().await.unwrap();
    let active = activate(&store, 1, &task.schedule_id, task.revision)
        .await
        .unwrap();
    let end = store.database_time().await.unwrap();
    let at = active.next_run_at.unwrap();
    assert!(at >= start + 300_000 && at <= end + 301_000);
    let spec: desk_agent_protocol::schedule::ScheduleSpec =
        serde_json::from_str(&active.spec_json).unwrap();
    assert!(matches!(spec.rule, ScheduleRule::Once { .. }));
    let updated = session_row::Entity::find_by_id(row.id)
        .one(&store.db)
        .await
        .unwrap()
        .unwrap();
    let after = PersistedAgentSession::decode_json(&updated.state_json).unwrap();
    assert_eq!(after.input_revision, before.input_revision);
    assert_eq!(after.latest_input_seq, before.latest_input_seq);
    assert!(
        after
            .conversation
            .last()
            .unwrap()
            .text
            .contains("scheduled_task_activated")
    );
    assert!(
        activate(&store, 1, &task.schedule_id, task.revision)
            .await
            .is_err()
    );
    assert_eq!(
        session_row::Entity::find_by_id(row.id)
            .one(&store.db)
            .await
            .unwrap()
            .unwrap(),
        updated
    );
}

#[tokio::test]
async fn fresh_task_edit_rejects_confirmation_delay_without_changing_the_task() {
    let (store, _, _, _) = fixture().await;
    let mut draft = super::super::tests::draft();
    draft.client_create_key = "fresh-delay-edit".into();
    let task = store
        .create_pending_task(1, &draft, store.database_time().await.unwrap())
        .await
        .unwrap();
    let spec = desk_agent_protocol::schedule::ScheduleSpec {
        until: None,
        schema_version: 1,
        rule: ScheduleRule::AfterConfirmation {
            every_seconds: None,
            delay_seconds: 300,
        },
    };
    assert!(
        store
            .change_time(1, &task.schedule_id, task.revision, &spec)
            .await
            .is_err()
    );
    assert_eq!(store.read(1, &task.schedule_id).await.unwrap(), task);
}

#[tokio::test]
async fn rejection_records_a_durable_decision_and_cannot_activate() {
    let (store, _, row, before) = fixture().await;
    let task = fresh_proposal(&store, &before).await;
    assert_eq!(task.proposal_conversation_id.as_deref(), Some("source"));
    let rejected = store
        .delete(1, &task.schedule_id, task.revision)
        .await
        .unwrap();
    assert_eq!(rejected.status, "deleted");
    assert!(rejected.next_run_at.is_none());
    let row = session_row::Entity::find_by_id(row.id)
        .one(&store.db)
        .await
        .unwrap()
        .unwrap();
    let after = PersistedAgentSession::decode_json(&row.state_json).unwrap();
    assert_eq!(after.input_revision, before.input_revision);
    assert_eq!(after.scope_snapshot, before.scope_snapshot);
    let event: serde_json::Value =
        serde_json::from_str(&after.conversation.last().unwrap().text).unwrap();
    assert_eq!(event["event"], "scheduled_task_rejected");
    assert_eq!(event["decided_by"], "owner");
    assert!(
        store
            .decide_proposal(
                1,
                &task.schedule_id,
                rejected.revision,
                true,
                ProposalDecider::Owner
            )
            .await
            .is_err()
    );
}

/// The task records whether the approval AI approved it, so its runs
/// cannot use no-review.
#[tokio::test]
async fn an_ai_approval_is_recorded_on_the_task() {
    let ai = || {
        ProposalDecider::Ai(
            desk_diagnose_core::proposal_review::provenance::AiDecisionReason {
                reason: "The owner asked for it".into(),
                reason_code: "owner_requested".into(),
                provenance: desk_diagnose_core::proposal_review::provenance::ReviewProvenance {
                    feedback: None,
                    verifiable: false,
                    evidence: Vec::new(),
                    stored: Vec::new(),
                },
            },
        )
    };
    for (decider, by_ai) in [(ProposalDecider::Owner, false), (ai(), true)] {
        let (store, _, _, session) = fixture().await;
        let task = fresh_proposal(&store, &session).await;
        assert!(!task.approved_by_ai);
        let approved = store
            .decide_proposal(1, &task.schedule_id, task.revision, true, decider)
            .await
            .unwrap();
        assert_eq!(approved.status, "active");
        assert_eq!(approved.approved_by_ai, by_ai);
        assert_eq!(
            store
                .read(1, &task.schedule_id)
                .await
                .unwrap()
                .approved_by_ai,
            by_ai
        );
    }
}

#[tokio::test]
async fn orphan_proposal_can_still_be_rejected() {
    let (store, _, row, session) = fixture().await;
    let task = fresh_proposal(&store, &session).await;
    session_row::Entity::delete_by_id(row.id)
        .exec(&store.db)
        .await
        .unwrap();
    assert_eq!(
        store
            .delete(1, &task.schedule_id, task.revision)
            .await
            .unwrap()
            .status,
        "deleted"
    );
}

#[tokio::test]
async fn a_decision_records_the_resume_of_the_paused_proposing_turn() {
    exercise_live_review(false).await;
}

#[tokio::test]
async fn a_selectable_decision_records_the_resume_of_the_original_root() {
    exercise_live_review(true).await;
}

async fn exercise_live_review(selectable: bool) {
    for approve in [true, false] {
        let (store, _, row, mut session) = fixture().await;
        if selectable {
            session.input_revision += 1;
            session
                .begin_focus_epoch(session.input_revision, Vec::<String>::new())
                .unwrap();
            session.device_id.clear();
            session
                .bind_agent_input_targets(&[desk_diagnose_core::dynamic_run::AgentInputTarget {
                    reference: "device-1".into(),
                    device_id: "device-1".into(),
                    member_generation: None,
                }])
                .unwrap();
        }
        let call = begin_proposal_turn(
            &store,
            row,
            &mut session,
            serde_json::json!({"kind":"fresh_task","title":"Daily","prompt":"Say hello","rule":{"kind":"daily","utc_time":"06:00:00"}}),
        )
        .await;
        store
            .manage_from_session(
                &mut session,
                &call,
                &desk_diagnose_core::model_observability::tool::ToolObservation::default(),
            )
            .await
            .unwrap();
        let proposal: serde_json::Value =
            serde_json::from_str(&session.conversation.last().unwrap().text).unwrap();
        assert_eq!(proposal["awaiting_decision"], true);
        let pause = desk_diagnose_core::proposal_review::awaiting_proposal(
            &session,
            &call.id,
            "review-turn",
            1,
        )
        .unwrap();
        let id = pause.id.clone();
        assert_eq!(proposal["schedule_id"], id);
        let task = store.read(1, &id).await.unwrap();
        assert_eq!(task.status, "pending_review");
        // A decision while the proposing turn still runs is refused.
        assert!(matches!(
            store
                .decide_proposal(
                    1,
                    &task.schedule_id,
                    task.revision,
                    approve,
                    ProposalDecider::Owner
                )
                .await,
            Err(ScheduleStoreError::Conflict)
        ));
        let before = pause_session(&store, &mut session, pause).await;
        let decider = if approve {
            ProposalDecider::Owner
        } else {
            ProposalDecider::Ai(
                desk_diagnose_core::proposal_review::provenance::AiDecisionReason {
                    reason: "Not what the owner asked for".into(),
                    reason_code: "owner_not_requested".into(),
                    provenance: desk_diagnose_core::proposal_review::provenance::ReviewProvenance {
                        feedback: None,
                        verifiable: false,
                        evidence: Vec::new(),
                        stored: Vec::new(),
                    },
                },
            )
        };
        let decided = store
            .decide_proposal(1, &task.schedule_id, task.revision, approve, decider)
            .await
            .unwrap();
        assert_eq!(decided.status, if approve { "active" } else { "deleted" });
        let session = stored_session(&store, &session.conversation_id).await;
        assert_eq!(session.conversation.len(), before.conversation.len() + 1);
        // An owner decision is fixed server text and registers; an AI reason
        // without verified provenance keeps a data label and its code.
        let receipt = session.conversation.last().unwrap();
        let label = receipt.data_envelope.as_ref().unwrap();
        if approve {
            assert!(label.envelope_id.starts_with("composed-result-"));
        } else {
            assert!(label.envelope_id.starts_with("unverified-result-"));
            assert!(
                receipt
                    .text
                    .contains("\"reason_code\":\"owner_not_requested\"")
            );
        }
        // The pause remains until the decision-resume claim takes it.
        assert_eq!(session.decision_pause, before.decision_pause);
        let resume = desk_agent_data_store::entity::agent_decision_resume::Entity::find()
            .one(&store.db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            (
                resume.kind.as_str(),
                resume.request_id.as_str(),
                resume.state.as_str()
            ),
            ("schedule", id.as_str(), "pending")
        );
        let receipt: serde_json::Value =
            serde_json::from_str(&session.conversation.last().unwrap().text).unwrap();
        assert_eq!(
            receipt["event"],
            if approve {
                "scheduled_task_activated"
            } else {
                "scheduled_task_rejected"
            }
        );
        assert_eq!(
            receipt["decided_by"],
            if approve { "owner" } else { "approval_ai" }
        );
    }
}

/// Ends the proposing turn paused on `pause`, as the loop's settlement does,
/// and returns the stored session.
async fn pause_session(
    store: &ScheduleStore,
    session: &mut PersistedAgentSession,
    pause: desk_diagnose_core::proposal_review::DecisionPause,
) -> PersistedAgentSession {
    session.finish_turn(
        desk_diagnose_core::session::TurnState::Idle,
        "2026-09-09T00:00:01Z",
    );
    session.decision_pause = Some(pause);
    session.version += 1;
    session_row::Entity::update_many()
        .col_expr(
            session_row::Column::StateJson,
            sea_orm::sea_query::Expr::value(session.encode_json_for_storage().unwrap()),
        )
        .col_expr(
            session_row::Column::Version,
            sea_orm::sea_query::Expr::value(session.version),
        )
        .col_expr(
            session_row::Column::LeaseDeadline,
            sea_orm::sea_query::Expr::value(Option::<sea_orm::prelude::DateTimeUtc>::None),
        )
        .filter(session_row::Column::ConversationId.eq(&session.conversation_id))
        .exec(&store.db)
        .await
        .unwrap();
    stored_session(store, &session.conversation_id).await
}

async fn stored_session(store: &ScheduleStore, conversation: &str) -> PersistedAgentSession {
    let row = session_row::Entity::find()
        .filter(session_row::Column::ConversationId.eq(conversation))
        .one(&store.db)
        .await
        .unwrap()
        .unwrap();
    PersistedAgentSession::decode_json(&row.state_json).unwrap()
}

/// Put the session in a running turn whose agent message calls
/// `request_scheduled_task` with `arguments`.
async fn begin_proposal_turn(
    store: &ScheduleStore,
    row: session_row::Model,
    session: &mut PersistedAgentSession,
    arguments: serde_json::Value,
) -> desk_diagnose_core::chat::ToolCall {
    session
        .begin_turn(
            "review-turn",
            None,
            None,
            1,
            session.scope_snapshot.clone(),
            "2026-09-09T00:00:00Z",
        )
        .unwrap();
    let call = desk_diagnose_core::chat::ToolCall {
        id: "review-call".into(),
        name: desk_diagnose_core::schedule::proposal::REQUEST_SCHEDULE.into(),
        arguments_json: arguments.to_string(),
    };
    let mut parent = desk_diagnose_core::model_message_labels::model_bound_user_message(
        "assistant".into(),
        "Schedule hello".into(),
        desk_agent_protocol::data_lineage::DestinationIdentity::Model {
            connection_id: "gateway".into(),
            connection_revision: 1,
            model_id: "model".into(),
            profile_revision: 1,
        },
    )
    .unwrap();
    parent.role = desk_diagnose_core::chat::ChatRole::Assistant;
    parent.replay_disposition = Some(desk_diagnose_core::replay::ReplayDisposition::NotRequired {
        source_context_key: desk_diagnose_core::replay::SourceContextKey::derive(
            desk_diagnose_core::model_profile::WireProtocol::OpenAiChatCompletions,
            "test",
            "test",
            "test",
        ),
    });
    parent
        .tool_calls
        .push(desk_diagnose_core::chat::ToolCallRef {
            id: call.id.clone(),
            name: call.name.clone(),
            arguments_json: call.arguments_json.clone(),
        });
    session.conversation.push(parent);
    let mut changed: session_row::ActiveModel = row.into();
    changed.device_id = Set(session.device_id.clone());
    changed.state_json = Set(session.encode_json_for_storage().unwrap());
    changed.lease_token = Set(session.lease_token as i64);
    changed.lease_deadline = Set(Some(
        desk_agent_data_store::datetime::utc_now()
            + desk_agent_data_store::datetime::database_interval(jiff::SignedDuration::from_mins(
                5,
            )),
    ));
    changed.update(&store.db).await.unwrap();
    call
}

#[tokio::test]
async fn an_ai_conversation_timer_is_enabled_without_waiting() {
    let (store, _, row, mut session) = fixture().await;
    let call = begin_proposal_turn(
        &store,
        row,
        &mut session,
        serde_json::json!({"kind":"conversation_resume","title":"Later","prompt":"Say hello",
            "rule":{"kind":"after_confirmation","delay_seconds":60}}),
    )
    .await;
    let before = session.conversation.len();
    store
        .manage_from_session(
            &mut session,
            &call,
            &desk_diagnose_core::model_observability::tool::ToolObservation::default(),
        )
        .await
        .unwrap();
    // The tool result is the receipt; the turn keeps running and is not paused.
    assert!(
        desk_diagnose_core::proposal_review::awaiting_proposal(
            &session,
            &call.id,
            "review-turn",
            1
        )
        .is_none()
    );
    assert_eq!(session.conversation.len(), before + 1);
    let receipt: serde_json::Value =
        serde_json::from_str(&session.conversation.last().unwrap().text).unwrap();
    assert_eq!(receipt["awaiting_decision"], false);
    assert_eq!(receipt["state"], "active");
    let task = store
        .read(1, receipt["schedule_id"].as_str().unwrap())
        .await
        .unwrap();
    assert_eq!(task.status, "active");
    assert!(task.next_run_at.is_some());
    assert!(task.proposal_conversation_id.is_none());
}

#[tokio::test]
async fn owner_created_fresh_tasks_are_enabled_at_once() {
    let store = super::super::tests::store().await;
    let task = store
        .create_task(1, &super::super::tests::draft())
        .await
        .unwrap();
    assert_eq!(task.status, "active");
    assert!(task.next_run_at.is_some());
    assert!(task.proposal_conversation_id.is_none());
    let mut ai = super::super::tests::draft();
    ai.creation_source = desk_agent_protocol::schedule::ScheduleCreationSource::AiProposal;
    assert!(matches!(
        store.create_task(1, &ai).await,
        Err(ScheduleStoreError::Invalid)
    ));
}

#[tokio::test]
async fn pending_proposals_are_listed_and_manual_creation_is_atomic() {
    let (store, pending, _, _) = fixture().await;
    // A pending proposal is visible so the owner can decide it from the list.
    assert_eq!(store.list(1, 0, 100).await.unwrap().len(), 1);
    assert_eq!(
        store
            .search(1, 0, 100, None, None, None, None, None, false)
            .await
            .unwrap()
            .1,
        1
    );
    let mut draft = super::super::tests::draft();
    draft.kind = ScheduledTaskKind::ConversationResume;
    draft.source_conversation_id = Some("source".into());
    draft.requirement_revision = Some(1);
    draft.client_create_key = "manual-live".into();
    draft.spec.rule = ScheduleRule::AfterConfirmation {
        every_seconds: None,
        delay_seconds: 60,
    };
    draft.creation_source = desk_agent_protocol::schedule::ScheduleCreationSource::Manual;
    let active = store.create_task(1, &draft).await.unwrap();
    assert_eq!(active.status, "active");
    assert!(active.next_run_at.is_some());
    assert_eq!(store.create_task(1, &draft).await.unwrap(), active);
    assert_eq!(store.list(1, 0, 100).await.unwrap().len(), 2);
    draft.client_create_key = "invalid-source".into();
    draft.requirement_revision = Some(2);
    assert!(store.create_task(1, &draft).await.is_err());
    use sea_orm::PaginatorTrait;
    assert_eq!(entity::Entity::find().count(&store.db).await.unwrap(), 2);
    store
        .delete(1, &pending.schedule_id, pending.revision)
        .await
        .unwrap();
    assert_eq!(store.list(1, 0, 100).await.unwrap().len(), 1);
}

#[tokio::test]
async fn search_filters_conversation_before_pagination_and_counts() {
    let (store, task, _, _) = fixture().await;
    let mut row: entity::ActiveModel = task.clone().into();
    row.status = Set("completed".into());
    row.update(&store.db).await.unwrap();
    let mut other: entity::ActiveModel = task.clone().into();
    other.id = Default::default();
    other.schedule_id = Set("another-schedule".into());
    other.creation_identity = Set("another-create-key".into());
    other.source_conversation_id = Set(Some("other-conversation".into()));
    other.status = Set("active".into());
    other.insert(&store.db).await.unwrap();
    let (rows, total, attention) = store
        .search(
            1,
            0,
            1,
            Some("conversation_resume"),
            None,
            None,
            None,
            Some("source"),
            false,
        )
        .await
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].schedule_id, task.schedule_id);
    assert_eq!(rows[0].status, "completed");
    assert_eq!(total, 1);
    assert_eq!(attention, 0);
    let (other_rows, other_total, _) = store
        .search(
            1,
            0,
            1,
            None,
            None,
            None,
            None,
            Some("other-conversation"),
            false,
        )
        .await
        .unwrap();
    assert_eq!(other_rows[0].schedule_id, "another-schedule");
    assert_eq!(other_total, 1);
    assert!(
        store
            .search(1, 0, 10, None, None, None, None, Some("unknown"), false)
            .await
            .unwrap()
            .0
            .is_empty()
    );
    assert!(
        store
            .search(2, 0, 10, None, None, None, None, Some("source"), false)
            .await
            .unwrap()
            .0
            .is_empty()
    );
    assert!(
        store
            .search(
                1,
                0,
                10,
                None,
                None,
                None,
                Some("other-device"),
                Some("source"),
                false
            )
            .await
            .unwrap()
            .0
            .is_empty()
    );
    assert!(
        store
            .search(1, 0, 10, None, None, None, None, Some(""), false)
            .await
            .is_err()
    );
}

#[tokio::test]
async fn activation_rejects_a_continuation_past_the_session_retention_window() {
    let (store, task, _, _) = fixture().await;
    let mut config = crate::usage_retention::load(&store.db).await.unwrap();
    config.agent_session_days = 1;
    crate::usage_retention::save(&store.db, config)
        .await
        .unwrap();
    // The fixture runs two days out; a one-day window accepts at most one day
    // minus the reclaim safety margin.
    assert!(matches!(
        activate(&store, 1, &task.schedule_id, task.revision).await,
        Err(ScheduleStoreError::ExceedsSessionRetention {
            max_delay_seconds: 79_200
        })
    ));
    let unchanged = store.read(1, &task.schedule_id).await.unwrap();
    assert_eq!(unchanged.status, "pending_review");
    assert_eq!(unchanged.revision, task.revision);
    config.agent_session_days = 30;
    crate::usage_retention::save(&store.db, config)
        .await
        .unwrap();
    assert_eq!(
        activate(&store, 1, &task.schedule_id, task.revision)
            .await
            .unwrap()
            .status,
        "active"
    );
}

fn millis_of(instant: &str) -> i64 {
    instant.parse::<jiff::Timestamp>().unwrap().as_millisecond()
}

fn draft_spec(
    rule: serde_json::Value,
    until: Option<serde_json::Value>,
) -> desk_agent_protocol::schedule::ScheduleSpec {
    let mut spec = serde_json::json!({"schema_version":1,"rule":rule});
    if let Some(until) = until {
        spec["until"] = until;
    }
    serde_json::from_value(spec).unwrap()
}

#[tokio::test]
async fn a_recurring_ai_timer_is_published_and_its_end_fixed_by_the_creation_clock() {
    let (store, _, row, mut session) = fixture().await;
    let mut config = crate::usage_retention::load(&store.db).await.unwrap();
    config.agent_session_days = 1;
    crate::usage_retention::save(&store.db, config)
        .await
        .unwrap();
    // The requested end lies beyond the one-day window.
    let far = desk_agent_data_store::datetime::utc_now()
        + desk_agent_data_store::datetime::database_interval(jiff::SignedDuration::from_hours(120));
    let call = begin_proposal_turn(
        &store,
        row,
        &mut session,
        serde_json::json!({"kind":"conversation_resume","title":"Sample","prompt":"Sample the service",
            "rule":{"kind":"after_confirmation","delay_seconds":300,"every_seconds":600},
            "until":{"max_runs":3,"end_at":far.format("%Y-%m-%dT%H:%M:%SZ").to_string()}}),
    )
    .await;
    let start = store.database_time().await.unwrap();
    store
        .manage_from_session(
            &mut session,
            &call,
            &desk_diagnose_core::model_observability::tool::ToolObservation::default(),
        )
        .await
        .unwrap();
    let end = store.database_time().await.unwrap();
    let receipt: serde_json::Value =
        serde_json::from_str(&session.conversation.last().unwrap().text).unwrap();
    assert_eq!(receipt["state"], "active");
    let task = store
        .read(1, receipt["schedule_id"].as_str().unwrap())
        .await
        .unwrap();
    assert_eq!(task.status, "active");
    // Stored as the published interval, anchored at the creation clock.
    let spec: desk_agent_protocol::schedule::ScheduleSpec =
        serde_json::from_str(&task.spec_json).unwrap();
    let ScheduleRule::Interval {
        every_seconds,
        anchor_at,
    } = &spec.rule
    else {
        panic!("{spec:?}");
    };
    assert_eq!(*every_seconds, 600);
    let anchor = millis_of(anchor_at);
    assert!(anchor >= start + 300_000 && anchor <= end + 301_000);
    assert_eq!(task.next_run_at, Some(anchor));
    // The end is the window limit at creation, in whole seconds, not the
    // requested later instant.
    let until = spec.until.clone().unwrap();
    assert_eq!(until.max_runs, Some(3));
    let fixed = millis_of(until.end_at.as_deref().unwrap());
    let max_delay = desk_diagnose_core::schedule::retention::max_resume_delay_ms(
        desk_diagnose_core::schedule::retention::retention_ms_from_days(1),
    );
    assert_eq!(fixed % 1_000, 0);
    assert!(fixed >= (start + max_delay) / 1_000 * 1_000 && fixed <= end + max_delay);
    // The receipt shows the stored rule and bound.
    assert_eq!(receipt["rule"], serde_json::to_value(&spec.rule).unwrap());
    assert_eq!(receipt["until"], serde_json::to_value(&spec.until).unwrap());
}

#[tokio::test]
async fn an_ai_one_time_timer_cannot_be_edited_into_a_recurring_one() {
    let (store, _, row, mut session) = fixture().await;
    let call = begin_proposal_turn(
        &store,
        row,
        &mut session,
        serde_json::json!({"kind":"conversation_resume","title":"Later","prompt":"Say hello",
            "rule":{"kind":"after_confirmation","delay_seconds":60}}),
    )
    .await;
    store
        .manage_from_session(
            &mut session,
            &call,
            &desk_diagnose_core::model_observability::tool::ToolObservation::default(),
        )
        .await
        .unwrap();
    let receipt: serde_json::Value =
        serde_json::from_str(&session.conversation.last().unwrap().text).unwrap();
    // A one-time receipt has no bound.
    assert!(receipt.get("until").is_none());
    assert_eq!(receipt["rule"]["kind"], "once");
    let task = store
        .read(1, receipt["schedule_id"].as_str().unwrap())
        .await
        .unwrap();
    for spec in recurring_edits() {
        assert!(matches!(
            store
                .change_time(1, &task.schedule_id, task.revision, &spec)
                .await,
            Err(ScheduleStoreError::Invalid)
        ));
    }
    assert_eq!(store.read(1, &task.schedule_id).await.unwrap(), task);
}

fn recurring_edits() -> Vec<desk_agent_protocol::schedule::ScheduleSpec> {
    vec![
        draft_spec(
            serde_json::json!({"kind":"after_confirmation","delay_seconds":300,"every_seconds":600}),
            Some(serde_json::json!({"max_runs":3})),
        ),
        draft_spec(
            serde_json::json!({"kind":"interval","every_seconds":600,"anchor_at":"2099-01-01T00:00:00Z"}),
            Some(serde_json::json!({"max_runs":3})),
        ),
    ]
}

#[tokio::test]
async fn owner_edits_keep_tasks_unbounded_and_check_the_published_time() {
    let (store, task, _, _) = fixture().await;
    let task = activate(&store, 1, &task.schedule_id, task.revision)
        .await
        .unwrap();
    for spec in recurring_edits() {
        assert!(matches!(
            store
                .change_time(1, &task.schedule_id, task.revision, &spec)
                .await,
            Err(ScheduleStoreError::Invalid)
        ));
    }
    assert_eq!(store.read(1, &task.schedule_id).await.unwrap(), task);
    // A relative one-time edit is checked as the instant it publishes to.
    let mut config = crate::usage_retention::load(&store.db).await.unwrap();
    config.agent_session_days = 1;
    crate::usage_retention::save(&store.db, config)
        .await
        .unwrap();
    let too_late = draft_spec(
        serde_json::json!({"kind":"after_confirmation","delay_seconds":2 * 86_400}),
        None,
    );
    assert!(matches!(
        store
            .change_time(1, &task.schedule_id, task.revision, &too_late)
            .await,
        Err(ScheduleStoreError::ExceedsSessionRetention {
            max_delay_seconds: 79_200
        })
    ));
    let start = store.database_time().await.unwrap();
    let edited = store
        .change_time(
            1,
            &task.schedule_id,
            task.revision,
            &draft_spec(
                serde_json::json!({"kind":"after_confirmation","delay_seconds":300}),
                None,
            ),
        )
        .await
        .unwrap();
    assert!(edited.next_run_at.unwrap() >= start + 300_000);
    // A fresh task never carries until.
    let mut fresh = super::super::tests::draft();
    fresh.client_create_key = "fresh-until-edit".into();
    let fresh = store.create_task(1, &fresh).await.unwrap();
    let mut bounded = recurring_edits().pop().unwrap();
    assert!(matches!(
        store
            .change_time(1, &fresh.schedule_id, fresh.revision, &bounded)
            .await,
        Err(ScheduleStoreError::Invalid)
    ));
    bounded.until = None;
    store
        .change_time(1, &fresh.schedule_id, fresh.revision, &bounded)
        .await
        .unwrap();
}

include!("../../../../agent-data-store/tests/fixtures/schedule_resume.rs");
