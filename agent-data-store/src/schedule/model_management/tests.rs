use super::*;
use crate::schedule::{
    Settlement, settle_on,
    test_host::{Recorder, continuation_rows, continuation_session},
};
use desk_agent_protocol::schedule::ScheduledRunStatus;
use desk_diagnose_core::{
    ai_agent::scheduled_retrieval::ScheduledRequestBinding,
    chat::{ChatMessage, ToolCall, ToolCallRef},
    dynamic_run::AgentInputTarget,
    session::TurnState,
};
use sea_orm::{ActiveModelTrait, Database, DatabaseConnection, IntoActiveModel};

const OTHER: &str = "sc2";

/// A claimed run `run` of the periodic AI-created timer `task`, and a
/// second AI-created timer of the same conversation.
async fn periodic_run() -> (DatabaseConnection, i64) {
    let db = Database::connect("sqlite::memory:").await.unwrap();
    let far = jiff::Timestamp::now().as_millisecond() + 600_000;
    continuation_rows(&db, "running", Some(far), false, None).await;
    let task = entity::Entity::find().one(&db).await.unwrap().unwrap();
    let mut other = task.clone();
    other.id = 2;
    other.schedule_id = OTHER.into();
    other.creation_identity = "other".into();
    other.active_run_id = None;
    other.spec_json = serde_json::json!({"schema_version":1,
        "rule":{"kind":"once","at":"2099-01-01T00:00:00Z"}})
    .to_string();
    let mut task = task.into_active_model();
    task.creation_source = Set("ai_proposal".into());
    task.status = Set("triggered".into());
    task.next_run_at = Set(Some(far));
    task.spec_json = Set(serde_json::json!({"schema_version":1,
        "rule":{"kind":"interval","every_seconds":600,"anchor_at":"2026-12-01T00:00:00Z"},
        "until":{"max_runs":3,"end_at":"2099-01-01T00:00:00Z"}})
    .to_string());
    task.update(&db).await.unwrap();
    let mut other = other.into_active_model();
    other.creation_source = Set("ai_proposal".into());
    other.reset_all().insert(&db).await.unwrap();
    (db, far)
}

/// The scheduled turn holding `run`, with the model call `call` open.
fn scheduled_turn(call: &ToolCall) -> PersistedAgentSession {
    let mut session = continuation_session();
    session.turn_state = TurnState::Running;
    session.scheduled_request = Some(Box::new(ScheduledRequestBinding {
        schedule_id: "task".into(),
        run_id: "run".into(),
        execution_target: AgentInputTarget::fixed("device".into()),
        original_read_context: None,
        recorded_at_unix_ms: 1,
    }));
    let label = desk_diagnose_core::model_message_labels::model_bound_user_message(
        "assistant".into(),
        "Check the timers".into(),
        DestinationIdentity::Model {
            connection_id: "gateway".into(),
            connection_revision: 1,
            model_id: "model".into(),
            profile_revision: 1,
        },
    )
    .unwrap();
    let mut parent = ChatMessage::agent_tool_calls(
        "assistant",
        "",
        vec![ToolCallRef {
            id: call.id.clone(),
            name: call.name.clone(),
            arguments_json: call.arguments_json.clone(),
        }],
    );
    parent.turn_id = session.current_turn_id.clone();
    parent.data_envelope = label.data_envelope;
    session.conversation.push(parent);
    session
}

fn list_call() -> ToolCall {
    ToolCall {
        id: "list".into(),
        name: desk_diagnose_core::schedule::management_tools::LIST.into(),
        arguments_json: "{}".into(),
    }
}

/// Applies `action` from the scheduled turn's open call `call`; returns
/// its receipt.
async fn manage(
    db: &DatabaseConnection,
    far: i64,
    call: ToolCall,
    action: Action,
) -> Result<serde_json::Value, ScheduleStoreError> {
    let session = scheduled_turn(&call);
    let mut host = Recorder::new(session.clone());
    host.lease_token = 7;
    host.lease_deadline_ms = Some(far);
    let (_, next) = crate::schedule::manage_on(
        &host,
        db,
        1,
        &session,
        &call,
        action,
        &ToolObservation::default(),
    )
    .await?;
    Ok(serde_json::from_str(&next.conversation.last().unwrap().text).unwrap())
}

async fn manage_list(
    db: &DatabaseConnection,
    far: i64,
) -> Result<serde_json::Value, ScheduleStoreError> {
    manage(
        db,
        far,
        list_call(),
        Action::List {
            after: 0,
            limit: 10,
        },
    )
    .await
}

async fn manage_cancel(
    db: &DatabaseConnection,
    far: i64,
) -> Result<serde_json::Value, ScheduleStoreError> {
    manage(
        db,
        far,
        ToolCall {
            id: "cancel".into(),
            name: desk_diagnose_core::schedule::management_tools::CANCEL.into(),
            arguments_json: r#"{"schedule_id":"task"}"#.into(),
        },
        Action::Cancel {
            schedule_id: "task".into(),
            expected_revision: 2,
        },
    )
    .await
}

async fn lock_and_cancel(
    db: &DatabaseConnection,
    session: &PersistedAgentSession,
    schedule_id: &str,
) -> serde_json::Value {
    let action = Action::Cancel {
        schedule_id: schedule_id.into(),
        expected_revision: 2,
    };
    let task = lock_target(db, 1, session, &action).await.unwrap();
    let reply = cancel(
        db,
        task,
        2,
        1,
        Some("run"),
        &ToolObservation::default(),
        &[],
    )
    .await
    .unwrap();
    serde_json::from_str(reply.text()).unwrap()
}

/// A scheduled run sees only its own task, with its bound and started runs,
/// and only while the run still holds the conversation.
#[tokio::test]
async fn a_scheduled_run_lists_only_its_own_task_while_it_holds_the_conversation() {
    let (db, far) = periodic_run().await;
    let listed = manage_list(&db, far).await.unwrap();
    let tasks = listed["tasks"].as_array().unwrap();
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0]["schedule_id"], "task");
    assert_eq!(tasks[0]["until"]["max_runs"], 3);
    assert_eq!(tasks[0]["runs_started"], 1);
    // The owner's own turn in the same conversation sees both timers, and a
    // one-time timer shows neither field.
    let mut owner = scheduled_turn(&list_call());
    owner.scheduled_request = None;
    let page: serde_json::Value =
        serde_json::from_str(list(&db, 1, &owner, 0, 10, 1, &[]).await.unwrap().text()).unwrap();
    assert_eq!(page["tasks"].as_array().unwrap().len(), 2);
    let one_time = &page["tasks"][1];
    assert_eq!(one_time["schedule_id"], OTHER);
    assert!(one_time.get("until").is_none() && one_time.get("runs_started").is_none());
    // A cancelled run or a settled one no longer manages anything.
    run::Entity::update_many()
        .col_expr(
            run::Column::CancelRequestedAt,
            sea_orm::sea_query::Expr::value(1_i64),
        )
        .exec(&db)
        .await
        .unwrap();
    let before = entity::Entity::find_by_id(1)
        .one(&db)
        .await
        .unwrap()
        .unwrap();
    assert!(manage_list(&db, far).await.is_err());
    assert!(manage_cancel(&db, far).await.is_err());
    assert_eq!(
        entity::Entity::find_by_id(1)
            .one(&db)
            .await
            .unwrap()
            .unwrap(),
        before
    );
}

/// Ending its own task stops the future runs and keeps the current one,
/// whose settlement then completes the task; another task is out of reach.
#[tokio::test]
async fn a_scheduled_run_ends_its_own_task_and_keeps_running() {
    let (db, far) = periodic_run().await;
    let session = scheduled_turn(&list_call());
    assert_eq!(
        lock_and_cancel(&db, &session, OTHER).await["reason"],
        "task_not_in_current_conversation"
    );
    let work = run::Entity::find().one(&db).await.unwrap().unwrap();
    let reply = manage_cancel(&db, far).await.unwrap();
    assert_eq!(reply["state"], "future_runs_stopped");
    assert_eq!(reply["run_id"], "run");
    assert_eq!(reply["run_state"], "running");
    let task = entity::Entity::find_by_id(1)
        .one(&db)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(task.status, "triggered");
    assert_eq!(task.next_run_at, None);
    assert_eq!(task.active_run_id.as_deref(), Some("run"));
    assert_eq!(task.revision, 3);
    // The run keeps its lease, approvals and settlement.
    assert_eq!(run::Entity::find().one(&db).await.unwrap().unwrap(), work);
    let other = entity::Entity::find_by_id(2)
        .one(&db)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(other.status, "active");
    let host = Recorder::new(session);
    settle_on(
        &host,
        &db,
        None,
        Settlement {
            work,
            now: 2,
            outcome: ScheduledRunStatus::Succeeded,
            offline_timeout: false,
            error_kind: None,
            result_ref: None,
        },
    )
    .await
    .unwrap();
    let task = entity::Entity::find_by_id(1)
        .one(&db)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(task.status, "completed");
    assert!(task.next_run_at.is_none() && task.active_run_id.is_none());
}

/// A settlement committed first clears the run, so the old turn's
/// management is refused.
#[tokio::test]
async fn a_settled_run_no_longer_manages_its_task() {
    let (db, far) = periodic_run().await;
    let work = run::Entity::find().one(&db).await.unwrap().unwrap();
    settle_on(
        &Recorder::new(continuation_session()),
        &db,
        None,
        Settlement {
            work,
            now: 2,
            outcome: ScheduledRunStatus::Succeeded,
            offline_timeout: false,
            error_kind: None,
            result_ref: None,
        },
    )
    .await
    .unwrap();
    let before = entity::Entity::find_by_id(1)
        .one(&db)
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(
        manage_list(&db, far).await,
        Err(ScheduleStoreError::Backend(_))
    ));
    assert!(matches!(
        manage_cancel(&db, far).await,
        Err(ScheduleStoreError::Backend(_))
    ));
    assert_eq!(
        entity::Entity::find_by_id(1)
            .one(&db)
            .await
            .unwrap()
            .unwrap(),
        before
    );
}
