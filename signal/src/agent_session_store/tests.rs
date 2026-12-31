#[tokio::test]
async fn conversation_title_is_metadata_and_stale_writes_cannot_replace_it() {
    let store = store().await;
    let mut session = store.claim_turn(claim("title-turn")).await.unwrap();
    session.surface = AgentSessionSurface::AiAgent;
    let txn = store.db.begin().await.unwrap();
    session.version = crate::agent_subagent_store::write_child_session_on(
        &txn,
        &session,
        desk_agent_data_store::datetime::utc_now(),
    )
    .await
    .unwrap();
    txn.commit().await.unwrap();
    let store = store.with_client_metadata(None, AgentSessionSurface::AiAgent);
    let before = agent_session::Entity::find()
        .one(&store.db)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        store.conversation_title_limit(&session).await.unwrap(),
        Some(40)
    );
    let mut foreign = session.clone();
    foreign.device_id = "another-device".into();
    let _ = store.save_conversation_title(&foreign, "Foreign").await;
    assert!(
        agent_session::Entity::find_by_id(before.id)
            .one(&store.db)
            .await
            .unwrap()
            .unwrap()
            .title
            .is_none()
    );
    store
        .save_conversation_title(&session, "Useful short title")
        .await
        .unwrap();
    let mut expected = before.clone();
    expected.title = Some("Useful short title".into());
    assert_eq!(
        agent_session::Entity::find_by_id(before.id)
            .one(&store.db)
            .await
            .unwrap()
            .unwrap(),
        expected
    );
    assert_eq!(
        store.conversation_title_limit(&session).await.unwrap(),
        None
    );
    store
        .save_conversation_title(&session, "Replacement")
        .await
        .unwrap();
    assert_eq!(
        agent_session::Entity::find_by_id(before.id)
            .one(&store.db)
            .await
            .unwrap()
            .unwrap(),
        expected
    );
    let list = store
        .list_ai_agent_sessions(&session.actor_id, &session.device_id, 10)
        .await
        .unwrap();
    assert_eq!(list[0].title.as_deref(), Some("Useful short title"));
    agent_session::Entity::update_many()
        .col_expr(
            agent_session::Column::Title,
            Expr::value(Option::<String>::None),
        )
        .col_expr(
            agent_session::Column::LeaseToken,
            Expr::value(before.lease_token + 1),
        )
        .filter(agent_session::Column::Id.eq(before.id))
        .exec(&store.db)
        .await
        .unwrap();
    store
        .save_conversation_title(&session, "Stale")
        .await
        .unwrap();
    assert!(
        agent_session::Entity::find_by_id(before.id)
            .one(&store.db)
            .await
            .unwrap()
            .unwrap()
            .title
            .is_none()
    );
}

#[tokio::test]
async fn unchanged_snapshot_is_readable_while_another_connection_holds_the_writer() {
    let directory = tempfile::tempdir().unwrap();
    let url = format!(
        "sqlite://{}?mode=rwc",
        directory.path().join("snapshot.db").display()
    );
    let db = crate::config::test_support::Database::connect(&url)
        .await
        .unwrap();
    crate::db::initialize_schema(&db).await.unwrap();
    db.execute_unprepared("PRAGMA journal_mode = WAL; PRAGMA busy_timeout = 100")
        .await
        .unwrap();
    let owner = SignalAgentSessionStore::new(db.clone());
    let mut session = owner.claim_turn(claim("snapshot-turn")).await.unwrap();
    session.surface = AgentSessionSurface::AiAgent;
    agent_session::Entity::update_many()
        .col_expr(
            agent_session::Column::StateJson,
            sea_orm::sea_query::Expr::value(session.encode_json_for_storage().unwrap()),
        )
        .filter(agent_session::Column::ConversationId.eq(&session.conversation_id))
        .exec(&db)
        .await
        .unwrap();
    let subject = (
        session.conversation_id.as_str(),
        session.actor_id.as_str(),
        session.device_id.as_str(),
    );
    let first = owner
        .read_agent_snapshot_for_subject(subject.0, subject.1, subject.2)
        .await
        .unwrap()
        .unwrap();

    let other = crate::config::test_support::Database::connect(&url)
        .await
        .unwrap();
    let writer = crate::db::begin_write(&other, agent_session::Entity)
        .await
        .unwrap();
    let unchanged = owner
        .read_agent_snapshot_for_subject(subject.0, subject.1, subject.2)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(unchanged.session.seq, first.session.seq);

    // Advancing the leaf presentation clock updates seq on the next read-only snapshot.
    desk_agent_data_store::agent_view_clock::bump_on(&writer, subject.0)
        .await
        .unwrap();
    writer.commit().await.unwrap();
    let changed = owner
        .read_agent_snapshot_for_subject(subject.0, subject.1, subject.2)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(changed.session.seq, first.session.seq + 1);
    assert_eq!(changed.session.session_generation, 1);
}

#[tokio::test]
async fn write_transaction_names_its_caller() {
    let owner = store().await;
    let txn = crate::db::begin_write(&owner.db, agent_session::Entity)
        .await
        .unwrap();
    assert_eq!(txn.holder().unwrap().file(), file!());
    txn.rollback().await.unwrap();
}

#[tokio::test]
async fn write_transaction_reports_its_statements_and_phases() {
    let owner = store().await;
    let txn = crate::db::begin_write(&owner.db, agent_session::Entity)
        .await
        .unwrap();
    txn.mark_phase("reserved");
    agent_session::Entity::find().one(&txn).await.unwrap();
    let summary = txn.hold_summary();
    assert!(summary.contains("statements=2"), "{summary}");
    assert!(summary.contains("reserved@"), "{summary}");
    txn.rollback().await.unwrap();
}

#[tokio::test]
async fn new_session_records_current_format_for_execution_scans() {
    let owner = store().await;
    let session = owner.claim_turn(claim("format-turn")).await.unwrap();
    let row = agent_session::Entity::find()
        .filter(agent_session::Column::ConversationId.eq(&session.conversation_id))
        .one(&owner.db)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        row.conversation_schema_version,
        Some(i32::from(
            desk_diagnose_core::session::CONVERSATION_SCHEMA_VERSION
        ))
    );
    assert_eq!(
        session.conversation_schema_version,
        desk_diagnose_core::session::CONVERSATION_SCHEMA_VERSION
    );
}

#[tokio::test]
async fn context_request_budget_survives_session_store_recreation() {
    use desk_diagnose_core::{
        context_usage::{ContextRequestBudget, ContextUsageBasis},
        model_context::PinnedContextPolicy,
        model_profile::WireProtocol,
        replay::SourceContextKey,
    };
    let owner = store().await;
    let mut session = owner.claim_turn(claim("budget-turn")).await.unwrap();
    let policy = PinnedContextPolicy::new(
        SourceContextKey::derive(WireProtocol::OpenAiChatCompletions, "test", "test", "test"),
        1,
        16_384,
    )
    .unwrap()
    .with_request_overhead_tokens(1024)
    .unwrap();
    let budget = ContextRequestBudget {
        system_prompt_tokens: 256,
        tool_definitions_tokens: 512,
        other_overhead_tokens: 256,
        skill_tokens: 0,
    };
    session.context_usage_basis = Some(
        ContextUsageBasis::observe(&session.conversation, &session.conversation, &policy)
            .with_request_budget(Some(budget.clone())),
    );
    session.finish_turn(
        TurnState::Idle,
        desk_utils::datetime::rfc3339(jiff::Timestamp::now()),
    );
    owner.save(&mut session).await.unwrap();
    let first = owner
        .read_snapshot(&session.conversation_id)
        .await
        .unwrap()
        .unwrap();
    let db = owner.db.clone();
    drop(owner);
    let reader = SignalAgentSessionStore::new(db);
    let second = reader
        .read_snapshot(&session.conversation_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(first.context_usage, second.context_usage);
    let usage = second.context_usage.unwrap();
    assert_eq!(usage.request_budget, Some(budget));
    assert_eq!(usage.trigger_limit_tokens, 12_288);
    assert_eq!(usage.history_limit_tokens, 11_264);
    assert_eq!(usage.history_used_tokens, 0);
}

#[tokio::test]
async fn conversation_list_prioritizes_running_before_recency_and_limit() {
    let store = store().await;
    for (id, active, age) in [
        ("idle-new", false, 1),
        ("running-old", true, 4),
        ("idle-old", false, 3),
        ("running-new", true, 2),
    ] {
        let mut params = claim(id);
        params.conversation_id = id.into();
        let mut session = store.claim_turn(params).await.unwrap();
        session.surface = AgentSessionSurface::AiAgent;
        if !active {
            session.finish_turn(
                TurnState::Idle,
                desk_utils::datetime::rfc3339(jiff::Timestamp::now()),
            );
        }
        let txn = store.db.begin().await.unwrap();
        let version = crate::agent_subagent_store::write_child_session_on(
            &txn,
            &session,
            desk_agent_data_store::datetime::utc_now(),
        )
        .await
        .unwrap();
        txn.commit().await.unwrap();
        session.version = version;
        agent_session::Entity::update_many()
            .col_expr(
                agent_session::Column::UpdatedAt,
                Expr::value(
                    desk_agent_data_store::datetime::utc_now()
                        - desk_agent_data_store::datetime::database_interval(
                            jiff::SignedDuration::from_hours(24 * age),
                        ),
                ),
            )
            .filter(agent_session::Column::ConversationId.eq(id))
            .exec(&store.db)
            .await
            .unwrap();
    }
    let rows = store
        .list_ai_agent_sessions("1", "device-1", 10)
        .await
        .unwrap();
    assert_eq!(
        rows.iter()
            .map(|row| row.session_id.as_str())
            .collect::<Vec<_>>(),
        ["running-new", "running-old", "idle-new", "idle-old"]
    );
    // Recent idle rows must not push older active sessions beyond the scan cap.
    for index in 0..8 {
        let id = format!("recent-idle-{index}");
        let mut params = claim(&id);
        params.conversation_id = id;
        let mut session = store.claim_turn(params).await.unwrap();
        session.surface = AgentSessionSurface::AiAgent;
        session.finish_turn(
            TurnState::Idle,
            desk_utils::datetime::rfc3339(jiff::Timestamp::now()),
        );
        let txn = store.db.begin().await.unwrap();
        let version = crate::agent_subagent_store::write_child_session_on(
            &txn,
            &session,
            desk_agent_data_store::datetime::utc_now(),
        )
        .await
        .unwrap();
        txn.commit().await.unwrap();
        session.version = version;
    }
    assert_eq!(
        store
            .list_ai_agent_sessions("1", "device-1", 1)
            .await
            .unwrap()[0]
            .session_id,
        "running-new"
    );
}

#[tokio::test]
async fn deleting_history_checks_subject_and_fences_running_writes() {
    deleting_history(false).await;
}

#[tokio::test]
async fn unreadable_history_is_listed_and_owner_deletable() {
    deleting_history(true).await;
}

async fn deleting_history(unreadable: bool) {
    let store = store()
        .await
        .with_client_metadata(Some("delete-client".into()), AgentSessionSurface::AiAgent);
    let schema = sea_orm::Schema::new(store.db.get_database_backend());
    store
        .db
        .execute(
            &schema
                .entity_table(crate::entity::agent_schedule::Entity)
                .if_not_exists()
                .to_owned(),
        )
        .await
        .unwrap();
    store
        .db
        .execute(
            &schema
                .entity_table(crate::entity::agent_attachment::Entity)
                .if_not_exists()
                .to_owned(),
        )
        .await
        .unwrap();
    store
        .db
        .execute(
            &schema
                .entity_table(crate::entity::agent_runtime::Entity)
                .if_not_exists()
                .to_owned(),
        )
        .await
        .unwrap();
    store
        .db
        .execute(
            &schema
                .entity_table(crate::entity::agent_file_recovery_cleanup::Entity)
                .if_not_exists()
                .to_owned(),
        )
        .await
        .unwrap();

    store
        .db
        .execute(
            &schema
                .entity_table(crate::entity::agent_grant_reservation::Entity)
                .if_not_exists()
                .to_owned(),
        )
        .await
        .unwrap();
    crate::db::ensure_lifecycle_tables(&store.db).await;
    let mut session = store.claim_turn(claim("delete-turn")).await.unwrap();
    store.save(&mut session).await.unwrap();
    // A running goal segment and a queued goal belong to the conversation.
    let goal = |id: &str| {
        desk_diagnose_core::goal::GoalRun::new(
            id.into(),
            "conversation-1".into(),
            "1".into(),
            desk_diagnose_core::dynamic_run::AgentInputTarget::fixed("device-1".into()),
            "device-1".into(),
            "Finish the report".into(),
            "message-1".into(),
            desk_diagnose_core::goal::GoalOpening::OwnerRequest,
            desk_diagnose_core::goal::GoalModelBinding {
                connection_id: "gateway".into(),
                connection_revision: 1,
                profile_revision: 1,
                model_id: "model".into(),
            },
            1,
            1_000,
            desk_diagnose_core::goal::GoalLimits::default(),
        )
        .unwrap()
    };
    let mut running = goal("goal-running");
    running.claim_slice(1_001).unwrap();
    {
        let txn = crate::db::begin_write(&store.db, agent_session::Entity)
            .await
            .unwrap();
        crate::agent_goal_store::insert_on(&txn, &running)
            .await
            .unwrap();
        txn.commit().await.unwrap();
    }
    assert!(
        store
            .delete_for_subject("conversation-1", "other", "device-1")
            .await
            .is_err()
    );
    assert!(
        store
            .read_snapshot("conversation-1")
            .await
            .unwrap()
            .is_some()
    );
    if unreadable {
        let original = agent_session::Entity::find()
            .filter(agent_session::Column::ConversationId.eq("conversation-1"))
            .one(&store.db)
            .await
            .unwrap()
            .unwrap();
        let mut value: serde_json::Value = serde_json::from_str(&original.state_json).unwrap();
        value["agent_data"] = serde_json::json!({"model_history_exclusions": []});
        agent_session::Entity::update_many()
            .col_expr(
                agent_session::Column::StateJson,
                Expr::value(value.to_string()),
            )
            .filter(agent_session::Column::Id.eq(original.id))
            .exec(&store.db)
            .await
            .unwrap();
        assert!(
            store
                .list_ai_agent_sessions("1", "device-1", 30)
                .await
                .unwrap()
                .is_empty()
        );
        let error = store
            .delete_for_subject("conversation-1", "1", "device-1")
            .await
            .unwrap_err();
        assert!(
            error
                .message
                .contains("Invalid current conversation snapshot")
        );
        value["conversation_schema_version"] =
            serde_json::json!(desk_diagnose_core::session::CONVERSATION_SCHEMA_VERSION - 1);
        value["agent_data"] = serde_json::json!({"model_history_exclusions": []});
        value["conversation"] = serde_json::json!([{"role": "user", "text": "Find my report"}]);
        let raw = value.to_string();
        assert!(PersistedAgentSession::decode_json(&raw).is_err());
        agent_session::Entity::update_many()
            .col_expr(
                agent_session::Column::ConversationSchemaVersion,
                Expr::value(
                    i32::from(desk_diagnose_core::session::CONVERSATION_SCHEMA_VERSION) - 1,
                ),
            )
            .col_expr(agent_session::Column::StateJson, Expr::value(raw))
            .filter(agent_session::Column::Id.eq(original.id))
            .exec(&store.db)
            .await
            .unwrap();
        let rows = store
            .list_ai_agent_sessions("1", "device-1", 30)
            .await
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].session_id, "conversation-1");
        assert!(rows[0].client_conversation_id.is_none());
        assert_eq!(rows[0].title.as_deref(), Some("Find my report"));
        assert!(
            store
                .list_ai_agent_sessions("other", "device-1", 30)
                .await
                .unwrap()
                .is_empty()
        );
        assert!(
            store
                .delete_for_subject("conversation-1", "1", "another-device")
                .await
                .is_err()
        );
    }
    assert_eq!(
        store
            .delete_for_subject("conversation-1", "1", "device-1")
            .await
            .unwrap(),
        session.current_request_id
    );
    assert!(
        store
            .read_snapshot("conversation-1")
            .await
            .unwrap()
            .is_none()
    );
    assert!(store.save(&mut session).await.is_err());
    // The goal no longer holds the owner/device running slot, and its
    // stale segment is fenced.
    let removed = crate::entity::agent_goal_run::Entity::find()
        .filter(crate::entity::agent_goal_run::Column::GoalId.eq("goal-running"))
        .one(&store.db)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(removed.status, "cancelled");
    let removed = crate::agent_goal_store::decode(&removed).unwrap();
    assert_eq!(
        removed.status_reason.as_deref(),
        Some("conversation_removed")
    );
    assert!(removed.lease_epoch > running.lease_epoch);
    assert_eq!(
        crate::entity::agent_goal_run::Entity::find()
            .filter(crate::entity::agent_goal_run::Column::Status.eq("running"))
            .all(&store.db)
            .await
            .unwrap()
            .len(),
        0
    );
    let cleanup = crate::entity::agent_file_recovery_cleanup::Entity::find_by_id("conversation-1")
        .one(&store.db)
        .await
        .unwrap()
        .expect("deletion must retain cleanup intent");
    assert_eq!(cleanup.actor_id, "1");
    assert_eq!(cleanup.device_id, "device-1".to_string());
    assert_eq!(cleanup.attempts, 0);
    assert!(cleanup.completed_at_unix_ms.is_none());
    assert!(
        cleanup
            .history_deleted_at_unix_ms
            .is_some_and(|time| time > 0)
    );

    assert!(
        store
            .list_ai_agent_sessions("1", "device-1", 30)
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn expired_lease_snapshot_does_not_keep_the_conversation_running() {
    let store = store().await;
    let mut session = store.claim_turn(claim("expired-snapshot")).await.unwrap();
    session.decision_pause = Some(desk_diagnose_core::proposal_review::DecisionPause {
        kind: desk_diagnose_core::proposal_review::DecisionKind::Schedule,
        id: "pending-timer".into(),
        turn_id: "turn".into(),
        call_id: "call".into(),
        input_revision: session.input_revision,
        requested_at_unix_ms: 1,
    });
    store.save(&mut session).await.unwrap();
    assert!(
        store
            .read_snapshot("conversation-1")
            .await
            .unwrap()
            .unwrap()
            .active
    );
    for deadline in [
        Some(
            desk_agent_data_store::datetime::utc_now()
                - desk_agent_data_store::datetime::database_interval(
                    jiff::SignedDuration::from_secs(1),
                ),
        ),
        None,
    ] {
        agent_session::Entity::update_many()
            .col_expr(agent_session::Column::LeaseDeadline, Expr::value(deadline))
            .filter(agent_session::Column::ConversationId.eq("conversation-1"))
            .exec(&store.db)
            .await
            .unwrap();
        let snapshot = store
            .read_snapshot("conversation-1")
            .await
            .unwrap()
            .unwrap();
        assert!(!snapshot.active);
        assert_eq!(snapshot.request_id, session.current_request_id);
        let row = agent_session::Entity::find()
            .filter(agent_session::Column::ConversationId.eq("conversation-1"))
            .one(&store.db)
            .await
            .unwrap()
            .unwrap();
        assert!(!snapshot_from_row(row.clone()).unwrap().active);
        let stored = PersistedAgentSession::decode_json(&row.state_json).unwrap();
        assert_eq!(stored.decision_pause, session.decision_pause);
        assert_eq!(stored.conversation, session.conversation);
        let mut raw = row;
        raw.state_json = "already decoded; not read by presentation".into();
        let snapshot = snapshot_from_session(raw, stored);
        assert!(!snapshot.active);
        assert_eq!(snapshot.request_id, session.current_request_id);
        assert_eq!(snapshot.messages, session.conversation);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn decoded_agent_snapshot_fits_small_stacks() {
    let store = store()
        .await
        .with_client_metadata(None, AgentSessionSurface::AiAgent);
    let session = store.claim_turn(claim("snapshot-stack")).await.unwrap();
    let expected = store
        .read_agent_snapshot_for_subject(
            &session.conversation_id,
            &session.actor_id,
            &session.device_id,
        )
        .await
        .unwrap()
        .unwrap();
    for bytes in [1024 * 1024, 2 * 1024 * 1024] {
        let store = store.clone();
        let run = session.conversation_id.clone();
        let actor = session.actor_id.clone();
        let device = session.device_id.clone();
        let handle = tokio::runtime::Handle::current();
        let snapshot = std::thread::Builder::new()
            .stack_size(bytes)
            .spawn(move || {
                let thread = std::thread::current().id();
                handle.block_on(async {
                    let snapshot = store
                        .read_agent_snapshot_for_subject(&run, &actor, &device)
                        .await;
                    assert_eq!(std::thread::current().id(), thread);
                    snapshot.unwrap().unwrap()
                })
            })
            .unwrap()
            .join()
            .unwrap();
        assert_eq!(snapshot.session.messages, expected.session.messages);
        assert_eq!(
            snapshot.session.input_revision,
            expected.session.input_revision
        );
        assert_eq!(snapshot.session.request_id, expected.session.request_id);
    }
}

use super::*;
mod permission_receipts;
use desk_agent_protocol::AgentScope;
use desk_agent_protocol::capability_grant::{CapabilityGrant, CapabilityGrantUsePolicy};
use desk_agent_protocol::capability_provider::{CapabilityEffect, ProductSurface};
use desk_agent_protocol::computer_use::{ObjectKind, ObjectRef};
use desk_agent_protocol::data_lineage::{
    ContentRef, DATA_ENVELOPE_SCHEMA_VERSION, DataEnvelope, DataProvenance, DestinationIdentity,
    RetentionBoundary, Sensitivity,
};
use desk_diagnose_core::capability_availability::CapabilityAvailability;
use desk_diagnose_core::context_attachment::{
    AttachmentBounds, AttachmentObjectRef, AttachmentStaleReason,
    CONTEXT_ATTACHMENT_SCHEMA_VERSION, ContextAttachmentKind,
};
use desk_diagnose_core::dynamic_run::{
    AgentRunEvent, AgentRunEventKind, GrantRequestItem, PERMISSION_REQUEST_SCHEMA_VERSION,
    PermissionDecisionItem, PermissionItemDecision, PermissionRequest, PermissionRequestState,
    PermissionRequestedEvent, TASK_STATUS_PROJECTION_SCHEMA_VERSION, TaskStatus, TaskStatusItem,
    TaskStatusProjection,
};
use desk_diagnose_core::session::{ExecutionState, TriggerOrigin, TurnState};
use sea_orm::{ConnectionTrait, Schema};

use crate::agent_run_event_store::{AppendUserFollowupParams, SignalAgentRunEventStore};

async fn store() -> SignalAgentSessionStore {
    store_at("sqlite::memory:").await
}

async fn store_at(url: &str) -> SignalAgentSessionStore {
    let db = crate::config::test_support::Database::connect(url)
        .await
        .unwrap();
    let schema = Schema::new(db.get_database_backend());
    db.execute(&schema.entity_table(crate::entity::model_egress_receipt::Entity))
        .await
        .unwrap();
    db.execute(&schema.entity_table(agent_session::Entity))
        .await
        .unwrap();
    db.execute(&schema.entity_table(crate::entity::agent_session_history_chunk::Entity))
        .await
        .unwrap();
    db.execute(&schema.entity_table(agent_goal_run::Entity))
        .await
        .unwrap();
    db.execute(&schema.entity_table(crate::entity::agent_goal_open_request::Entity))
        .await
        .unwrap();
    db.execute(&schema.entity_table(agent_exec_task::Entity))
        .await
        .unwrap();
    db.execute(&schema.entity_table(agent_run_event::Entity))
        .await
        .unwrap();
    db.execute(&schema.entity_table(crate::entity::agent_permission_resume::Entity))
        .await
        .unwrap();
    db.execute(&schema.entity_table(agent_capability_grant::Entity))
        .await
        .unwrap();
    crate::db::ensure_lifecycle_tables(&db).await;
    crate::agent_data_store::tests::ensure_tables(&db).await;
    SignalAgentSessionStore::new(db)
}

#[tokio::test]
async fn a_fixed_device_completion_cannot_overtake_the_owner_turn_or_reuse_its_chain() {
    use desk_diagnose_core::chat::{ChatMessage, ChatRole};
    let store = store().await;
    let selected = SignalAgentSessionStore::new(store.db.clone()).with_work_event("result".into());
    let mut params = claim("completion");
    params.trigger_origin = TriggerOrigin::WorkContinuation;
    assert!(matches!(
        selected.claim_turn(params.clone()).await,
        Err(ClaimError::Busy)
    ));
    let mut session = store.claim_turn(claim("turn-1")).await.unwrap();
    session.add_pending_auto_trigger(PendingAutoTrigger {
        work_id: 1,
        kind: WorkKind::AgentExec,
        execution_id: "e1".into(),
        tool_call_id: "call-1".into(),
        event_id: "result".into(),
        chain_id: session.chain_id.clone(),
        since: "2026-12-01T00:01:00Z".into(),
        binding: None,
    });
    session.automation_turns_used = 1;
    session
        .conversation
        .push(ChatMessage::tool_result("result", "call-1", "done"));
    session.input_revision = 2;
    session.latest_input_seq = 2;
    session.handled_input_seq = 1;
    session
        .conversation
        .push(ChatMessage::text("new", ChatRole::User, "adjust"));
    session.finish_turn(TurnState::Idle, "2026-12-01T00:01:01Z");
    store.save(&mut session).await.unwrap();
    let before = find(&store.db, "conversation-1").await.unwrap().unwrap();
    assert!(matches!(
        selected.claim_turn(params.clone()).await,
        Err(ClaimError::Busy)
    ));
    assert_eq!(
        find(&store.db, "conversation-1").await.unwrap().unwrap(),
        before
    );
    let mut claimed = store.claim_turn(claim("owner-2")).await.unwrap();
    claimed.conversation.last_mut().unwrap().turn_id = Some("owner-2".into());
    claimed.handled_input_seq = 2;
    claimed.finish_turn(TurnState::Idle, "2026-12-01T00:01:02Z");
    store.save(&mut claimed).await.unwrap();
    params.trigger_origin = TriggerOrigin::WorkCompletion {
        kind: WorkKind::AgentExec,
    };
    assert!(matches!(
        selected.claim_turn(params).await,
        Err(ClaimError::Busy)
    ));
    assert_eq!(claimed.automation_turns_used, 0);
    assert_eq!(claimed.conversation[0].text, "done");
}

#[tokio::test]
async fn scheduled_continuation_cannot_use_an_unfenced_session_claim() {
    let db = crate::config::test_support::Database::connect("sqlite::memory:")
        .await
        .unwrap();
    let store = SignalAgentSessionStore::new(db);
    let mut params = claim("scheduled");
    params.trigger_origin = desk_diagnose_core::session::TriggerOrigin::ScheduledContinuation;
    let Err(ClaimError::Backend(error)) = store.claim_turn(params).await else {
        panic!("unfenced continuation was accepted");
    };
    assert_eq!(
        error.message,
        "continuation requires its atomic source and session claim"
    );
}

fn claim(turn_id: &str) -> ClaimTurnParams {
    ClaimTurnParams {
        conversation_id: "conversation-1".into(),
        actor_id: "1".into(),
        device_id: "device-1".into(),
        policy_revision: desk_diagnose_core::agent_policy::PERSONAL_AGENT_POLICY_REVISION,
        current_pdp_scope: AgentScope {
            granted: vec![],
            expires_at: None,
            policy_name: None,
        },
        turn_id: turn_id.into(),
        request_id: Some(format!("request-{turn_id}")),
        connection_id: Some("browser-1".into()),
        trigger_origin: TriggerOrigin::User,
        now: desk_utils::datetime::rfc3339(jiff::Timestamp::now()),
    }
}

fn followup(event_id: &str, message_id: &str, text: &str) -> AppendUserFollowupParams {
    let digest = format!("{:x}", Sha256::digest(text.as_bytes()));
    let envelope = DataEnvelope {
        schema_version: DATA_ENVELOPE_SCHEMA_VERSION,
        envelope_id: format!("envelope-{message_id}"),
        content: ContentRef::ImmutableBlob {
            blob_id: format!("message-{message_id}"),
            sha256: digest.clone(),
            size_bytes: text.len() as u64,
            media_type: "text/plain;charset=utf-8".into(),
        },
        provenance: DataProvenance {
            source_provider_id: "ai-agent-user".into(),
            source_tool_name: "send-message".into(),
            source_object_id: Some(message_id.into()),
            source_envelope_ids: Vec::new(),
        },
        sensitivity: Sensitivity::UserContent,
        allowed_destinations: vec![DestinationIdentity::Model {
            connection_id: "gateway".into(),
            connection_revision: 1,
            model_id: "model".into(),
            profile_revision: 1,
        }],
        retention: RetentionBoundary {
            expires_at_unix_ms: None,
            delete_with_run: false,
        },
    };
    let mut message = desk_diagnose_core::chat::ChatMessage::text(
        message_id,
        desk_diagnose_core::chat::ChatRole::User,
        text,
    );
    message.data_envelope = Some(envelope);
    AppendUserFollowupParams {
        target_refs: Vec::new(),
        client_timezone: "UTC".into(),
        temporary_conversation: None,
        event_id: event_id.into(),
        run_id: "conversation-1".into(),
        client_conversation_id: Some("client-conversation-1".into()),
        actor_id: "1".into(),
        device_id: "device-1".into(),
        surface: AgentSessionSurface::AiAgent,
        policy_revision: 0,
        current_scope: claim("scope").current_pdp_scope,
        read_context: None,
        message,
        created_at: desk_utils::datetime::rfc3339(jiff::Timestamp::now()),
        entered_secret_refs: Vec::new(),
        upload_ids: Vec::new(),
        explicit_skills: Vec::new(),
        device_upload_inputs: Vec::new(),
        verified_device_uploads: Vec::new(),
    }
}

fn populate_thousand_turn_lcc_matrix(session: &mut PersistedAgentSession) {
    for index in 0..1_000 {
        session
            .conversation
            .push(desk_diagnose_core::chat::ChatMessage::text(
                format!("matrix-user-{index:04}"),
                desk_diagnose_core::chat::ChatRole::User,
                format!("unrelated user topic {index}"),
            ));
        session
            .conversation
            .push(desk_diagnose_core::chat::ChatMessage::text(
                format!("matrix-agent-{index:04}"),
                desk_diagnose_core::chat::ChatRole::Assistant,
                format!("bounded answer {index}"),
            ));
    }
    let mut unknown_call = desk_diagnose_core::chat::ChatMessage::agent_tool_calls(
        "matrix-unknown-call-message",
        "",
        vec![desk_diagnose_core::chat::ToolCallRef {
            id: "matrix-unknown-call".into(),
            name: "command_run".into(),
            arguments_json:
                r#"{"schema_version":2,"shell":"bash","command":"printf safe","timeout_ms":1000}"#
                    .into(),
        }],
    );
    unknown_call.replay_disposition =
        Some(desk_diagnose_core::replay::ReplayDisposition::NotRequired {
            source_context_key: desk_diagnose_core::replay::SourceContextKey::derive(
                desk_diagnose_core::model_profile::WireProtocol::OpenAiChatCompletions,
                "matrix",
                "matrix",
                "matrix",
            ),
        });
    session.conversation.push(unknown_call);
    session
        .conversation
        .push(desk_diagnose_core::chat::ChatMessage::tool_result(
            "matrix-unknown-placeholder",
            "matrix-unknown-call",
            "execution outcome unknown; the command may have executed; do not assume success",
        ));
    session.input_revision = 1_000;
    session.latest_input_seq = 1_000;
    session.handled_input_seq = 999;
    session.focus_epoch.input_revision = 1_000;
    session.capability_disclosure.reset_for_input(1_000);
    session.capability_disclosure.loaded_tool_names = vec!["system_read_info".into()];
    session.permission_requests = vec![PermissionRequest {
        input_source: None,
        schema_version: PERMISSION_REQUEST_SCHEMA_VERSION,
        request_id: "matrix-permission".into(),
        input_revision: 1_000,
        state: PermissionRequestState::Pending,
        items: vec![GrantRequestItem {
            command_confirmation: None,
            selected_device_target: None,
            launch_confirmation: None,
            skill_materialize_confirmation: None,
            item_id: "matrix-read".into(),
            provider_id: "file.read".into(),
            tool_name: "file_read_text".into(),
            expected_effect: CapabilityEffect::ReadFile,
            resource_scope: Vec::new(),
            operation_scope: Vec::new(),
            export_destinations: Vec::new(),
            canonical_input_json: None,
            canonical_input_digest_sha256: None,
            suggested_max_uses: 1,
            reason: "matrix permission".into(),
        }],
        created_at: "2026-09-03T00:00:00Z".into(),
        group: None,
    }];
    session.pending_auto_triggers = vec![PendingAutoTrigger {
        work_id: 42,
        kind: WorkKind::CapabilityProvider,
        execution_id: "matrix-background-execution".into(),
        tool_call_id: "matrix-background-call".into(),
        event_id: "matrix-background-event".into(),
        chain_id: "matrix-old-chain".into(),
        since: "2026-09-03T00:00:01Z".into(),
        binding: None,
    }];
    session.execution_state = ExecutionState::OutcomeUnknown {
        action: ActionIdentity::agent_exec(41, "matrix-request", "matrix-execution"),
        placeholder_message_id: "matrix-unknown-placeholder".into(),
        since: "2026-09-03T00:00:02Z".into(),
    };
}

#[tokio::test]
async fn task_status_projection_and_event_commit_together() {
    let store = store().await;
    let mut session = store.claim_turn(claim("status-turn")).await.unwrap();
    session.input_revision = 1;
    session.latest_input_seq = 1;
    session.last_event_seq = 1;
    session.focus_epoch.input_revision = 1;
    session.capability_disclosure.focus_input_revision = 1;
    let projection = TaskStatusProjection {
        schema_version: TASK_STATUS_PROJECTION_SCHEMA_VERSION,
        revision: 1,
        items: vec![TaskStatusItem {
            item_id: "inspect".into(),
            description: "Inspect the workbook".into(),
            status: TaskStatus::InProgress,
            note: Some("sensitive note body".into()),
            last_updated_step_id: "step-1".into(),
            item_id_source_message_id: Some("assistant-msg-1".into()),
            description_source_message_id: Some("assistant-msg-1".into()),
            note_source_message_id: Some("assistant-msg-1".into()),
        }],
        updated_at: "2026-08-26T00:00:00Z".into(),
    };
    session.task_status_projection = Some(projection.clone());
    session.focus_epoch.task_status_input_revision = Some(session.input_revision);
    let update = TaskStatusUpdatedEvent::from_projection(
        AgentRunEvent {
            schema_version: AGENT_RUN_EVENT_SCHEMA_VERSION,
            event_id: "status-event-1".into(),
            run_id: session.conversation_id.clone(),
            event_seq: 1,
            input_revision: 1,
            kind: AgentRunEventKind::TaskStatusUpdated,
            correlation_id: Some("call-1".into()),
            source_envelope_ids: Vec::new(),
            result_envelope_ids: Vec::new(),
            created_at: "2026-08-26T00:00:00Z".into(),
        },
        &projection,
        false,
        "assistant-msg-1".into(),
    );

    store
        .save_task_status_update(&mut session, &update)
        .await
        .unwrap();

    let row = agent_session::Entity::find()
        .filter(agent_session::Column::ConversationId.eq("conversation-1"))
        .one(&store.db)
        .await
        .unwrap()
        .unwrap();
    let stored = PersistedAgentSession::decode_json(&row.state_json).unwrap();
    assert_eq!(stored.task_status_projection, Some(projection));
    let events = agent_run_event::Entity::find()
        .filter(agent_run_event::Column::RunId.eq("conversation-1"))
        .all(&store.db)
        .await
        .unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].kind, "task_status_updated");
    assert_eq!(events[0].event_seq, 1);
    assert!(!events[0].payload_json.contains("Inspect the workbook"));
    assert!(!events[0].payload_json.contains("sensitive note body"));
    assert!(!events[0].payload_json.contains("\"inspect\""));
}

#[tokio::test]
async fn capability_disclosure_survives_sqlite_reopen_and_save_cas() {
    let directory = tempfile::tempdir().unwrap();
    let url = format!(
        "sqlite://{}?mode=rwc",
        directory.path().join("disclosure.db").display()
    );
    let db = crate::config::test_support::Database::connect(&url)
        .await
        .unwrap();
    let schema = Schema::new(db.get_database_backend());
    db.execute(&schema.entity_table(agent_session::Entity))
        .await
        .unwrap();
    db.execute(&schema.entity_table(crate::entity::agent_session_history_chunk::Entity))
        .await
        .unwrap();
    db.execute(&schema.entity_table(agent_exec_task::Entity))
        .await
        .unwrap();
    db.execute(&schema.entity_table(agent_run_event::Entity))
        .await
        .unwrap();
    db.execute(&schema.entity_table(crate::entity::agent_permission_resume::Entity))
        .await
        .unwrap();
    db.execute(&schema.entity_table(agent_capability_grant::Entity))
        .await
        .unwrap();
    crate::db::ensure_lifecycle_tables(&db).await;
    let first = SignalAgentSessionStore::new(db).with_client_metadata(
        Some("client-conversation-1".into()),
        AgentSessionSurface::AiAgent,
    );
    let mut session = first.claim_turn(claim("disclosure-turn")).await.unwrap();
    session.input_revision = 7;
    session.latest_input_seq = 7;
    session.focus_epoch.input_revision = 7;
    session.capability_disclosure.focus_input_revision = 7;
    session.capability_disclosure.updated_input_revision = 7;
    session.capability_disclosure.loaded_tool_names =
        vec!["document_inspect_file".into(), "system_read_info".into()];
    session.finish_turn(
        TurnState::Idle,
        desk_utils::datetime::rfc3339(jiff::Timestamp::now()),
    );
    first.save(&mut session).await.unwrap();
    let saved_version = session.version;
    first.db.close().await.unwrap();

    let reopened_db = crate::config::test_support::Database::connect(&url)
        .await
        .unwrap();
    let row = agent_session::Entity::find()
        .filter(agent_session::Column::ConversationId.eq("conversation-1"))
        .one(&reopened_db)
        .await
        .unwrap()
        .unwrap();
    let restored = PersistedAgentSession::decode_json(&row.state_json).unwrap();
    assert_eq!(restored.version, saved_version);
    assert_eq!(restored.capability_disclosure.focus_input_revision, 7);
    assert_eq!(restored.focus_epoch.input_revision, 7);
    assert_eq!(
        restored.capability_disclosure.loaded_tool_names,
        ["document_inspect_file", "system_read_info"]
    );

    let stale = SignalAgentSessionStore::new(reopened_db.clone()).with_client_metadata(
        Some("client-conversation-1".into()),
        AgentSessionSurface::AiAgent,
    );
    let owner = SignalAgentSessionStore::new(reopened_db).with_client_metadata(
        Some("client-conversation-1".into()),
        AgentSessionSurface::AiAgent,
    );
    let mut claimed = owner.claim_turn(claim("next-owner")).await.unwrap();
    let mut stale_snapshot = restored;
    stale_snapshot.turn_state = TurnState::Running;
    assert!(stale.save(&mut stale_snapshot).await.is_err());
    claimed.finish_turn(
        TurnState::Idle,
        desk_utils::datetime::rfc3339(jiff::Timestamp::now()),
    );
    owner.save(&mut claimed).await.unwrap();
}

#[tokio::test]
async fn obsolete_ai_agent_session_is_rejected_without_reinitializing_the_row() {
    let store = store().await.with_client_metadata(
        Some("client-conversation-1".into()),
        AgentSessionSurface::AiAgent,
    );
    let mut session = store.claim_turn(claim("current-schema")).await.unwrap();
    session.finish_turn(
        TurnState::Idle,
        desk_utils::datetime::rfc3339(jiff::Timestamp::now()),
    );
    store.save(&mut session).await.unwrap();

    let row = agent_session::Entity::find()
        .filter(agent_session::Column::ConversationId.eq("conversation-1"))
        .one(&store.db)
        .await
        .unwrap()
        .unwrap();
    let mut obsolete: serde_json::Value = serde_json::from_str(&row.state_json).unwrap();
    obsolete["conversation_schema_version"] = serde_json::json!(
        desk_diagnose_core::session::CONVERSATION_SCHEMA_VERSION.saturating_sub(1)
    );
    let obsolete_json = serde_json::to_string(&obsolete).unwrap();
    agent_session::Entity::update_many()
        .col_expr(
            agent_session::Column::StateJson,
            Expr::value(obsolete_json.clone()),
        )
        .filter(agent_session::Column::ConversationId.eq("conversation-1"))
        .exec(&store.db)
        .await
        .unwrap();

    let restarted = SignalAgentSessionStore::new(store.db.clone()).with_client_metadata(
        Some("client-conversation-1".into()),
        AgentSessionSurface::AiAgent,
    );
    assert!(matches!(
        restarted.claim_turn(claim("must-not-reinitialize")).await,
        Err(ClaimError::Backend(_))
    ));
    let unchanged = agent_session::Entity::find()
        .filter(agent_session::Column::ConversationId.eq("conversation-1"))
        .one(&store.db)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(unchanged.state_json, obsolete_json);
}

#[tokio::test]
async fn thousand_turn_lcc_matrix_survives_oss_restart_and_rejects_stale_writer() {
    let directory = tempfile::tempdir().unwrap();
    let url = format!(
        "sqlite://{}?mode=rwc",
        directory.path().join("lcc-matrix.db").display()
    );
    let db = crate::config::test_support::Database::connect(&url)
        .await
        .unwrap();
    let schema = Schema::new(db.get_database_backend());
    db.execute(&schema.entity_table(agent_session::Entity))
        .await
        .unwrap();
    db.execute(&schema.entity_table(crate::entity::agent_session_history_chunk::Entity))
        .await
        .unwrap();
    db.execute(&schema.entity_table(agent_exec_task::Entity))
        .await
        .unwrap();
    db.execute(&schema.entity_table(agent_run_event::Entity))
        .await
        .unwrap();
    db.execute(&schema.entity_table(crate::entity::agent_permission_resume::Entity))
        .await
        .unwrap();
    db.execute(&schema.entity_table(agent_capability_grant::Entity))
        .await
        .unwrap();
    crate::db::ensure_lifecycle_tables(&db).await;
    let owner = SignalAgentSessionStore::new(db).with_client_metadata(
        Some("client-conversation-1".into()),
        AgentSessionSurface::AiAgent,
    );
    let mut session = owner.claim_turn(claim("matrix-owner")).await.unwrap();
    populate_thousand_turn_lcc_matrix(&mut session);
    session.finish_turn(
        TurnState::Idle,
        desk_utils::datetime::rfc3339(jiff::Timestamp::now()),
    );
    owner.save(&mut session).await.unwrap();
    let expected_version = session.version;
    owner.db.close().await.unwrap();

    let reopened_db = crate::config::test_support::Database::connect(&url)
        .await
        .unwrap();
    let row = agent_session::Entity::find()
        .filter(agent_session::Column::ConversationId.eq("conversation-1"))
        .one(&reopened_db)
        .await
        .unwrap()
        .unwrap();
    let restored = PersistedAgentSession::decode_json(&row.state_json).unwrap();
    assert_eq!(restored.version, expected_version);
    assert_eq!(restored.conversation.len(), 2_002);
    assert_eq!(restored.input_revision, 1_000);
    assert_eq!(restored.focus_epoch.input_revision, 1_000);
    assert_eq!(restored.permission_requests.len(), 1);
    assert_eq!(restored.pending_auto_triggers.len(), 1);
    assert!(matches!(
        restored.execution_state,
        ExecutionState::OutcomeUnknown { .. }
    ));

    let store_a = SignalAgentSessionStore::new(reopened_db.clone()).with_client_metadata(
        Some("client-conversation-1".into()),
        AgentSessionSurface::AiAgent,
    );
    let store_b = SignalAgentSessionStore::new(reopened_db).with_client_metadata(
        Some("client-conversation-1".into()),
        AgentSessionSurface::AiAgent,
    );
    let mut winner = store_a
        .claim_turn(claim("matrix-next-owner"))
        .await
        .unwrap();
    let mut stale = winner.clone();
    winner.finish_turn(
        TurnState::Idle,
        desk_utils::datetime::rfc3339(jiff::Timestamp::now()),
    );
    store_a.save(&mut winner).await.unwrap();
    stale.finish_turn(
        TurnState::Idle,
        desk_utils::datetime::rfc3339(jiff::Timestamp::now()),
    );
    assert!(store_b.save(&mut stale).await.is_err());
}

#[tokio::test]
async fn permission_request_event_is_atomic_and_new_input_fences_approval() {
    let store = store().await.with_client_metadata(
        Some("client-conversation-1".into()),
        AgentSessionSurface::AiAgent,
    );
    let events = SignalAgentRunEventStore::new(store.db.clone());
    events
        .append_user_followup(&followup("followup-1", "user-1", "first"))
        .await
        .unwrap();
    let mut session = store.claim_turn(claim("permission-turn")).await.unwrap();
    let request = PermissionRequest {
        input_source: None,
        schema_version: PERMISSION_REQUEST_SCHEMA_VERSION,
        request_id: "permission-1".into(),
        input_revision: 1,
        state: PermissionRequestState::Pending,
        items: vec![GrantRequestItem {
            command_confirmation: None,
            selected_device_target: Some(
                desk_diagnose_core::request_devices::SelectedDeviceTarget {
                    device_id: "device-1".to_owned(),
                    target_ref: "device-1".to_owned(),
                    connection_id: "host".into(),
                    readiness_revision: 1,
                },
            ),
            launch_confirmation: None,
            skill_materialize_confirmation: None,
            item_id: "inspect".into(),
            provider_id: "desktop.session".into(),
            tool_name: "desktop_inspect_session".into(),
            expected_effect: CapabilityEffect::ReadDevice,
            resource_scope: vec!["target:device-1".into()],
            operation_scope: Vec::new(),
            export_destinations: Vec::new(),
            canonical_input_json: None,
            canonical_input_digest_sha256: None,
            suggested_max_uses: 1,
            reason: "Inspect the requested target".into(),
        }],
        created_at: "2026-08-26T00:00:00Z".into(),
        group: None,
    };
    session.add_permission_request(request.clone()).unwrap();
    session.last_event_seq = 2;
    let update = PermissionRequestedEvent {
        approval_mode_revision: None,
        event: AgentRunEvent {
            schema_version: AGENT_RUN_EVENT_SCHEMA_VERSION,
            event_id: "permission-event-1".into(),
            run_id: session.conversation_id.clone(),
            event_seq: 2,
            input_revision: 1,
            kind: AgentRunEventKind::PermissionRequested,
            correlation_id: Some(request.request_id.clone()),
            source_envelope_ids: Vec::new(),
            result_envelope_ids: Vec::new(),
            created_at: "2026-08-26T00:00:00Z".into(),
        },
        request,
    };
    store
        .save_permission_request(&mut session, &update)
        .await
        .unwrap();

    let second = events
        .append_user_followup(&followup("followup-2", "user-2", "correction"))
        .await
        .unwrap();
    assert_eq!(second.input_revision, 2);
    let snapshot = store
        .read_snapshot("conversation-1")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        snapshot.permission_requests[0].state,
        PermissionRequestState::NeedsRevalidation
    );
    assert!(!snapshot.permission_requests[0].state.can_user_decide());
    let rows = agent_run_event::Entity::find()
        .filter(agent_run_event::Column::RunId.eq("conversation-1"))
        .order_by_asc(agent_run_event::Column::EventSeq)
        .all(&store.db)
        .await
        .unwrap();
    assert_eq!(
        rows.iter().map(|row| row.kind.as_str()).collect::<Vec<_>>(),
        vec!["user_followup", "permission_requested", "user_followup"]
    );
}

#[tokio::test]
async fn permission_decision_mints_scoped_grant_but_never_dispatches() {
    let store = store().await.with_client_metadata(
        Some("client-conversation-1".into()),
        AgentSessionSurface::AiAgent,
    );
    let events = SignalAgentRunEventStore::new(store.db.clone());
    events
        .append_user_followup(&followup("followup-1", "user-1", "inspect the target"))
        .await
        .unwrap();
    let mut session = store.claim_turn(claim("permission-turn")).await.unwrap();
    session.policy_revision = 1;
    let request = PermissionRequest {
        input_source: None,
        schema_version: PERMISSION_REQUEST_SCHEMA_VERSION,
        request_id: "permission-1".into(),
        input_revision: 1,
        state: PermissionRequestState::Pending,
        items: vec![GrantRequestItem {
            command_confirmation: None,
            selected_device_target: Some(
                desk_diagnose_core::request_devices::SelectedDeviceTarget {
                    device_id: "device-1".to_owned(),
                    target_ref: "device-1".to_owned(),
                    connection_id: "host".into(),
                    readiness_revision: 3,
                },
            ),
            launch_confirmation: None,
            skill_materialize_confirmation: None,
            item_id: "inspect".into(),
            provider_id: "desktop.session".into(),
            tool_name: "desktop_inspect_session".into(),
            expected_effect: CapabilityEffect::ReadDevice,
            resource_scope: vec!["target:device-1".into()],
            operation_scope: vec!["observe".into()],
            export_destinations: Vec::new(),
            canonical_input_json: None,
            canonical_input_digest_sha256: None,
            suggested_max_uses: 1,
            reason: "Inspect the requested target".into(),
        }],
        created_at: "2026-08-26T00:00:00Z".into(),
        group: None,
    };
    session.add_permission_request(request.clone()).unwrap();
    session.last_event_seq = 2;
    let run_id = session.conversation_id.clone();
    store
        .save_permission_request(
            &mut session,
            &PermissionRequestedEvent {
                approval_mode_revision: None,
                event: AgentRunEvent {
                    schema_version: AGENT_RUN_EVENT_SCHEMA_VERSION,
                    event_id: "permission-event-1".into(),
                    run_id,
                    event_seq: 2,
                    input_revision: 1,
                    kind: AgentRunEventKind::PermissionRequested,
                    correlation_id: Some(request.request_id.clone()),
                    source_envelope_ids: Vec::new(),
                    result_envelope_ids: Vec::new(),
                    created_at: "2026-08-26T00:00:00Z".into(),
                },
                request,
            },
        )
        .await
        .unwrap();
    session.finish_turn(
        TurnState::Idle,
        desk_utils::datetime::rfc3339(jiff::Timestamp::now()),
    );
    store.save(&mut session).await.unwrap();

    let registry = desk_diagnose_core::ai_agent::ai_agent_provider_registry();
    let inventory = vec![CapabilityAvailability {
        provider_id: "desktop.session".into(),
        capability_id: "desktop.inspect.session".into(),
        tool_name: "desktop_inspect_session".into(),
        compiled: true,
        enabled: true,
        connected: true,
        ready: true,
        reason: None,
    }];
    let resulting_state = store
        .decide_permission_request(
            "conversation-1",
            "1",
            "device-1",
            "permission-1",
            vec![PermissionDecisionItem {
                item_id: "inspect".into(),
                decision: PermissionItemDecision::Approve {
                    resource_scope: vec!["target:device-1".into()],
                    operation_scope: vec!["observe".into()],
                    export_destinations: Vec::new(),
                    max_uses: 1,
                },
            }],
            PermissionGrantIssuanceContext {
                surface: ProductSurface::OssPersonalOwner,
                registry: &registry,
                inventory: &inventory,
                readiness_revision: 3,
                now_unix_ms: 1_000,
                implicit_fresh_object_refs: &[],
            },
            "2026-08-26T00:01:00Z",
        )
        .await
        .unwrap();
    assert_eq!(resulting_state.state, PermissionRequestState::Approved);
    assert!(resulting_state.newly_recorded);

    let snapshot = store
        .read_snapshot("conversation-1")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        snapshot.permission_requests[0].state,
        PermissionRequestState::Approved
    );
    let rows = agent_run_event::Entity::find()
        .filter(agent_run_event::Column::RunId.eq("conversation-1"))
        .order_by_asc(agent_run_event::Column::EventSeq)
        .all(&store.db)
        .await
        .unwrap();
    assert_eq!(
        rows.iter().map(|row| row.kind.as_str()).collect::<Vec<_>>(),
        vec![
            "user_followup",
            "permission_requested",
            "permission_decided"
        ]
    );
    assert!(
        rows[2]
            .payload_json
            .contains("\"resulting_state\":\"approved\"")
    );
    assert!(!rows[2].payload_json.contains("dispatch"));
    let grants = agent_capability_grant::Entity::find()
        .all(&store.db)
        .await
        .unwrap();
    assert_eq!(grants.len(), 1);
    let grant: CapabilityGrant = serde_json::from_str(&grants[0].payload_json).unwrap();
    assert_eq!(grant.provider_id, "desktop.session");
    assert_eq!(grant.capability_id, "desktop.inspect.session");
    assert_eq!(grant.resource_scope, vec!["target:device-1"]);
    assert_eq!(grant.operation_scope, vec!["observe"]);
    assert_eq!(grant.remaining_uses, 1);
    assert!(grant.revoked_at_unix_ms.is_none());
    assert_eq!(
        grant.risk_tier,
        desk_agent_protocol::capability_grant::CapabilityRiskTier::R1
    );
}

#[tokio::test]
async fn semantic_ui_grant_requires_application_scope_and_rejects_exact_authority() {
    let store = store().await;
    let mut session = store.claim_turn(claim("ui-action-turn")).await.unwrap();
    session.input_revision = 1;
    session.policy_revision = 1;
    session.adopt_client_metadata(Some("client"), AgentSessionSurface::AiAgent);
    session.bind_agent_input_targets(&[]).unwrap();
    let target = ObjectRef {
        token: "signed-ui-element-token".into(),
        snapshot_id: "snapshot-1".into(),
        object_kind: ObjectKind::Application,
    };
    let canonical_input_json = serde_json::json!({
        "application_scope": {"application": target,"actions":["focus"]},
    })
    .to_string();
    let canonical_input_digest_sha256 =
        format!("{:x}", Sha256::digest(canonical_input_json.as_bytes()));
    let exact_resource_scope = desk_diagnose_core::application_ui::resource(&target);
    let request = PermissionRequest {
        input_source: None,
        schema_version: PERMISSION_REQUEST_SCHEMA_VERSION,
        request_id: "permission-ui-action".into(),
        input_revision: 1,
        state: PermissionRequestState::Pending,
        items: vec![GrantRequestItem {
            command_confirmation: None,
            selected_device_target: Some(
                desk_diagnose_core::request_devices::SelectedDeviceTarget {
                    device_id: "device-1".to_owned(),
                    target_ref: "device-1".to_owned(),
                    connection_id: "host".into(),
                    readiness_revision: 7,
                },
            ),
            launch_confirmation: None,
            skill_materialize_confirmation: None,
            item_id: "ui-action".into(),
            provider_id: desk_diagnose_core::ai_agent::DESKTOP_UI_ACTION_PROVIDER_ID.into(),
            tool_name: desk_agent_protocol::tool_names::DESKTOP_RUN_UI_ACTIONS.into(),
            expected_effect: CapabilityEffect::MutateApplication,
            resource_scope: exact_resource_scope.clone(),
            operation_scope: vec!["ui:focus".into()],
            export_destinations: Vec::new(),
            canonical_input_json: Some(canonical_input_json),
            canonical_input_digest_sha256: Some(canonical_input_digest_sha256.clone()),
            suggested_max_uses: 1,
            reason: "Focus the selected UI element".into(),
        }],
        created_at: "2026-08-26T00:00:00Z".into(),
        group: None,
    };
    let mut decisions = vec![PermissionDecisionItem {
        item_id: "ui-action".into(),
        decision: PermissionItemDecision::Approve {
            resource_scope: vec!["display-label-cannot-authorize".into()],
            operation_scope: vec!["widened-operation".into()],
            export_destinations: vec![DestinationIdentity::EmailAccount {
                account_id: "must-not-survive".into(),
            }],
            max_uses: 1,
        },
    }];
    let registry = desk_diagnose_core::ai_agent::ai_agent_provider_registry();
    let inventory = vec![CapabilityAvailability {
        provider_id: desk_diagnose_core::ai_agent::DESKTOP_UI_ACTION_PROVIDER_ID.into(),
        capability_id: desk_diagnose_core::ai_agent::DESKTOP_UI_ACTION_CAPABILITY_ID.into(),
        tool_name: desk_agent_protocol::tool_names::DESKTOP_RUN_UI_ACTIONS.into(),
        compiled: true,
        enabled: true,
        connected: true,
        ready: true,
        reason: None,
    }];

    let context = PermissionGrantIssuanceContext {
        surface: ProductSurface::OssPersonalOwner,
        registry: &registry,
        inventory: &inventory,
        readiness_revision: 7,
        now_unix_ms: 1_000,
        implicit_fresh_object_refs: &[],
    };
    assert!(build_permission_grants(&session, &request, &decisions, &context, None).is_err());
    decisions[0].decision = PermissionItemDecision::Approve {
        resource_scope: exact_resource_scope.clone(),
        operation_scope: request.items[0].operation_scope.clone(),
        export_destinations: Vec::new(),
        max_uses: 1,
    };
    let grants = build_permission_grants(&session, &request, &decisions, &context, None).unwrap();

    assert_eq!(grants.len(), 1);
    let grant = &grants[0];
    assert_eq!(grant.resource_scope, exact_resource_scope);
    assert_eq!(grant.operation_scope, vec!["ui:focus"]);
    assert!(grant.export_destinations.is_empty());
    assert_eq!(grant.remaining_uses, 1);
    assert_eq!(grant.limits.max_calls, 1);
    assert_eq!(grant.use_policy, CapabilityGrantUsePolicy::Reusable);
    assert!(grant.canonical_input_digest_sha256.is_none());
    let mut exact_request = request.clone();
    exact_request.items[0].canonical_input_json =
        Some(serde_json::json!({"target":target,"action":{"kind":"focus"}}).to_string());
    assert!(build_permission_grants(&session, &exact_request, &decisions, &context, None).is_err());
    decisions[0].decision = PermissionItemDecision::Approve {
        resource_scope: Vec::new(),
        operation_scope: Vec::new(),
        export_destinations: Vec::new(),
        max_uses: 1,
    };
    assert!(build_permission_grants(&session, &request, &decisions, &context, None).is_err());
}

#[tokio::test]
async fn newer_followup_supersedes_read_turn_and_preserves_tool_order() {
    use desk_diagnose_core::chat::{ChatMessage, ChatRole, ToolCallRef};

    let store = store().await.with_client_metadata(
        Some("client-conversation-1".into()),
        AgentSessionSurface::AiAgent,
    );
    let events = SignalAgentRunEventStore::new(store.db.clone());
    events
        .append_user_followup(&followup("followup-1", "user-1", "first"))
        .await
        .unwrap();
    let mut stale = store.claim_turn(claim("turn-1")).await.unwrap();
    stale.conversation.push(ChatMessage::agent_tool_calls(
        "agent-tools",
        String::new(),
        vec![ToolCallRef {
            id: "read-call-1".into(),
            name: "inspect_system".into(),
            arguments_json: "{}".into(),
        }],
    ));
    store.save(&mut stale).await.unwrap();

    // A separately saved runtime event is not a newly accepted user input.
    let destination = desk_agent_protocol::data_lineage::DestinationIdentity::Model {
        connection_id: "gateway".into(),
        connection_revision: 1,
        model_id: "model".into(),
        profile_revision: 1,
    };
    let original = desk_diagnose_core::model_message_labels::model_bound_user_message(
        "original-source".into(),
        "first".into(),
        destination.clone(),
    )
    .unwrap();
    let policy = desk_diagnose_core::model_egress::ModelEgressPolicy {
        destination,
        selected_source_tools: Default::default(),
        export_authorization_id: "test-export".into(),
        now_unix_ms: 1_000,
        byte_cap: desk_diagnose_core::sink_authorizer::MAX_SINK_BYTES,
        permission_resume: true,
    };
    let bridge = desk_diagnose_core::permission_resume::authorized_scheduled_resume_message(
        "scheduled-control".into(),
        &policy,
        &original,
    )
    .unwrap()
    .with_turn_id("turn-1");
    let mut current = stale.clone();
    current.conversation.push(bridge);
    store.save(&mut current).await.unwrap();

    let second = events
        .append_user_followup(&followup("followup-2", "user-2", "newer"))
        .await
        .unwrap();
    assert_eq!((second.input_seq, second.input_revision), (2, 2));
    stale.conversation.push(ChatMessage::tool_result(
        "read-result-1",
        "read-call-1",
        "completed read result",
    ));

    assert!(
        store
            .settle_superseded(
                &stale,
                &desk_utils::datetime::rfc3339(jiff::Timestamp::now())
            )
            .await
            .unwrap()
    );
    let snapshot = store
        .read_snapshot("conversation-1")
        .await
        .unwrap()
        .unwrap();
    assert!(!snapshot.active);
    assert_eq!(snapshot.input_revision, 2);
    assert_eq!(snapshot.handled_input_seq, 0);
    let ordered = snapshot
        .messages
        .iter()
        .map(|message| {
            (
                message.role,
                message.message_id.as_str(),
                message.tool_call_id.as_deref(),
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(
        ordered,
        vec![
            (ChatRole::User, "user-1", None),
            (ChatRole::Assistant, "agent-tools", None),
            (ChatRole::Tool, "read-result-1", Some("read-call-1")),
            (ChatRole::User, "user-2", None),
        ]
    );
    let row = find(&store.db, "conversation-1").await.unwrap().unwrap();
    let durable = PersistedAgentSession::decode_json(&row.state_json).unwrap();
    let control_index = durable
        .conversation
        .iter()
        .position(|m| m.message_id == "scheduled-control")
        .unwrap();
    let result_index = durable
        .conversation
        .iter()
        .position(|m| m.message_id == "read-result-1")
        .unwrap();
    assert!(
        control_index < result_index,
        "runtime control must not move with pending user input"
    );

    let ledger = agent_run_event::Entity::find()
        .filter(agent_run_event::Column::RunId.eq("conversation-1"))
        .order_by_asc(agent_run_event::Column::EventSeq)
        .all(&store.db)
        .await
        .unwrap();
    assert_eq!(
        ledger
            .iter()
            .map(|event| event.kind.as_str())
            .collect::<Vec<_>>(),
        vec!["user_followup", "user_followup", "superseded"]
    );
    assert_eq!(ledger[2].input_revision, 2);
}

fn context_attachment(
    id: &str,
    client_request_id: &str,
    incarnation: &str,
    now_unix_ms: u64,
) -> ContextAttachment {
    ContextAttachment {
        schema_version: CONTEXT_ATTACHMENT_SCHEMA_VERSION,
        attachment_id: id.into(),
        client_request_id: client_request_id.into(),
        actor_id: "1".into(),
        device_id: "device-1".into(),
        surface: AgentSessionSurface::AiAgent,
        kind: ContextAttachmentKind::InteractiveSession,
        object_ref: AttachmentObjectRef {
            opaque_token: format!("opaque-{id}"),
            object_incarnation: incarnation.into(),
            source_provider_id: "desktop.ui".into(),
            source_capability_id: "desktop.inspect.ui".into(),
        },
        bounds: AttachmentBounds {
            max_bytes: 1024,
            max_objects: 16,
        },
        display_summary: "desktop.ui.inspect on the current interactive session".into(),
        created_at_unix_ms: now_unix_ms,
        expires_at_unix_ms: now_unix_ms + 60_000,
        envelope: DataEnvelope {
            schema_version: DATA_ENVELOPE_SCHEMA_VERSION,
            envelope_id: format!("envelope-{id}"),
            content: ContentRef::EphemeralObservation {
                observation_id: format!("observation-{id}"),
                size_bytes: 1,
                expires_at_unix_ms: now_unix_ms + 60_000,
            },
            provenance: DataProvenance {
                source_provider_id: "desktop.ui".into(),
                source_tool_name: "desktop_inspect_ui".into(),
                source_object_id: Some(format!("opaque-{id}")),
                source_envelope_ids: Vec::new(),
            },
            sensitivity: Sensitivity::UserContent,
            allowed_destinations: Vec::new(),
            retention: RetentionBoundary {
                expires_at_unix_ms: Some(now_unix_ms + 60_000),
                delete_with_run: false,
            },
        },
        state: AttachmentState::Active,
    }
}

#[tokio::test]
async fn save_keeps_turn_image_in_memory_but_never_in_sqlite_session_json() {
    let store = store().await;
    let mut session = store.claim_turn(claim("visual-turn")).await.unwrap();
    let image_data_url = "data:image/jpeg;base64,AQID";
    session.conversation.push(
        desk_diagnose_core::chat::ChatMessage::tool_result(
            "visual-result",
            "screen-call",
            "screen metadata",
        )
        .with_image(image_data_url),
    );

    store.save(&mut session).await.unwrap();
    assert_eq!(
        session
            .conversation
            .last()
            .unwrap()
            .image_data_urls
            .first()
            .map(String::as_str),
        Some(image_data_url)
    );

    let row = agent_session::Entity::find()
        .one(&store.db)
        .await
        .unwrap()
        .unwrap();
    assert!(!row.state_json.contains(image_data_url));
    let persisted = PersistedAgentSession::decode_json(&row.state_json).unwrap();
    assert!(
        persisted
            .conversation
            .iter()
            .all(|message| !message.has_images())
    );
}

#[tokio::test]
async fn next_context_claim_purges_legacy_current_screen_metadata() {
    let base = store().await.with_client_metadata(
        Some("screen-client-conversation".into()),
        AgentSessionSurface::AiAgent,
    );
    let now_unix_ms = u64::try_from(jiff::Timestamp::now().as_millisecond()).unwrap();
    let mut session = base.claim_turn(claim("screen-turn-1")).await.unwrap();
    let mut legacy = context_attachment(
        "legacy-current-screen",
        "legacy-screen-request",
        "worker-1",
        now_unix_ms,
    );
    legacy.kind = ContextAttachmentKind::CurrentScreen;
    legacy.object_ref.source_provider_id = "screen.capture".into();
    legacy.object_ref.source_capability_id = "screen.capture.current".into();
    legacy.envelope.sensitivity = Sensitivity::Sensitive;
    session.context_attachments.push(legacy);
    session.finish_turn(
        TurnState::Idle,
        desk_utils::datetime::rfc3339(jiff::Timestamp::now()),
    );
    base.save(&mut session).await.unwrap();

    let reconciled = base
        .clone()
        .with_context_selection(context_selection(
            false,
            "unused",
            "worker-1",
            now_unix_ms + 1,
        ))
        .claim_turn(claim("screen-turn-2"))
        .await
        .unwrap();

    assert!(
        reconciled
            .context_attachments
            .iter()
            .all(|attachment| attachment.kind != ContextAttachmentKind::CurrentScreen)
    );
}

pub(super) fn context_selection(
    selected: bool,
    candidate_id: &str,
    incarnation: &str,
    now_unix_ms: u64,
) -> ContextSelectionClaim {
    ContextSelectionClaim {
        selected_capability_ids: if selected {
            vec!["desktop.inspect.ui".into()]
        } else {
            Vec::new()
        },
        runtime_bindings: vec![AttachmentRuntimeBinding {
            source_provider_id: "desktop.ui".into(),
            source_capability_id: "desktop.inspect.ui".into(),
            object_incarnation: incarnation.into(),
        }],
        candidates: if selected {
            vec![context_attachment(
                candidate_id,
                &format!("request-{candidate_id}"),
                incarnation,
                now_unix_ms,
            )]
        } else {
            Vec::new()
        },
        now_unix_ms,
    }
}

async fn create_file_store(path: &std::path::Path) -> SignalAgentSessionStore {
    let db = crate::config::test_support::Database::connect(format!(
        "sqlite://{}?mode=rwc",
        path.display()
    ))
    .await
    .unwrap();
    let schema = Schema::new(db.get_database_backend());
    db.execute(&schema.entity_table(agent_session::Entity))
        .await
        .unwrap();
    db.execute(&schema.entity_table(crate::entity::agent_session_history_chunk::Entity))
        .await
        .unwrap();
    db.execute(&schema.entity_table(agent_exec_task::Entity))
        .await
        .unwrap();
    crate::db::ensure_lifecycle_tables(&db).await;
    crate::agent_data_store::tests::ensure_tables(&db).await;
    SignalAgentSessionStore::new(db)
}

#[tokio::test]
async fn agent_policy_upgrade_requires_user_input_and_preserves_original_history() {
    let store = store().await.with_client_metadata(
        Some("client-conversation-1".into()),
        AgentSessionSurface::AiAgent,
    );
    let mut original = store.claim_turn(claim("first")).await.unwrap();
    original
        .conversation
        .push(desk_diagnose_core::chat::ChatMessage::text(
            "original",
            desk_diagnose_core::chat::ChatRole::User,
            "original requirement",
        ));
    original.finish_turn(
        TurnState::Idle,
        desk_utils::datetime::rfc3339(jiff::Timestamp::now()),
    );
    store.save(&mut original).await.unwrap();
    original.policy_revision = 0;
    agent_session::Entity::update_many()
        .col_expr(
            agent_session::Column::StateJson,
            Expr::value(original.encode_json_for_storage().unwrap()),
        )
        .exec(&store.db)
        .await
        .unwrap();
    let before = find(&store.db, "conversation-1").await.unwrap().unwrap();
    for trigger in [
        TriggerOrigin::PermissionDecision,
        TriggerOrigin::ExecCompletion,
    ] {
        let mut automatic = claim("automatic");
        automatic.trigger_origin = trigger;
        assert!(store.claim_turn(automatic).await.is_err());
        assert_eq!(
            find(&store.db, "conversation-1").await.unwrap().unwrap(),
            before
        );
    }
    let mut invalid = claim("invalid");
    invalid.policy_revision = 0;
    assert!(store.claim_turn(invalid).await.is_err());
    assert_eq!(
        find(&store.db, "conversation-1").await.unwrap().unwrap(),
        before
    );
    let upgraded = store.claim_turn(claim("explicit-followup")).await.unwrap();
    assert_eq!(
        upgraded.policy_revision,
        desk_diagnose_core::agent_policy::PERSONAL_AGENT_POLICY_REVISION
    );
    assert_eq!(upgraded.conversation, original.conversation);

    let ordinary = store
        .clone()
        .with_client_metadata(None, AgentSessionSurface::Unknown);
    let mut legacy = claim("ordinary");
    legacy.conversation_id = "ordinary-conversation".into();
    legacy.policy_revision = 0;
    assert_eq!(
        ordinary.claim_turn(legacy).await.unwrap().policy_revision,
        0
    );
}

#[tokio::test]
async fn settled_session_persists_and_continues_on_a_follow_up() {
    let store = store().await;
    let mut first = store.claim_turn(claim("turn-1")).await.unwrap();
    assert_eq!(first.turn_state, TurnState::Running);
    first.finish_turn(
        TurnState::Idle,
        desk_utils::datetime::rfc3339(jiff::Timestamp::now()),
    );
    store.save(&mut first).await.unwrap();

    let second = store.claim_turn(claim("turn-2")).await.unwrap();
    assert_eq!(second.turn_state, TurnState::Running);
    assert_eq!(second.conversation_id, first.conversation_id);
    assert!(second.version > first.version);
}

#[tokio::test]
async fn snapshots_hide_runtime_bridges_but_keep_user_chosen_prefixes_and_durable_history() {
    use desk_agent_protocol::data_lineage::DestinationIdentity;
    use desk_diagnose_core::{
        chat::{ChatMessage, ChatRole},
        permission_resume::model_bound_permission_resume_message,
    };

    for scheduled in [false, true] {
        let base = store().await;
        let db = base.db.clone();
        let device_id = "device-1".to_string();
        let store = SignalAgentSessionStore::new(db.clone())
            .with_client_metadata(Some("client-bridge".into()), AgentSessionSurface::AiAgent);
        let mut claim = claim("bridge-turn");
        claim.actor_id = "1".into();
        claim.device_id = device_id.clone();
        let mut session = store.claim_turn(claim).await.unwrap();
        let input_revision = session.input_revision;
        let bridge = model_bound_permission_resume_message(
            "control-bridge".into(),
            DestinationIdentity::Model {
                connection_id: "gateway".into(),
                connection_revision: 1,
                model_id: "model".into(),
                profile_revision: 1,
            },
            "original requirement",
        )
        .unwrap();
        let bridge = if scheduled {
            let destination =
                bridge.data_envelope.as_ref().unwrap().allowed_destinations[0].clone();
            let original = desk_diagnose_core::model_message_labels::model_bound_user_message(
                "original".into(),
                "original requirement".into(),
                destination.clone(),
            )
            .unwrap();
            let policy = desk_diagnose_core::model_egress::ModelEgressPolicy {
                destination,
                selected_source_tools: Default::default(),
                export_authorization_id: "test-export".into(),
                now_unix_ms: 1_000,
                byte_cap: desk_diagnose_core::sink_authorizer::MAX_SINK_BYTES,
                permission_resume: true,
            };
            desk_diagnose_core::permission_resume::authorized_scheduled_resume_message(
                "scheduled-bridge".into(),
                &policy,
                &original,
            )
            .unwrap()
        } else {
            bridge
        };
        let user = ChatMessage::text(
            if scheduled {
                "scheduled-resume-user-id"
            } else {
                "permission-resume-user-id"
            },
            ChatRole::User,
            "actual user question",
        );
        // A trimmed history can begin with a runtime bridge. It is not a title.
        session.conversation = vec![bridge.clone(), user.clone()];
        session.finish_turn(TurnState::Idle, "2026-06-20T00:00:01Z");
        store.save(&mut session).await.unwrap();
        let snapshot = store
            .read_snapshot("conversation-1")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(snapshot.messages, vec![user.clone()]);
        assert_eq!(snapshot.input_revision, input_revision);
        let row = find(&db, "conversation-1").await.unwrap().unwrap();
        assert_eq!(
            snapshot_from_row(row.clone()).unwrap().messages,
            vec![user.clone()]
        );
        let persisted = PersistedAgentSession::decode_json(&row.state_json).unwrap();
        assert_eq!(persisted.conversation, vec![bridge, user]);
        assert_eq!(persisted.input_revision, input_revision);
        let history = store
            .list_ai_agent_sessions("1", &device_id, 30)
            .await
            .unwrap();
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].title.as_deref(), Some("actual user question"));
        assert_eq!(history[0].message_count, 1);
    }
}

#[tokio::test]
async fn snapshot_reports_active_then_settled_and_advances() {
    use desk_diagnose_core::chat::{ChatMessage, ChatRole};

    let store = store().await;
    assert!(store.read_snapshot("missing").await.unwrap().is_none());

    let mut session = store.claim_turn(claim("turn-1")).await.unwrap();
    session.conversation.push(
        ChatMessage::text("u1", ChatRole::User, "question")
            .with_image("data:image/jpeg;base64,AQID"),
    );
    session.execution_state = ExecutionState::Executing {
        action: ActionIdentity::agent_exec(7, "task-bg-1", "generation-bg-1"),
        run_mode: desk_agent_protocol::exec::ExecRunMode::Foreground,
    };
    store.save(&mut session).await.unwrap();
    let active = store
        .read_snapshot("conversation-1")
        .await
        .unwrap()
        .unwrap();
    assert!(active.active);
    assert_eq!(active.request_id.as_deref(), Some("request-turn-1"));
    assert_eq!(
        active.active_execution_generation.as_deref(),
        Some("generation-bg-1")
    );
    assert_eq!(active.messages.len(), 1);
    assert!(!active.messages[0].has_images());
    assert!(session.conversation[0].has_images());

    session.finish_turn(
        TurnState::Idle,
        desk_utils::datetime::rfc3339(jiff::Timestamp::now()),
    );
    store.save(&mut session).await.unwrap();
    assert!(session.conversation[0].has_images());
    let settled = store
        .read_snapshot("conversation-1")
        .await
        .unwrap()
        .unwrap();
    assert!(!settled.active);
    assert_eq!(
        settled.request_id.as_deref(),
        Some("request-turn-1"),
        "the settled snapshot keeps the request binding used for UI recovery"
    );
    assert_eq!(
        settled.active_execution_generation.as_deref(),
        Some("generation-bg-1"),
        "a settled model turn still exposes its running background command"
    );
    assert!(settled.seq > active.seq);
}

#[tokio::test]
async fn standalone_context_update_creates_session_is_idempotent_and_detaches() {
    let base = store().await;
    let now_unix_ms = u64::try_from(jiff::Timestamp::now().as_millisecond()).unwrap();
    let now = desk_utils::datetime::rfc3339(jiff::Timestamp::now());
    let selected = base
        .clone()
        .with_client_metadata(Some("agent-context".into()), AgentSessionSurface::AiAgent)
        .with_context_selection(context_selection(
            true,
            "standalone-1",
            "worker-1",
            now_unix_ms,
        ));

    assert!(
        selected
            .update_context_selection(
                "context-conversation",
                "1",
                "device-1",
                "select-first",
                &now,
            )
            .await
            .unwrap()
    );
    assert!(
        selected
            .update_context_selection(
                "context-conversation",
                "1",
                "device-1",
                "select-first",
                &now,
            )
            .await
            .unwrap()
    );
    let attached = base
        .read_snapshot("context-conversation")
        .await
        .unwrap()
        .unwrap();
    assert!(!attached.active);
    assert_eq!(attached.context_attachments.len(), 1);
    assert!(matches!(
        attached.context_attachments[0].state,
        AttachmentState::Active
    ));

    let deselected = base
        .clone()
        .with_client_metadata(Some("agent-context".into()), AgentSessionSurface::AiAgent)
        .with_context_selection(context_selection(
            false,
            "unused",
            "worker-1",
            now_unix_ms + 1,
        ));
    assert!(
        deselected
            .update_context_selection(
                "context-conversation",
                "1",
                "device-1",
                "deselect",
                &desk_utils::datetime::rfc3339(jiff::Timestamp::now()),
            )
            .await
            .unwrap()
    );
    let detached = base
        .read_snapshot("context-conversation")
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(
        detached.context_attachments[0].state,
        AttachmentState::Stale {
            reason: AttachmentStaleReason::Detached
        }
    ));
}

#[tokio::test]
async fn context_selection_survives_sqlite_reopen_and_worker_respawn_is_one_way() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("agent-context.db");
    let now_unix_ms = u64::try_from(jiff::Timestamp::now().as_millisecond()).unwrap();
    let first = create_file_store(&path)
        .await
        .with_client_metadata(Some("client-1".into()), AgentSessionSurface::AiAgent)
        .with_context_selection(context_selection(
            true,
            "attachment-1",
            "worker-1",
            now_unix_ms,
        ));
    let mut session = first.claim_turn(claim("turn-1")).await.unwrap();
    assert_eq!(session.active_context(now_unix_ms).len(), 1);
    session.finish_turn(
        TurnState::Idle,
        desk_utils::datetime::rfc3339(jiff::Timestamp::now()),
    );
    first.save(&mut session).await.unwrap();
    let db = first.db.clone();
    drop(first);
    db.close().await.unwrap();

    let reopened_db = crate::config::test_support::Database::connect(format!(
        "sqlite://{}?mode=rw",
        path.display()
    ))
    .await
    .unwrap();
    let reopened = SignalAgentSessionStore::new(reopened_db)
        .with_client_metadata(Some("client-1".into()), AgentSessionSurface::AiAgent)
        .with_context_selection(context_selection(
            true,
            "attachment-2",
            "worker-2",
            now_unix_ms + 1,
        ));
    let mut after_respawn = reopened.claim_turn(claim("turn-2")).await.unwrap();
    assert_eq!(after_respawn.context_attachments.len(), 2);
    assert!(matches!(
        after_respawn.context_attachments[0].state,
        AttachmentState::Stale {
            reason: AttachmentStaleReason::WorkerRespawned
        }
    ));
    assert_eq!(after_respawn.active_context(now_unix_ms + 1).len(), 1);
    assert_eq!(
        after_respawn.active_context(now_unix_ms + 1)[0].attachment_id,
        "attachment-2"
    );
    after_respawn.finish_turn(
        TurnState::Idle,
        desk_utils::datetime::rfc3339(jiff::Timestamp::now()),
    );
    reopened.save(&mut after_respawn).await.unwrap();

    let deselected = SignalAgentSessionStore::new(reopened.db.clone())
        .with_client_metadata(Some("client-1".into()), AgentSessionSurface::AiAgent)
        .with_context_selection(context_selection(
            false,
            "unused",
            "worker-2",
            now_unix_ms + 2,
        ));
    let after_deselect = deselected.claim_turn(claim("turn-3")).await.unwrap();
    assert!(after_deselect.active_context(now_unix_ms + 2).is_empty());
    assert!(matches!(
        after_deselect.context_attachments[1].state,
        AttachmentState::Stale {
            reason: AttachmentStaleReason::Detached
        }
    ));
}

#[tokio::test]
async fn stage5_committed_artifact_identity_and_lineage_survive_sqlite_wal_reopen() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("stage5-artifact-reopen.db");
    let first = create_file_store(&path).await;
    let mut session = first.claim_turn(claim("artifact-turn")).await.unwrap();
    let artifact = DataEnvelope {
        schema_version: DATA_ENVELOPE_SCHEMA_VERSION,
        envelope_id: "docx-envelope-1".into(),
        content: ContentRef::Artifact {
            artifact_id: "docx-artifact-1".into(),
            sha256: "a".repeat(64),
            size_bytes: 7,
            media_type: "application/vnd.openxmlformats-officedocument.wordprocessingml.document"
                .into(),
        },
        provenance: DataProvenance {
            source_provider_id: "file.workspace".into(),
            source_tool_name: "document_create_report".into(),
            source_object_id: Some("device-1:docx-call-1".into()),
            source_envelope_ids: vec!["merge-preview-envelope-1".into()],
        },
        sensitivity: Sensitivity::Sensitive,
        allowed_destinations: Vec::new(),
        retention: RetentionBoundary {
            expires_at_unix_ms: None,
            delete_with_run: false,
        },
    };
    artifact.validate().unwrap();
    let mut result = desk_diagnose_core::chat::ChatMessage::tool_result(
        "docx-result-1",
        "docx-call-1",
        "typed artifact created",
    );
    result.data_envelope = Some(artifact.clone());
    session.conversation.push(result);
    session.finish_turn(
        TurnState::Idle,
        desk_utils::datetime::rfc3339(jiff::Timestamp::now()),
    );
    first.save(&mut session).await.unwrap();
    let db = first.db.clone();
    drop(first);
    db.close().await.unwrap();

    let reopened_db = crate::config::test_support::Database::connect(format!(
        "sqlite://{}?mode=rw",
        path.display()
    ))
    .await
    .unwrap();
    let reopened = SignalAgentSessionStore::new(reopened_db);
    let resumed = reopened
        .claim_turn(claim("communication-turn"))
        .await
        .unwrap();
    let restored = resumed
        .conversation
        .iter()
        .filter_map(|message| message.data_envelope.as_ref())
        .find(|envelope| envelope.envelope_id == "docx-envelope-1")
        .unwrap();
    assert_eq!(restored, &artifact);
    assert!(matches!(
        restored.content,
        ContentRef::Artifact {
            ref artifact_id,
            ..
        } if artifact_id == "docx-artifact-1"
    ));
    assert_eq!(
        restored.provenance.source_envelope_ids,
        vec!["merge-preview-envelope-1"]
    );
    reopened.db.close().await.unwrap();
}

#[tokio::test]
async fn history_is_subject_scoped_and_excludes_other_surfaces() {
    use desk_diagnose_core::chat::{ChatMessage, ChatRole};

    let base = store().await;
    let db = base.db.clone();
    let diagnose = SignalAgentSessionStore::new(db.clone())
        .with_client_metadata(Some("client-conv-1".into()), AgentSessionSurface::AiAgent);
    let mut session = diagnose.claim_turn(claim("turn-1")).await.unwrap();
    session
        .conversation
        .push(ChatMessage::text("u1", ChatRole::User, "why slow?"));
    session.finish_turn(
        TurnState::Idle,
        desk_utils::datetime::rfc3339(jiff::Timestamp::now()),
    );
    diagnose.save(&mut session).await.unwrap();

    let unassigned = SignalAgentSessionStore::new(db).with_client_metadata(
        Some("unassigned-conv-1".into()),
        AgentSessionSurface::Unknown,
    );
    let mut unassigned_claim = claim("unassigned-turn");
    unassigned_claim.conversation_id = "unassigned-session".into();
    let mut unassigned_session = unassigned.claim_turn(unassigned_claim).await.unwrap();
    unassigned_session.finish_turn(
        TurnState::Idle,
        desk_utils::datetime::rfc3339(jiff::Timestamp::now()),
    );
    unassigned.save(&mut unassigned_session).await.unwrap();

    let initial = diagnose
        .list_ai_agent_sessions("1", "device-1", 30)
        .await
        .unwrap();
    assert_eq!(initial.len(), 1);

    agent_session::Entity::update_many()
        .col_expr(
            agent_session::Column::StateJson,
            Expr::value("{not valid json"),
        )
        .filter(agent_session::Column::ConversationId.eq("unassigned-session"))
        .exec(&diagnose.db)
        .await
        .unwrap();
    let summaries = diagnose
        .list_ai_agent_sessions("1", "device-1", 30)
        .await
        .unwrap();
    assert_eq!(summaries.len(), 1);
    assert_eq!(
        summaries[0].client_conversation_id.as_deref(),
        Some("client-conv-1")
    );
    assert_eq!(summaries[0].title.as_deref(), Some("why slow?"));
    assert!(
        diagnose
            .read_snapshot_for_subject("conversation-1", "2", "device-1")
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn a_live_turn_is_busy() {
    let store = store().await;
    let _first = store.claim_turn(claim("turn-1")).await.unwrap();
    assert!(matches!(
        store.claim_turn(claim("turn-2")).await,
        Err(ClaimError::Busy)
    ));
}

include!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../signal-facade/tests/fixtures/cache_recovery.rs"
));

#[tokio::test]
async fn search_takeover_preserves_only_committed_loads() {
    for committed in [false, true] {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("takeover.db");
        let url = format!("sqlite://{}?mode=rwc", path.display());
        let owner = store_at(&url).await.with_client_metadata(
            Some("client-conversation-1".into()),
            AgentSessionSurface::AiAgent,
        );
        let mut first = owner.claim_turn(claim("search-owner")).await.unwrap();
        save_search(&owner, &mut first, committed).await;
        expire_first_lease(&owner).await;
        let successor = SignalAgentSessionStore::new(
            crate::config::test_support::Database::connect(&url)
                .await
                .unwrap(),
        )
        .with_client_metadata(
            Some("client-conversation-1".into()),
            AgentSessionSurface::AiAgent,
        );
        let recovered = successor
            .claim_turn(claim("search-successor"))
            .await
            .unwrap();
        assert!(recovered.lease_token > first.lease_token);
        assert!(owner.save(&mut first).await.is_err());
        let result = recovered_search(&first, &recovered, committed);
        if !committed {
            assert_eq!(
                result.tool_status,
                Some(desk_agent_protocol::agent_event::ToolStatus::NotExecuted)
            );
        }
    }
}

async fn expire_first_lease(store: &SignalAgentSessionStore) {
    agent_session::Entity::update_many()
        .col_expr(
            agent_session::Column::LeaseDeadline,
            Expr::value(Some(
                desk_agent_data_store::datetime::utc_now()
                    - desk_agent_data_store::datetime::database_interval(
                        jiff::SignedDuration::from_secs(1),
                    ),
            )),
        )
        .filter(agent_session::Column::ConversationId.eq("conversation-1"))
        .exec(&store.db)
        .await
        .unwrap();
}

#[tokio::test]
async fn expired_read_only_call_recovers_as_not_executed() {
    use desk_diagnose_core::chat::{ChatMessage, ToolCallRef};

    let store = store().await;
    let mut first = store.claim_turn(claim("turn-1")).await.unwrap();
    first.conversation.push(ChatMessage::agent_tool_calls(
        "agent-tools",
        String::new(),
        vec![ToolCallRef {
            id: "read-call-1".into(),
            name: "system_info".into(),
            arguments_json: "{}".into(),
        }],
    ));
    store.save(&mut first).await.unwrap();
    expire_first_lease(&store).await;

    let recovered = store.claim_turn(claim("turn-2")).await.unwrap();
    assert_eq!(recovered.execution_state, ExecutionState::None);
    let result = recovered
        .conversation
        .iter()
        .find(|message| message.tool_call_id.as_deref() == Some("read-call-1"))
        .expect("recovery closes the dangling read call");
    assert!(result.text.contains("not executed"));
    assert!(
        !matches!(
            recovered.execution_state,
            ExecutionState::Interrupted { .. }
        ),
        "a read-only crash must not permanently disable future mutation"
    );
}

/// A failed turn whose background command is still in flight keeps its
/// task id as a running service that does not hold up goal completion; a
/// foreground command in the same state is recovered as unknown.
#[tokio::test]
async fn a_failed_turn_keeps_an_in_flight_background_command_running() {
    use desk_diagnose_core::chat::{ChatMessage, ToolCallRef};
    use sea_orm::{ActiveModelTrait, Set};

    for background in [true, false] {
        let store = store().await;
        let mut session = store.claim_turn(claim("turn-1")).await.unwrap();
        session.conversation.push(ChatMessage::agent_tool_calls(
            "agent-tools",
            String::new(),
            vec![ToolCallRef {
                id: "service".into(),
                name: "command_run".into(),
                arguments_json: "{}".into(),
            }],
        ));
        let now = desk_agent_data_store::datetime::utc_now();
        crate::entity::agent_exec_task::ActiveModel {
            exec_request_id: Set("exec-1".into()),
            execution_generation: Set("generation-1".into()),
            conversation_id: Set("conversation-1".into()),
            tool_call_id: Set("service".into()),
            target_connection_id: Set("host".into()),
            target_device_id: Set("device-1".into()),
            status: Set(crate::agent_exec_store::STATUS_RUNNING.into()),
            event_id: Set("event-1".into()),
            delivery_state: Set("pending".into()),
            run_mode: Set(if background {
                crate::agent_exec_store::RUN_MODE_BACKGROUND
            } else {
                crate::agent_exec_store::RUN_MODE_FOREGROUND
            }
            .into()),
            deadline: Set(Some(now)),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(&store.db)
        .await
        .unwrap();

        store
            .recover_failed_turn(&mut session, &now.to_rfc3339())
            .await
            .unwrap();

        assert!(session.unclosed_tool_call_ids().is_empty());
        assert_eq!(session.execution_state.tasks().len(), 1);
        assert_eq!(
            session.execution_state.is_background_task("exec-1"),
            background
        );
        assert_eq!(
            session.execution_state.awaited_tasks().is_empty(),
            background
        );
        assert_eq!(
            session.execution_state.has_unresolved_outcome(),
            !background
        );
    }
}

/// An earlier turn's command `c1` was refused and answered with a plain
/// error; this turn's model named its command `c1` again and the turn
/// failed before any task existed. The host gave the later call its own
/// id, so recovery closes it as not executed and never binds the earlier
/// task to it.
#[tokio::test]
async fn a_failed_turn_reusing_a_call_id_is_not_answered_by_an_earlier_task() {
    use desk_diagnose_core::chat::{ChatMessage, ModelTurn, ToolCall};
    use sea_orm::{ActiveModelTrait, Set};

    let store = store().await;
    let mut session = store.claim_turn(claim("turn-1")).await.unwrap();
    let proposal = |session: &PersistedAgentSession, message_id: &str| {
        let mut turn = ModelTurn {
            tool_calls: vec![ToolCall {
                id: "c1".into(),
                name: "command_run".into(),
                arguments_json: "{}".into(),
            }],
            ..Default::default()
        };
        desk_diagnose_core::tool_call_ids::make_unique(&mut turn, &session.issued_call_ids());
        ChatMessage::agent_tool_calls(
            message_id,
            String::new(),
            turn.tool_calls.iter().map(ToolCall::to_ref).collect(),
        )
    };
    let earlier = proposal(&session, "earlier-call");
    session.conversation.push(earlier);
    session.conversation.push(ChatMessage::tool_result(
        "earlier-error",
        "c1",
        "the device is running too many commands",
    ));
    let this_call = proposal(&session, "this-call");
    let call_id = this_call.tool_calls[0].id.clone();
    assert_eq!(call_id, "c1-r1");
    session.conversation.push(this_call);
    let now = desk_agent_data_store::datetime::utc_now();
    crate::entity::agent_exec_task::ActiveModel {
        exec_request_id: Set("exec-1".into()),
        execution_generation: Set("generation-1".into()),
        conversation_id: Set("conversation-1".into()),
        tool_call_id: Set("c1".into()),
        target_connection_id: Set("host".into()),
        target_device_id: Set("device-1".into()),
        status: Set(crate::agent_exec_store::STATUS_DONE.into()),
        event_id: Set("event-1".into()),
        delivery_state: Set(crate::agent_exec_store::DELIVERY_CONSUMED.into()),
        run_mode: Set(crate::agent_exec_store::RUN_MODE_FOREGROUND.into()),
        deadline: Set(Some(now)),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(&store.db)
    .await
    .unwrap();

    store
        .recover_failed_turn(&mut session, &now.to_rfc3339())
        .await
        .unwrap();

    assert!(session.unclosed_tool_call_ids().is_empty());
    assert_eq!(session.execution_state, ExecutionState::None);
    let results = |call: &str| {
        session
            .conversation
            .iter()
            .filter(|message| message.tool_call_id.as_deref() == Some(call))
            .map(|message| message.text.clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(results("c1"), ["the device is running too many commands"]);
    let [result] = results(&call_id).try_into().unwrap();
    assert!(result.contains("not executed"), "{result}");
}

#[tokio::test]
async fn completion_delivery_is_deferred_while_turn_is_live() {
    let store = store().await;
    let _session = store.claim_turn(claim("turn-1")).await.unwrap();
    assert_eq!(
        store
            .deliver_completion(
                "conversation-1",
                7,
                "event-1",
                "generation-1",
                "call-1",
                "task-1",
                "done",
                &desk_utils::datetime::rfc3339(jiff::Timestamp::now()),
            )
            .await
            .unwrap(),
        EventAppend::Busy
    );
}

/// The owner may talk while a command runs: the next turn starts with the
/// command still running, its result waits until that turn ends and then
/// joins the conversation. Only the original request's own follow-up is
/// retired by the newer input. A stop archives the result instead.
#[tokio::test]
async fn a_command_result_waits_for_a_newer_turn_and_then_joins_the_conversation() {
    for stopped in [false, true] {
        let store = store().await;
        let mut session = store.claim_turn(claim("turn-1")).await.unwrap();
        let original = (session.input_revision, session.control_revision);
        session.execution_state = ExecutionState::Executing {
            action: ActionIdentity::agent_exec(7, "task-1", "generation-1"),
            run_mode: desk_agent_protocol::exec::ExecRunMode::Foreground,
        };
        session.finish_turn(
            TurnState::Idle,
            desk_utils::datetime::rfc3339(jiff::Timestamp::now()),
        );
        session.input_revision += 1;
        if stopped {
            session.control_revision += 1;
        }
        store.save(&mut session).await.unwrap();
        let _newer = store.claim_turn(claim("turn-2")).await.unwrap();
        let deliver = || {
            store.deliver_work_completion_with_envelope(
                "conversation-1",
                7,
                WorkKind::AgentExec,
                "event-1",
                "generation-1",
                "call-1",
                "task-1",
                "done",
                None,
                desk_diagnose_core::seam::ToolOutputFormat::Text,
                Default::default(),
                Some(CompletionInput::Command {
                    input_revision: original.0,
                    control_revision: original.1,
                    service: false,
                    device_id: "device-1".into(),
                    turn_id: "turn-1".into(),
                }),
                "2026-01-01T00:00:00Z",
            )
        };
        assert_eq!(deliver().await.unwrap(), EventAppend::Busy);
        let row = find(&store.db, "conversation-1").await.unwrap().unwrap();
        let mut current: PersistedAgentSession = serde_json::from_str(&row.state_json).unwrap();
        current.version = row.version;
        assert!(current.turn_state.is_active());
        assert!(
            !current
                .conversation
                .iter()
                .any(|m| m.message_id == "event-1")
        );
        current.finish_turn(
            TurnState::Idle,
            desk_utils::datetime::rfc3339(jiff::Timestamp::now()),
        );
        store.save(&mut current).await.unwrap();

        deliver().await.unwrap();
        let row = find(&store.db, "conversation-1").await.unwrap().unwrap();
        let saved: PersistedAgentSession = serde_json::from_str(&row.state_json).unwrap();
        assert!(matches!(saved.execution_state, ExecutionState::None));
        assert!(saved.pending_auto_triggers.is_empty());
        assert_eq!(
            saved
                .conversation
                .iter()
                .any(|message| message.message_id == "event-1" && message.text == "done"),
            !stopped,
            "stopped={stopped}"
        );
    }
}

#[tokio::test]
async fn settled_completion_is_applied_once_and_clears_execution() {
    let store = store().await;
    let mut session = store.claim_turn(claim("turn-1")).await.unwrap();
    session.execution_state = ExecutionState::Executing {
        action: ActionIdentity::agent_exec(7, "task-1", "generation-1"),
        run_mode: desk_agent_protocol::exec::ExecRunMode::Foreground,
    };
    session.finish_turn(
        TurnState::Idle,
        desk_utils::datetime::rfc3339(jiff::Timestamp::now()),
    );
    store.save(&mut session).await.unwrap();

    let now = desk_utils::datetime::rfc3339(jiff::Timestamp::now());
    assert_eq!(
        store
            .deliver_completion(
                "conversation-1",
                7,
                "event-1",
                "generation-1",
                "call-1",
                "task-1",
                "done",
                &now,
            )
            .await
            .unwrap(),
        EventAppend::Appended
    );
    assert_eq!(
        store
            .deliver_completion(
                "conversation-1",
                7,
                "event-1",
                "generation-1",
                "call-1",
                "task-1",
                "done",
                &now,
            )
            .await
            .unwrap(),
        EventAppend::AlreadyPresent
    );
    let row = find(&store.db, "conversation-1").await.unwrap().unwrap();
    let saved: PersistedAgentSession = serde_json::from_str(&row.state_json).unwrap();
    assert!(matches!(saved.execution_state, ExecutionState::None));
    assert_eq!(saved.pending_auto_triggers.len(), 1);
    assert_eq!(saved.pending_auto_triggers[0].event_id, "event-1");
    assert!(
        saved
            .conversation
            .iter()
            .any(|message| message.message_id == "event-1"
                && message.background_task_id.as_deref() == Some("task-1")
                && message.text == "done")
    );

    assert_eq!(
        store
            .prune_auto_trigger("conversation-1", "event-1", &now, None)
            .await
            .unwrap(),
        EventAppend::Appended
    );
    assert!(
        store
            .pending_auto_trigger("conversation-1", "event-1")
            .await
            .unwrap()
            .is_none()
    );
}
#[tokio::test]
async fn chain_limit_prune_tells_the_owner_once_unless_a_goal_drives_the_work() {
    let store = store().await;
    let mut session = store.claim_turn(claim("turn-1")).await.unwrap();
    let chain = session.chain_id.clone();
    let pending = |event: &str, chain: &str| PendingAutoTrigger {
        work_id: 7,
        kind: WorkKind::AgentExec,
        execution_id: format!("execution-{event}"),
        tool_call_id: format!("call-{event}"),
        event_id: event.into(),
        chain_id: chain.into(),
        since: "2026-09-03T00:00:01Z".into(),
        binding: None,
    };
    session.pending_auto_triggers = vec![
        pending("event-1", &chain),
        pending("event-2", &chain),
        pending("event-old", "old-chain"),
        pending("event-3", &chain),
    ];
    session.automation_turns_used = 3;
    session.finish_turn(
        TurnState::Idle,
        desk_utils::datetime::rfc3339(jiff::Timestamp::now()),
    );
    store.save(&mut session).await.unwrap();
    let now = desk_utils::datetime::rfc3339(jiff::Timestamp::now());
    let notices = |store: &SignalAgentSessionStore| {
        let db = store.db.clone();
        async move {
            let row = find(&db, "conversation-1").await.unwrap().unwrap();
            PersistedAgentSession::decode_json(&row.state_json)
                .unwrap()
                .context_notices
        }
    };
    // Other prune reasons and a superseded chain do not tell the owner.
    for (event, limit) in [("event-old", Some(3)), ("event-1", None)] {
        store
            .prune_auto_trigger("conversation-1", event, &now, limit)
            .await
            .unwrap();
    }
    assert!(notices(&store).await.is_empty());
    // Below the limit the chain may still continue.
    store
        .prune_auto_trigger("conversation-1", "event-2", &now, Some(4))
        .await
        .unwrap();
    assert!(notices(&store).await.is_empty());
    store
        .prune_auto_trigger("conversation-1", "event-3", &now, Some(3))
        .await
        .unwrap();
    let saved = notices(&store).await;
    assert_eq!(saved.len(), 1);
    assert_eq!(saved[0].id, format!("automation-limit:{chain}"));
    assert_eq!(
        saved[0].kind,
        desk_diagnose_core::model_context::ContextNoticeKind::AutomationLimit
    );
    assert_eq!(saved[0].after_message_id.as_deref(), Some("event-3"));
    assert_eq!(saved[0].created_at.as_deref(), Some(now.as_str()));

    // A running goal keeps driving the work, so the owner is not asked.
    let store = super::tests::store().await;
    let mut session = store.claim_turn(claim("turn-2")).await.unwrap();
    let chain = session.chain_id.clone();
    session.pending_auto_triggers = vec![pending("event-goal", &chain)];
    session.automation_turns_used = 3;
    session.finish_turn(
        TurnState::Idle,
        desk_utils::datetime::rfc3339(jiff::Timestamp::now()),
    );
    store.save(&mut session).await.unwrap();
    let goal = desk_diagnose_core::goal::GoalRun::new(
        "goal".into(),
        session.conversation_id.clone(),
        session.actor_id.clone(),
        desk_diagnose_core::dynamic_run::AgentInputTarget::fixed(session.device_id.clone()),
        session.device_id.clone(),
        "Find the report".into(),
        "owner-message".into(),
        desk_diagnose_core::goal::GoalOpening::OwnerRequest,
        desk_diagnose_core::goal::GoalModelBinding::from_destination(
            &desk_agent_protocol::data_lineage::DestinationIdentity::Model {
                connection_id: "gateway".into(),
                connection_revision: 1,
                model_id: "model".into(),
                profile_revision: 1,
            },
        )
        .unwrap(),
        1,
        jiff::Timestamp::now().as_millisecond() as u64,
        desk_diagnose_core::goal::GoalLimits::default(),
    )
    .unwrap();
    let txn = store.db.begin().await.unwrap();
    crate::agent_goal_store::insert_on(&txn, &goal)
        .await
        .unwrap();
    txn.commit().await.unwrap();
    store
        .prune_auto_trigger("conversation-1", "event-goal", &now, Some(3))
        .await
        .unwrap();
    assert!(notices(&store).await.is_empty());
    assert!(
        store
            .pending_auto_trigger("conversation-1", "event-goal")
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn concurrent_tasks_survive_persistence_and_next_user_turn() {
    let store = store().await;
    let mut session = store.claim_turn(claim("turn-1")).await.unwrap();
    let a = ActionIdentity::agent_exec(101, "task-a", "gen-a");
    let b = ActionIdentity::agent_exec(102, "task-b", "gen-b");
    session.execution_state.insert(ExecutionState::Executing {
        action: a.clone(),
        run_mode: desk_agent_protocol::exec::ExecRunMode::Foreground,
    });
    session.execution_state.insert(ExecutionState::Executing {
        action: b.clone(),
        run_mode: desk_agent_protocol::exec::ExecRunMode::Foreground,
    });
    session.finish_turn(
        TurnState::Idle,
        desk_utils::datetime::rfc3339(jiff::Timestamp::now()),
    );
    store.save(&mut session).await.unwrap();
    let mut restored = store.claim_turn(claim("turn-2")).await.unwrap();
    assert!(restored.execution_state.contains(&a));
    assert!(restored.execution_state.contains(&b));
    assert!(restored.apply_completion("done-b", "gen-b", "call-b", "task-b", "cancelled", "t"));
    store.save(&mut restored).await.unwrap();
    let snapshot = store
        .read_snapshot("conversation-1")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        snapshot.active_execution_generation.as_deref(),
        Some("gen-a")
    );
    assert!(restored.execution_state.contains(&a));
    assert!(!restored.execution_state.contains(&b));
}

#[tokio::test]
async fn list_ai_agent_sessions_refills_corrupted_rows_excludes_workbenches_and_respects_dynamic_title_limit()
 {
    let store = store().await;
    let now = desk_agent_data_store::datetime::utc_now();
    let long_question = "word ".repeat(60);

    for (index, (id, role, question)) in [
        (
            "valid-older",
            desk_diagnose_core::subagent::AgentRole::Main,
            long_question.as_str(),
        ),
        (
            "valid-newer",
            desk_diagnose_core::subagent::AgentRole::Main,
            "Short recent question",
        ),
        (
            "workbench-main",
            desk_diagnose_core::subagent::AgentRole::Coordinator {
                workbench_id: "wb-1".into(),
                request_id: Some("req-1".into()),
                issue_source: None,
            },
            "Workbench coordinator prompt",
        ),
        (
            "corrupted-newest",
            desk_diagnose_core::subagent::AgentRole::Main,
            "Will be corrupted",
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let mut params = claim(&format!("turn-{id}"));
        params.conversation_id = id.into();
        let mut session = store.claim_turn(params).await.unwrap();
        session.surface = AgentSessionSurface::AiAgent;
        session.agent_role = role;
        session
            .conversation
            .push(desk_diagnose_core::chat::ChatMessage::text(
                format!("msg-{id}"),
                desk_diagnose_core::chat::ChatRole::User,
                question,
            ));
        session.finish_turn(
            TurnState::Idle,
            desk_utils::datetime::rfc3339(jiff::Timestamp::now()),
        );
        let txn = store.db.begin().await.unwrap();
        session.version = crate::agent_subagent_store::write_child_session_on(
            &txn,
            &session,
            desk_agent_data_store::datetime::utc_now(),
        )
        .await
        .unwrap();
        txn.commit().await.unwrap();
        let age_secs = (4 - index as i64) * 60;
        let ts = now
            - desk_agent_data_store::datetime::database_interval(jiff::SignedDuration::from_secs(
                age_secs,
            ));
        agent_session::Entity::update_many()
            .col_expr(agent_session::Column::UpdatedAt, Expr::value(ts))
            .filter(agent_session::Column::ConversationId.eq(id))
            .exec(&store.db)
            .await
            .unwrap();
    }

    agent_session::Entity::update_many()
        .col_expr(agent_session::Column::StateJson, Expr::value("{"))
        .filter(agent_session::Column::ConversationId.eq("corrupted-newest"))
        .exec(&store.db)
        .await
        .unwrap();

    let listed = store
        .list_ai_agent_sessions("1", "device-1", 2)
        .await
        .unwrap();
    assert_eq!(
        listed
            .iter()
            .map(|row| row.session_id.as_str())
            .collect::<Vec<_>>(),
        ["valid-newer", "valid-older"]
    );
    let initial_len = listed[1].title.as_deref().unwrap().chars().count();
    assert!(
        initial_len <= 100,
        "unexpected initial limit: {initial_len}"
    );

    let mut policy = crate::agent_data_config::policy(&store.db).await;
    let expected_rev = policy.revision;
    policy.conversation_title_max_chars = 160;
    crate::agent_data_config::update_policy(
        &store.db,
        &desk_agent_protocol::ai_agent::user_instructions::AgentDataPolicyUpdate {
            expected_revision: expected_rev,
            policy,
        },
    )
    .await
    .unwrap();

    let listed_expanded = store
        .list_ai_agent_sessions("1", "device-1", 2)
        .await
        .unwrap();
    let expanded_len = listed_expanded[1].title.as_deref().unwrap().chars().count();
    assert!(expanded_len > initial_len && expanded_len <= 163);
}

#[tokio::test]
async fn retire_unsupported_rejects_renewed_lease_deadline_and_rotated_token() {
    let store = store().await;
    let now = desk_agent_data_store::datetime::utc_now();
    let old_ts = now
        - desk_agent_data_store::datetime::database_interval(jiff::SignedDuration::from_hours(48));
    let expired_ts = now
        - desk_agent_data_store::datetime::database_interval(jiff::SignedDuration::from_mins(5));
    let active_ts = now
        + desk_agent_data_store::datetime::database_interval(jiff::SignedDuration::from_mins(10));
    let cutoff = now
        - desk_agent_data_store::datetime::database_interval(jiff::SignedDuration::from_hours(24));

    let mut legacy = serde_json::to_value(PersistedAgentSession::new(
        "legacy-b08",
        "1",
        "device-1",
        1,
        desk_agent_protocol::AgentScope {
            granted: vec![],
            expires_at: None,
            policy_name: None,
        },
        "2026-01-01T00:00:00Z",
    ))
    .unwrap();
    legacy["surface"] = serde_json::json!("ai_agent");
    legacy["conversation_schema_version"] =
        serde_json::json!(desk_diagnose_core::session::CONVERSATION_SCHEMA_VERSION - 1);
    legacy["agent_data"] = serde_json::json!({"model_history_exclusions": []});
    let raw = legacy.to_string();

    let candidate = agent_session::ActiveModel {
        conversation_id: Set("legacy-b08".into()),
        actor_id: Set("1".into()),
        device_id: Set("device-1".into()),
        turn_state: Set("running".into()),
        conversation_schema_version: Set(Some(
            i32::from(desk_diagnose_core::session::CONVERSATION_SCHEMA_VERSION) - 1,
        )),
        state_json: Set(raw),
        version: Set(3),
        lease_token: Set(9),
        lease_deadline: Set(Some(expired_ts)),
        created_at: Set(old_ts),
        updated_at: Set(old_ts),
        ..Default::default()
    }
    .insert(&store.db)
    .await
    .unwrap();

    agent_session::Entity::update_many()
        .col_expr(
            agent_session::Column::LeaseDeadline,
            Expr::value(Some(active_ts)),
        )
        .filter(agent_session::Column::Id.eq(candidate.id))
        .exec(&store.db)
        .await
        .unwrap();
    let refreshed = agent_session::Entity::find_by_id(candidate.id)
        .one(&store.db)
        .await
        .unwrap()
        .unwrap();
    assert!(
        !super::management::retire_unsupported_for_expiry(&store.db, &refreshed, cutoff)
            .await
            .unwrap()
    );

    agent_session::Entity::update_many()
        .col_expr(
            agent_session::Column::LeaseDeadline,
            Expr::value(Some(expired_ts)),
        )
        .col_expr(agent_session::Column::LeaseToken, Expr::value(10))
        .filter(agent_session::Column::Id.eq(candidate.id))
        .exec(&store.db)
        .await
        .unwrap();
    assert!(
        !super::management::retire_unsupported_for_expiry(&store.db, &candidate, cutoff)
            .await
            .unwrap()
    );
    let still_running = agent_session::Entity::find_by_id(candidate.id)
        .one(&store.db)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(still_running.turn_state, "running");
    assert_eq!(still_running.lease_token, 10);

    assert!(
        super::management::retire_unsupported_for_expiry(&store.db, &still_running, cutoff)
            .await
            .unwrap()
    );
    let retired = agent_session::Entity::find_by_id(candidate.id)
        .one(&store.db)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(retired.turn_state, "cancelled");
    assert_eq!(retired.version, 4);
    assert_eq!(retired.lease_token, 11);
    assert!(retired.lease_deadline.is_none());
}

#[tokio::test]
async fn task_status_event_insert_failure_rolls_back_projection() {
    let store = store().await;
    let mut session = store.claim_turn(claim("status-rollback")).await.unwrap();
    session.input_revision = 1;
    session.latest_input_seq = 1;
    session.last_event_seq = 1;
    session.focus_epoch.input_revision = 1;
    session.capability_disclosure.focus_input_revision = 1;
    let projection = TaskStatusProjection {
        schema_version: TASK_STATUS_PROJECTION_SCHEMA_VERSION,
        revision: 1,
        items: vec![TaskStatusItem {
            item_id: "step-a".into(),
            description: "First step".into(),
            status: TaskStatus::Done,
            note: None,
            last_updated_step_id: "s1".into(),
            item_id_source_message_id: Some("a1".into()),
            description_source_message_id: Some("a1".into()),
            note_source_message_id: None,
        }],
        updated_at: "2026-12-18T00:00:00Z".into(),
    };
    session.task_status_projection = Some(projection.clone());
    session.focus_epoch.task_status_input_revision = Some(session.input_revision);
    let update = TaskStatusUpdatedEvent::from_projection(
        AgentRunEvent {
            schema_version: AGENT_RUN_EVENT_SCHEMA_VERSION,
            event_id: "dup-event-id".into(),
            run_id: session.conversation_id.clone(),
            event_seq: 1,
            input_revision: 1,
            kind: AgentRunEventKind::TaskStatusUpdated,
            correlation_id: Some("call-1".into()),
            source_envelope_ids: Vec::new(),
            result_envelope_ids: Vec::new(),
            created_at: "2026-12-18T00:00:00Z".into(),
        },
        &projection,
        false,
        "a1".into(),
    );
    store
        .save_task_status_update(&mut session, &update)
        .await
        .unwrap();
    let version_after_first = session.version;

    // Duplicate event_id must fail and roll back the updated projection revision.
    let mut next_projection = projection.clone();
    next_projection.revision = 2;
    session.task_status_projection = Some(next_projection.clone());
    session.last_event_seq = 2;
    let dup = TaskStatusUpdatedEvent::from_projection(
        AgentRunEvent {
            event_id: "dup-event-id".into(),
            event_seq: 2,
            ..update.event.clone()
        },
        &next_projection,
        true,
        "a2".into(),
    );
    assert!(
        store
            .save_task_status_update(&mut session, &dup)
            .await
            .is_err()
    );

    let row = agent_session::Entity::find()
        .filter(agent_session::Column::ConversationId.eq("conversation-1"))
        .one(&store.db)
        .await
        .unwrap()
        .unwrap();
    let stored = PersistedAgentSession::decode_json(&row.state_json).unwrap();
    assert_eq!(row.version, version_after_first);
    assert_eq!(stored.task_status_projection.unwrap().revision, 1);
}

#[tokio::test]
async fn expiry_and_claim_recovery_settle_explicit_final_answer_only_and_preserve_followup() {
    use desk_diagnose_core::chat::{ChatMessage, ChatRole, ToolCallRef};

    let store = store()
        .await
        .with_client_metadata(None, AgentSessionSurface::AiAgent);
    let mut session = store.claim_turn(claim("explicit-rec")).await.unwrap();
    session.current_turn_id = Some("turn-exp".into());
    session.input_revision = 2;
    session.latest_input_seq = 2;
    session.handled_input_seq = 1;
    session.focus_epoch.input_revision = 2;
    session.capability_disclosure.focus_input_revision = 2;
    let mut assistant = ChatMessage::agent_tool_calls(
        "a-exp",
        "All done",
        vec![ToolCallRef {
            id: "tc-exp".into(),
            name: "plan_update".into(),
            arguments_json: "{}".into(),
        }],
    );
    assistant.turn_id = Some("turn-exp".into());
    assistant.final_answer = true;
    let mut tool = ChatMessage::tool_result("t-exp", "tc-exp", "{}");
    tool.turn_id = Some("turn-exp".into());
    tool.tool_ok = Some(true);
    tool.tool_status = Some(desk_agent_protocol::agent_event::ToolStatus::Completed);
    session.conversation.push(assistant);
    session.conversation.push(tool);
    store.save_response(&mut session, &[]).await.unwrap();

    // Concurrent N+1: settle_committed_answer keeps handled_input_seq=1 and latest_input_seq=2.
    assert!(
        store
            .settle_committed_answer(&session, "2026-12-18T00:01:00Z")
            .await
            .unwrap()
    );
    let after_settle = agent_session::Entity::find()
        .filter(agent_session::Column::ConversationId.eq("conversation-1"))
        .one(&store.db)
        .await
        .unwrap()
        .unwrap();
    let decoded = PersistedAgentSession::decode_json(&after_settle.state_json).unwrap();
    assert_eq!(decoded.turn_state, TurnState::Idle);
    assert_eq!(decoded.handled_input_seq, 1);
    assert_eq!(decoded.latest_input_seq, 2);
    assert!(decoded.terminal_error.is_none());

    // Now test settle_lapsed_session on explicit final_answer -> Idle.
    let now = desk_agent_data_store::datetime::utc_now();
    let past = now
        - desk_agent_data_store::datetime::database_interval(jiff::SignedDuration::from_mins(5));
    let mut lapsed = decoded.clone();
    lapsed.turn_state = TurnState::Running;
    let encoded_lapsed = lapsed.encode_json_for_storage().unwrap();
    agent_session::Entity::update_many()
        .col_expr(
            agent_session::Column::StateJson,
            Expr::value(encoded_lapsed),
        )
        .col_expr(agent_session::Column::TurnState, Expr::value("running"))
        .col_expr(
            agent_session::Column::LeaseDeadline,
            Expr::value(Some(past)),
        )
        .filter(agent_session::Column::Id.eq(after_settle.id))
        .exec(&store.db)
        .await
        .unwrap();
    let row = agent_session::Entity::find_by_id(after_settle.id)
        .one(&store.db)
        .await
        .unwrap()
        .unwrap();
    assert!(store.settle_lapsed_session(&row, now).await.unwrap());
    let recovered = PersistedAgentSession::decode_json(
        &agent_session::Entity::find_by_id(after_settle.id)
            .one(&store.db)
            .await
            .unwrap()
            .unwrap()
            .state_json,
    )
    .unwrap();
    assert_eq!(recovered.turn_state, TurnState::Idle);
    assert_eq!(recovered.handled_input_seq, 1);
    assert_eq!(recovered.latest_input_seq, 2);
    assert!(recovered.terminal_error.is_none());

    // Counterexample: plain-text answer crash (final_answer == false) must NOT settle to Idle.
    let mut plain = recovered.clone();
    plain.turn_state = TurnState::Running;
    plain.current_turn_id = Some("turn-plain".into());
    plain.handled_input_seq = 1;
    plain.latest_input_seq = 2;
    let mut plain_assistant = ChatMessage::text("a-plain", ChatRole::Assistant, "Halfway text");
    plain_assistant.turn_id = Some("turn-plain".into());
    plain.conversation.push(plain_assistant);
    agent_session::Entity::update_many()
        .col_expr(
            agent_session::Column::StateJson,
            Expr::value(plain.encode_json_for_storage().unwrap()),
        )
        .col_expr(agent_session::Column::TurnState, Expr::value("running"))
        .col_expr(
            agent_session::Column::LeaseDeadline,
            Expr::value(Some(past)),
        )
        .filter(agent_session::Column::Id.eq(after_settle.id))
        .exec(&store.db)
        .await
        .unwrap();
    let plain_row = agent_session::Entity::find_by_id(after_settle.id)
        .one(&store.db)
        .await
        .unwrap()
        .unwrap();
    assert!(store.settle_lapsed_session(&plain_row, now).await.unwrap());
    let plain_recovered = PersistedAgentSession::decode_json(
        &agent_session::Entity::find_by_id(after_settle.id)
            .one(&store.db)
            .await
            .unwrap()
            .unwrap()
            .state_json,
    )
    .unwrap();
    assert_eq!(plain_recovered.turn_state, TurnState::Failed);
}

#[tokio::test]
async fn snapshot_reads_perform_zero_sqlite_writes_even_across_lease_expiry() {
    use sea_orm::ConnectionTrait;
    let directory = tempfile::tempdir().unwrap();
    let url = format!(
        "sqlite://{}?mode=rwc",
        directory.path().join("readonly-snapshot.db").display()
    );
    let db = crate::config::test_support::Database::connect(&url)
        .await
        .unwrap();
    crate::db::initialize_schema(&db).await.unwrap();
    let owner = SignalAgentSessionStore::new(db.clone());
    let mut session = owner.claim_turn(claim("ro-turn")).await.unwrap();
    session.surface = AgentSessionSurface::AiAgent;
    let future = desk_agent_data_store::datetime::utc_now()
        + desk_agent_data_store::datetime::database_interval(jiff::SignedDuration::from_secs(60));
    agent_session::Entity::update_many()
        .col_expr(
            agent_session::Column::StateJson,
            Expr::value(session.encode_json_for_storage().unwrap()),
        )
        .col_expr(agent_session::Column::Surface, Expr::value("ai_agent"))
        .col_expr(
            agent_session::Column::LeaseDeadline,
            Expr::value(Some(future)),
        )
        .filter(agent_session::Column::ConversationId.eq(&session.conversation_id))
        .exec(&db)
        .await
        .unwrap();
    let subject = (
        session.conversation_id.as_str(),
        session.actor_id.as_str(),
        session.device_id.as_str(),
    );
    let read_version = async |conn: &DatabaseConnection| -> i64 {
        conn.query_one_raw(sea_orm::Statement::from_string(
            conn.get_database_backend(),
            "PRAGMA data_version",
        ))
        .await
        .unwrap()
        .unwrap()
        .try_get("", "data_version")
        .unwrap()
    };
    let dv0 = read_version(&db).await;
    let first = owner
        .read_agent_snapshot_for_subject(subject.0, subject.1, subject.2)
        .await
        .unwrap()
        .unwrap();
    assert!(first.session.active);
    assert_eq!(first.session.session_generation, 1);
    assert_eq!(read_version(&db).await, dv0);

    // Move the lease deadline into the past and confirm read-only projection flips active=false
    // without touching agent_session.version or agent_view_clock.
    let past = desk_agent_data_store::datetime::utc_now()
        - desk_agent_data_store::datetime::database_interval(jiff::SignedDuration::from_secs(10));
    agent_session::Entity::update_many()
        .col_expr(
            agent_session::Column::LeaseDeadline,
            Expr::value(Some(past)),
        )
        .filter(agent_session::Column::ConversationId.eq(subject.0))
        .exec(&db)
        .await
        .unwrap();
    let dv1 = read_version(&db).await;
    let expired = owner
        .read_agent_snapshot_for_subject(subject.0, subject.1, subject.2)
        .await
        .unwrap()
        .unwrap();
    assert!(!expired.session.active);
    assert_eq!(expired.session.seq, first.session.seq);
    assert_eq!(read_version(&db).await, dv1);
    assert!(
        desk_agent_data_store::entity::agent_view_clock::Entity::find_by_id(subject.0.to_owned())
            .one(&db)
            .await
            .unwrap()
            .is_none()
    );

    // A leaf clock bump advances seq without modifying agent_session.version.
    desk_agent_data_store::agent_view_clock::bump_on(&db, subject.0)
        .await
        .unwrap();
    let bumped = owner
        .read_agent_snapshot_for_subject(subject.0, subject.1, subject.2)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(bumped.session.seq, first.session.seq + 1);
    assert_eq!(bumped.session.session_generation, 1);
}

#[tokio::test]
async fn desktop_revocation_supersedes_only_its_own_pending_resumes() {
    use crate::entity::agent_permission_resume as resume;
    let owner = store().await;
    let mut session = owner.claim_turn(claim("desktop-control")).await.unwrap();
    let row = agent_session::Entity::find()
        .one(&owner.db)
        .await
        .unwrap()
        .unwrap();
    let txn = crate::db::begin_write(&owner.db, agent_session::Entity)
        .await
        .unwrap();
    let now = desk_agent_data_store::datetime::utc_now();
    for (id, rev) in [
        ("current", session.input_revision as i64),
        ("unrelated", session.input_revision as i64 + 1),
    ] {
        resume::ActiveModel {
            permission_id: Set(id.into()),
            decision_event_id: Set(id.into()),
            run_id: Set(row.conversation_id.clone()),
            request_id: Set(id.into()),
            actor_id: Set(row.actor_id.clone()),
            device_id: Set(row.device_id.clone()),
            input_revision: Set(rev),
            state: Set("pending".into()),
            turn_id: Set(None),
            version: Set(1),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(&txn)
        .await
        .unwrap();
    }
    crate::desktop_assistance::close_desktop_wait(&txn, &row, &mut session)
        .await
        .unwrap();
    txn.commit().await.unwrap();
    let rows = resume::Entity::find()
        .order_by_asc(resume::Column::Id)
        .all(&owner.db)
        .await
        .unwrap();
    assert_eq!(rows[0].state, "superseded");
    assert_eq!(rows[0].version, 2);
    assert_eq!(rows[1].state, "pending");
    let saved = agent_session::Entity::find_by_id(row.id)
        .one(&owner.db)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(saved.version, row.version + 1);
    assert_eq!(
        PersistedAgentSession::decode_boxed_json(&saved.state_json)
            .unwrap()
            .version,
        saved.version
    );
}
