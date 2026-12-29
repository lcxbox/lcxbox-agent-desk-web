//! Store-level subagent behavior on real schemas: tools, scheduled runs,
//! owner controls and removal.
use super::*;
use crate::config::connection::DatabaseConnection;
use crate::entity::{
    agent_exec_task as command, agent_subagent as subagent_row,
    agent_subagent_mailbox as mailbox_row, agent_subagent_task as task_row,
};
use crate::schedule_store::{FreshTaskLease, ScheduleStore};
use desk_agent_data_store::subagent_store;
use desk_agent_protocol::{AgentScope, data_lineage::DestinationIdentity};
use desk_diagnose_core::{
    chat::{ChatMessage, ToolCall, ToolCallRef},
    model_observability::tool::ToolObservation,
    subagent::{
        mailbox::{MailboxDirection, TaskActor},
        tools as core_tools,
    },
};
use sea_orm::TransactionTrait;

async fn database() -> DatabaseConnection {
    let db = crate::config::test_support::Database::connect("sqlite::memory:")
        .await
        .unwrap();
    crate::db::initialize_schema(&db).await.unwrap();
    crate::device_code_store::get_or_create(&db, "1")
        .await
        .unwrap();
    db
}

fn scope() -> AgentScope {
    AgentScope {
        granted: Vec::new(),
        expires_at: None,
        policy_name: None,
    }
}

fn destination() -> DestinationIdentity {
    DestinationIdentity::Model {
        connection_id: "gateway".into(),
        connection_revision: 1,
        model_id: "model".into(),
        profile_revision: 1,
    }
}

/// A model message that called `name`, labelled from the conversation, in
/// the session's current turn. The session is saved with it.
async fn committed_call(
    db: &DatabaseConnection,
    session: &mut PersistedAgentSession,
    id: &str,
    name: &str,
    arguments: serde_json::Value,
) -> ToolCall {
    let call = ToolCall {
        id: id.into(),
        name: name.into(),
        arguments_json: arguments.to_string(),
    };
    let mut message = ChatMessage::agent_tool_calls(
        format!("caller-{id}"),
        "Use the subagent tool",
        vec![ToolCallRef {
            id: call.id.clone(),
            name: call.name.clone(),
            arguments_json: call.arguments_json.clone(),
        }],
    )
    .with_turn_id(session.current_turn_id.clone().unwrap());
    let labels = session
        .conversation
        .iter()
        .filter_map(|message| message.data_envelope.clone())
        .collect::<Vec<_>>();
    message.data_envelope = Some(
        desk_diagnose_core::subagent::projection::envelope(
            &message.message_id,
            &message.text,
            "model-output",
            &labels,
        )
        .unwrap(),
    );
    session.conversation.push(message);
    save(db, session).await;
    call
}

async fn save(db: &DatabaseConnection, session: &mut PersistedAgentSession) {
    use desk_diagnose_core::seam::SessionSeam;
    crate::agent_session_store::SignalAgentSessionStore::new(db.clone())
        .save(session)
        .await
        .unwrap();
}

async fn execute(
    db: &DatabaseConnection,
    session: &mut PersistedAgentSession,
    id: &str,
    name: &str,
    arguments: serde_json::Value,
) -> Result<serde_json::Value, DbErr> {
    let call = committed_call(db, session, id, name, arguments).await;
    let operation = core_tools::parse_observed(session, &call, &ToolObservation::default())
        .map_err(|_| invalid())?;
    SubAgentStore::new(db.clone())
        .execute_tool(
            session,
            &call,
            operation,
            &format!("result-{id}"),
            &ToolObservation::default(),
        )
        .await
        .map(|receipt| receipt.payload)
}

pub(crate) async fn seed_native_stop_test(
    db: &DatabaseConnection,
    conversation: &str,
    generation: &str,
) -> command::Model {
    let store = crate::agent_exec_store::SignalAgentExecStore::new(db.clone());
    store
        .create(
            &format!("action-{generation}"),
            generation,
            conversation,
            &format!("call-{generation}"),
            "original-host",
            "1",
            sea_orm::prelude::DateTimeUtc::from_timestamp_millis(20_000).unwrap(),
        )
        .await
        .unwrap();
    store.mark_running(generation).await.unwrap();
    command::Entity::find()
        .filter(command::Column::ExecutionGeneration.eq(generation))
        .one(db)
        .await
        .unwrap()
        .unwrap()
}

/// The stop changed only the stop request of the original action.
pub(crate) fn assert_stop_only(before: &command::Model, after: &command::Model) {
    assert!(after.cancel_requested_at.is_some());
    assert_eq!(after.cancel_requested_by.as_deref(), Some("1"));
    let mut facts = after.clone();
    facts.cancel_requested_at = before.cancel_requested_at;
    facts.cancel_requested_by = before.cancel_requested_by.clone();
    assert_eq!(&facts, before);
}

struct AssignedRun {
    db: DatabaseConnection,
    schedule: ScheduleStore,
    root: PersistedAgentSession,
    subagent: subagent_row::Model,
    task: task_row::Model,
}

/// A scheduled run whose main agent created a subagent, assigned it a task
/// and answered: the run waits for the task.
async fn assigned_run() -> AssignedRun {
    let (db, schedule, lease_epoch, mut root) = scheduled_root().await;

    let created = execute(
        &db,
        &mut root,
        "create",
        desk_agent_protocol::tool_names::SUBAGENT_MANAGE,
        serde_json::json!({"operation":"create","name":"checker","instructions":"Check the disks"}),
    )
    .await
    .unwrap();
    // A replay of the same call returns its committed result.
    let call = ToolCall {
        id: "create".into(),
        name: desk_agent_protocol::tool_names::SUBAGENT_MANAGE.into(),
        arguments_json: serde_json::json!({"operation":"create","name":"checker","instructions":"Check the disks"})
            .to_string(),
    };
    let operation = core_tools::parse_observed(&root, &call, &ToolObservation::default()).unwrap();
    let replay = SubAgentStore::new(db.clone())
        .execute_tool(
            &mut root,
            &call,
            operation,
            "result-create",
            &ToolObservation::default(),
        )
        .await
        .unwrap();
    assert_eq!(replay.payload, created);
    let assigned = execute(
        &db,
        &mut root,
        "assign",
        desk_agent_protocol::tool_names::SUBAGENT_MANAGE_TASK,
        serde_json::json!({"operation":"assign","subagent_id":created["subagent_id"],"title":"Disk usage",
            "details":"Check the free space","acceptance_criteria":["Report the free space"]}),
    )
    .await
    .unwrap();
    assert_eq!(assigned["state"], "todo");
    let answer = "Assigned the disk check";
    let mut message = ChatMessage::text(
        format!("answer-{}", root.conversation_id),
        desk_diagnose_core::chat::ChatRole::Assistant,
        answer,
    )
    .with_turn_id(root.current_turn_id.clone().unwrap());
    let labels = root
        .conversation
        .iter()
        .filter_map(|message| message.data_envelope.clone())
        .collect::<Vec<_>>();
    message.data_envelope = Some(
        desk_diagnose_core::subagent::projection::envelope(
            &message.message_id,
            answer,
            "model-output",
            &labels,
        )
        .unwrap(),
    );
    root.conversation.push(message);
    root.finish_turn(
        desk_diagnose_core::session::TurnState::Idle,
        desk_utils::datetime::rfc3339(jiff::Timestamp::now()),
    );
    root.handled_input_seq = root.latest_input_seq;
    save(&db, &mut root).await;
    let waiting = schedule
        .finish_answered_fresh_task(
            FreshTaskLease {
                owner: 1,
                run_id: &root.conversation_id,
                node_id: "source-node",
                run_epoch: lease_epoch,
                session_token: root.lease_token,
            },
            answer,
        )
        .await
        .unwrap();
    assert_eq!(waiting.status, "awaiting_children");
    let subagent = subagent_row::Entity::find()
        .one(&db)
        .await
        .unwrap()
        .unwrap();
    let task = task_row::Entity::find().one(&db).await.unwrap().unwrap();
    let root = *SubAgentStore::new(db.clone())
        .main_session(&root.conversation_id, "1", &root.device_id)
        .await
        .unwrap();
    AssignedRun {
        db,
        schedule,
        root,
        subagent,
        task,
    }
}

#[tokio::test]
async fn mailbox_pages_only_executable_children_before_decoding() {
    let (db, _, _, mut root) = desk_diagnose_core::future::boxed(scheduled_root).await;
    for name in ["previous", "current"] {
        let created = execute(
            &db,
            &mut root,
            name,
            desk_agent_protocol::tool_names::SUBAGENT_MANAGE,
            serde_json::json!({"operation":"create","name":name,"instructions":"Check the disks"}),
        )
        .await
        .unwrap();
        execute(
            &db,
            &mut root,
            &format!("assign-{name}"),
            desk_agent_protocol::tool_names::SUBAGENT_MANAGE_TASK,
            serde_json::json!({"operation":"assign","subagent_id":created["subagent_id"],"title":"Disk usage",
                "details":"Check the free space","acceptance_criteria":["Report the free space"]}),
        )
        .await
        .unwrap();
    }
    let rows = subagent_row::Entity::find()
        .order_by_asc(subagent_row::Column::Id)
        .all(&db)
        .await
        .unwrap();
    let store = SubAgentStore::new(db.clone());
    let current = i32::from(desk_diagnose_core::session::CONVERSATION_SCHEMA_VERSION);
    for version in [Some(current - 1), None, Some(current)] {
        session_row::Entity::update_many()
            .set(session_row::ActiveModel {
                conversation_schema_version: Set(version),
                state_json: Set("invalid".into()),
                ..Default::default()
            })
            .filter(session_row::Column::ConversationId.eq(&rows[0].child_conversation_id))
            .exec(&db)
            .await
            .unwrap();
        let page = store.mailbox_candidates(0, 1).await;
        if version == Some(current) {
            assert!(page.is_err());
        } else {
            let (candidates, cursor) = page.unwrap();
            assert_eq!(cursor, Some(rows[1].id));
            assert_eq!(candidates.len(), 1);
            assert_eq!(
                candidates[0].session.conversation_id,
                rows[1].child_conversation_id
            );
            assert!(candidates[0].has_input);
        }
    }
}

async fn mailbox(db: &DatabaseConnection, direction: MailboxDirection) -> Vec<mailbox_row::Model> {
    mailbox_row::Entity::find()
        .filter(mailbox_row::Column::Direction.eq(direction.as_str()))
        .order_by_asc(mailbox_row::Column::Id)
        .all(db)
        .await
        .unwrap()
}

async fn task(db: &DatabaseConnection, id: i64) -> task_row::Model {
    task_row::Entity::find_by_id(id)
        .one(db)
        .await
        .unwrap()
        .unwrap()
}

/// The subagent ends its task as the update_assigned_task tool would.
async fn finish_task(
    db: &DatabaseConnection,
    subagent: &subagent_row::Model,
    task: &task_row::Model,
) {
    let label = subagent_store::creation_label(subagent).unwrap();
    subagent_store::change_task_on(
        db,
        subagent,
        task,
        subagent_store::TaskChange {
            expected_revision: u64::try_from(task.revision).unwrap(),
            state: desk_agent_protocol::ai_agent::subagent::SubAgentTaskState::Done,
            result: Some(
                &desk_agent_protocol::ai_agent::subagent::SubAgentTaskResult {
                    summary: "120 GB free".into(),
                    evidence_refs: Vec::new(),
                },
            ),
            by: TaskActor::Subagent,
        },
        &label,
        jiff::Timestamp::now().as_millisecond(),
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn a_subagent_activation_stops_at_its_call_quota_and_tells_the_main_agent_once() {
    use desk_agent_protocol::ai_agent::subagent_policy::{SubAgentLimits, UpdateSubAgentPolicy};
    use desk_diagnose_core::subagent::{
        budget::{BudgetDimension, Usage},
        reservation::{CallRejection, DelegationCallKind},
    };
    let AssignedRun { db, subagent, .. } = desk_diagnose_core::future::boxed(assigned_run).await;
    let policy = crate::subagent_policy::read(&db).await.unwrap();
    crate::subagent_policy::update(
        &db,
        &UpdateSubAgentPolicy {
            expected_revision: policy.revision,
            limits: SubAgentLimits {
                activation_model_calls: 1,
                ..policy.limits
            },
        },
    )
    .await
    .unwrap();
    let store = SubAgentStore::new(db.clone());
    let claim = desk_diagnose_core::seam::ClaimTurnParams {
        conversation_id: subagent.child_conversation_id.clone(),
        actor_id: "1".into(),
        device_id: subagent.device_id.clone(),
        policy_revision: 1,
        current_pdp_scope: scope(),
        turn_id: "child-turn".into(),
        request_id: None,
        connection_id: None,
        trigger_origin: desk_diagnose_core::session::TriggerOrigin::SubAgentMailbox,
        now: desk_utils::datetime::rfc3339(jiff::Timestamp::now()),
    };
    let MailboxClaimOutcome::Claimed(claimed) =
        store.claim_mailbox_turn(&claim, false).await.unwrap()
    else {
        panic!("the assigned task starts an activation");
    };
    let upper = Usage {
        model_calls: 1,
        tool_calls: 0,
        tokens: 100,
    };
    let now_ms = jiff::Timestamp::now().as_millisecond();
    let txn = db.begin().await.unwrap();
    assert!(matches!(
        budget::reserve_budget_on(
            &txn,
            &claimed.session,
            "model-1",
            DelegationCallKind::Model,
            &"a".repeat(64),
            upper,
            now_ms,
        )
        .await
        .unwrap(),
        BudgetAdmission::Reserved(_)
    ));
    assert!(matches!(
        budget::reserve_budget_on(
            &txn,
            &claimed.session,
            "model-2",
            DelegationCallKind::Model,
            &"b".repeat(64),
            upper,
            now_ms,
        )
        .await
        .unwrap(),
        BudgetAdmission::Rejected(CallRejection::Budget(BudgetDimension::ModelCalls))
    ));
    txn.commit().await.unwrap();
    for _ in 0..2 {
        store
            .notice_after_turn(&subagent.child_conversation_id, true)
            .await
            .unwrap();
    }
    let notices: Vec<_> = mailbox(&db, MailboxDirection::ToMain)
        .await
        .into_iter()
        .filter(|entry| entry.kind == "quota_exhausted")
        .collect();
    assert_eq!(notices.len(), 1);
}

#[test]
fn only_model_safe_storage_text_reaches_the_model() {
    let safe = tools::tool_error(DbErr::Custom(format!(
        "{}The subagent changed; reload it and try again.",
        tools::MODEL_ERROR_PREFIX
    )));
    assert!(safe.safe_for_model);
    assert!(safe.message.contains("reload it"));
    let hidden = tools::tool_error(DbErr::Custom("private storage detail".into()));
    assert!(!hidden.message.contains("private storage detail"));
}

#[tokio::test]
async fn a_scheduled_run_waits_for_its_tasks_and_starts_a_new_round_on_an_update() {
    let AssignedRun {
        db,
        root,
        subagent,
        task,
        ..
    } = desk_diagnose_core::future::boxed(assigned_run).await;
    assert_eq!(subagent.root_conversation_id, root.conversation_id);
    assert_eq!(task.group_id, root.delegation_group_id.clone().unwrap());
    // The task reached the subagent's mailbox; scheduled runs are not woken
    // like ordinary conversations.
    assert_eq!(mailbox(&db, MailboxDirection::ToSubAgent).await.len(), 1);
    let store = SubAgentStore::new(db.clone());
    assert!(store.wake_candidates(8).await.unwrap().is_empty());
    let claim = |db: DatabaseConnection, root: PersistedAgentSession| async move {
        let txn = crate::db::begin_write(&db, session_row::Entity)
            .await
            .unwrap();
        let result = ScheduleStore::claim_fresh_children_on(
            &txn,
            crate::schedule_store::FreshTaskClaim {
                owner: 1,
                run_id: &root.conversation_id,
                node_id: "children-node",
                lease_seconds: 90,
                policy_revision: root.policy_revision,
                scope: root.scope_snapshot.clone(),
            },
        )
        .await;
        txn.commit().await.unwrap();
        result
    };
    // Without an update the run keeps waiting.
    assert!(claim(db.clone(), root.clone()).await.is_err());
    finish_task(&db, &subagent, &task).await;
    let [update]: [_; 1] = mailbox(&db, MailboxDirection::ToMain)
        .await
        .try_into()
        .unwrap();
    assert_eq!(update.kind, "task_state_changed");
    let round = claim(db.clone(), root.clone()).await.unwrap();
    let run_id = root.conversation_id.clone();
    assert_eq!(
        round.current_turn_id.as_deref(),
        Some(format!("{run_id}-turn-2").as_str())
    );
    let notice = round.conversation.last().unwrap();
    assert!(notice.text.contains("subagent_updates"));
    assert_eq!(notice.turn_id, round.current_turn_id);
    assert!(
        mailbox(&db, MailboxDirection::ToMain).await[0]
            .consumed_at_ms
            .is_some()
    );
    // The scheduled run's subagent stays live while the run is.
    assert!(
        check_child_action_on(&db, &tools::child_session_on(&db, &subagent).await.unwrap())
            .await
            .unwrap()
    );
}

#[tokio::test]
async fn a_waiting_run_survives_the_loss_of_its_executor_and_is_not_settled_while_healthy() {
    use crate::entity::agent_schedule_run as run;
    let AssignedRun {
        db, schedule, root, ..
    } = desk_diagnose_core::future::boxed(assigned_run).await;
    let waiting = run::Entity::find()
        .filter(run::Column::RunId.eq(&root.conversation_id))
        .one(&db)
        .await
        .unwrap()
        .unwrap();
    // A healthy wait is neither completed nor expired.
    assert!(
        !schedule
            .settle_fresh_children_wait(&root.conversation_id)
            .await
            .unwrap()
    );
    run::Entity::update_many()
        .set(run::ActiveModel {
            status: Set("running".into()),
            lease_owner: Set(Some("lost-node".into())),
            lease_deadline: Set(Some(jiff::Timestamp::now().as_millisecond() - 1)),
            ..Default::default()
        })
        .filter(run::Column::Id.eq(waiting.id))
        .exec(&db)
        .await
        .unwrap();
    assert!(
        schedule
            .recover_action_free_fresh_task(&root.conversation_id)
            .await
            .unwrap()
    );
    let recovered = run::Entity::find_by_id(waiting.id)
        .one(&db)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(recovered.status, "awaiting_children");
    assert_eq!(recovered.result_ref, waiting.result_ref);
    assert!(recovered.lease_owner.is_none() && recovered.lease_deadline.is_none());
    assert_eq!(
        schedule
            .read(1, &waiting.schedule_id)
            .await
            .unwrap()
            .active_run_id
            .as_deref(),
        Some(root.conversation_id.as_str())
    );
}

#[tokio::test]
async fn cancelling_a_waiting_run_cancels_its_unfinished_tasks() {
    let AssignedRun {
        db,
        schedule,
        root,
        subagent,
        task: assigned,
    } = desk_diagnose_core::future::boxed(assigned_run).await;
    crate::entity::agent_schedule_run::Entity::update_many()
        .set(crate::entity::agent_schedule_run::ActiveModel {
            cancel_requested_at: Set(Some(jiff::Timestamp::now().as_millisecond())),
            ..Default::default()
        })
        .filter(crate::entity::agent_schedule_run::Column::RunId.eq(&root.conversation_id))
        .exec(&db)
        .await
        .unwrap();
    assert!(
        schedule
            .settle_fresh_children_wait(&root.conversation_id)
            .await
            .unwrap()
    );
    assert_eq!(task(&db, assigned.id).await.state, "cancelled");
    let definition = crate::entity::agent_schedule_run::Entity::find()
        .filter(crate::entity::agent_schedule_run::Column::RunId.eq(&root.conversation_id))
        .one(&db)
        .await
        .unwrap()
        .unwrap()
        .schedule_id;
    assert!(
        schedule
            .read(1, &definition)
            .await
            .unwrap()
            .active_run_id
            .is_none()
    );
    // The subagent is told; its main agent is not, the run itself ended.
    let to_subagent = mailbox(&db, MailboxDirection::ToSubAgent).await;
    assert_eq!(to_subagent.last().unwrap().kind, "task_cancelled");
    assert!(
        mailbox(&db, MailboxDirection::ToMain)
            .await
            .iter()
            .all(|entry| entry.kind == "task_state_changed")
    );
    // A subagent of an ended run can no longer act.
    let child = tools::child_session_on(&db, &subagent).await.unwrap();
    assert!(!check_child_action_on(&db, &child).await.unwrap());
}

#[tokio::test]
async fn the_owner_cancels_a_task_and_both_agents_are_told() {
    let AssignedRun {
        db,
        root,
        subagent,
        task: assigned,
        ..
    } = desk_diagnose_core::future::boxed(assigned_run).await;
    let store = SubAgentStore::new(db.clone());
    // A stale revision is refused with text the owner can act on.
    let stale = store
        .cancel_task_for_owner(
            &root.conversation_id,
            "1",
            &root.device_id,
            &subagent.subagent_id,
            &assigned.task_id,
            7,
        )
        .await
        .unwrap_err();
    assert!(tools::model_error(&stale).is_some());
    let cancelled = store
        .cancel_task_for_owner(
            &root.conversation_id,
            "1",
            &root.device_id,
            &subagent.subagent_id,
            &assigned.task_id,
            1,
        )
        .await
        .unwrap();
    assert_eq!(
        cancelled.task.state,
        desk_agent_protocol::ai_agent::subagent::SubAgentTaskState::Cancelled
    );
    assert_eq!(
        mailbox(&db, MailboxDirection::ToSubAgent)
            .await
            .last()
            .unwrap()
            .kind,
        "task_cancelled"
    );
    assert_eq!(
        mailbox(&db, MailboxDirection::ToMain).await[0].kind,
        "task_state_changed"
    );
    // Another owner scope cannot read the subagent's tasks.
    assert!(
        store
            .tasks_for_owner(
                &root.conversation_id,
                "2",
                &root.device_id,
                &subagent.subagent_id,
                None,
                None
            )
            .await
            .is_err()
    );
    let page = store
        .tasks_for_owner(
            &root.conversation_id,
            "1",
            &root.device_id,
            &subagent.subagent_id,
            None,
            None,
        )
        .await
        .unwrap();
    assert_eq!(page.items.len(), 1);
}

#[tokio::test]
async fn deleting_a_subagent_stops_its_work_and_tells_the_main_agent() {
    let AssignedRun {
        db,
        root,
        subagent,
        task: assigned,
        ..
    } = desk_diagnose_core::future::boxed(assigned_run).await;
    let action = seed_native_stop_test(&db, &subagent.child_conversation_id, "child-action").await;
    let store = SubAgentStore::new(db.clone());
    assert!(
        store
            .delete_for_owner(
                &root.conversation_id,
                "1",
                &root.device_id,
                &subagent.subagent_id,
                9
            )
            .await
            .is_err()
    );
    store
        .delete_for_owner(
            &root.conversation_id,
            "1",
            &root.device_id,
            &subagent.subagent_id,
            u64::try_from(subagent.version).unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(task(&db, assigned.id).await.state, "cancelled");
    assert!(
        mailbox(&db, MailboxDirection::ToSubAgent)
            .await
            .iter()
            .all(|entry| entry.consumed_at_ms.is_some() || entry.voided_at_ms.is_some())
    );
    assert_eq!(
        mailbox(&db, MailboxDirection::ToMain)
            .await
            .last()
            .unwrap()
            .kind,
        "deleted"
    );
    let after = command::Entity::find_by_id(action.id)
        .one(&db)
        .await
        .unwrap()
        .unwrap();
    assert_stop_only(&action, &after);
    let snapshot = snapshot_on(&db, &root).await.unwrap();
    assert!(snapshot.subagents.is_empty());
    let child = tools::child_session_on(&db, &subagent).await.unwrap();
    assert!(!check_child_action_on(&db, &child).await.unwrap());
}

#[tokio::test]
async fn a_subagent_has_no_main_agent_tools_and_reports_only_its_own_tasks() {
    let AssignedRun {
        db,
        subagent,
        task: assigned,
        ..
    } = desk_diagnose_core::future::boxed(assigned_run).await;
    let claim = desk_diagnose_core::seam::ClaimTurnParams {
        conversation_id: subagent.child_conversation_id.clone(),
        actor_id: "1".into(),
        device_id: subagent.device_id.clone(),
        policy_revision: 1,
        current_pdp_scope: scope(),
        turn_id: "child-turn".into(),
        request_id: None,
        connection_id: None,
        trigger_origin: desk_diagnose_core::session::TriggerOrigin::SubAgentMailbox,
        now: desk_utils::datetime::rfc3339(jiff::Timestamp::now()),
    };
    let MailboxClaimOutcome::Claimed(claimed) = SubAgentStore::new(db.clone())
        .claim_mailbox_turn(&claim, false)
        .await
        .unwrap()
    else {
        panic!("the assigned task starts the subagent");
    };
    let mut child = claimed.session;
    // The claim gave the subagent its task as input and consumed it.
    assert!(
        child
            .authorization_requirement()
            .unwrap()
            .text
            .contains("Disk usage")
    );
    assert!(
        mailbox(&db, MailboxDirection::ToSubAgent).await[0]
            .consumed_at_ms
            .is_some()
    );
    assert!(
        execute(
            &db,
            &mut child,
            "child-create",
            desk_agent_protocol::tool_names::SUBAGENT_MANAGE,
            serde_json::json!({"operation":"create","name":"nested","instructions":"x"}),
        )
        .await
        .is_err()
    );
    let foreign = execute(
        &db,
        &mut child,
        "child-foreign",
        desk_agent_protocol::tool_names::SUBAGENT_REPORT,
        serde_json::json!({"operation":"update_task","task_id":"task-unknown","state":"in_progress","expected_revision":1}),
    )
    .await
    .unwrap_err();
    assert!(tools::model_error(&foreign).is_some());
    let started = execute(
        &db,
        &mut child,
        "child-start",
        desk_agent_protocol::tool_names::SUBAGENT_REPORT,
        serde_json::json!({"operation":"update_task","task_id":assigned.task_id,"state":"in_progress","expected_revision":1}),
    )
    .await
    .unwrap();
    assert_eq!(started["state"], "in_progress");
    assert_eq!(task(&db, assigned.id).await.revision, 2);
}

/// The owner's stop with the subagents ends their current work but leaves a
/// running background service; deleting the subagent stops it.
#[tokio::test]
async fn a_stop_with_subagents_keeps_their_background_services_and_deletion_stops_them() {
    use sea_orm::ActiveModelTrait;
    let AssignedRun {
        db, root, subagent, ..
    } = desk_diagnose_core::future::boxed(assigned_run).await;
    let foreground =
        seed_native_stop_test(&db, &subagent.child_conversation_id, "child-action").await;
    let mut service: command::ActiveModel =
        seed_native_stop_test(&db, &subagent.child_conversation_id, "child-service")
            .await
            .into();
    service.run_mode = Set(crate::agent_exec_store::RUN_MODE_BACKGROUND.into());
    let service = service.update(&db).await.unwrap();
    let store = SubAgentStore::new(db.clone());
    store
        .stop_for_owner(
            &root.conversation_id,
            "1",
            &root.device_id,
            &desk_agent_protocol::ai_agent::subagent::AiAgentStopControl {
                client_request_id: "stop-with-services".into(),
                expected_input_revision: root.input_revision,
                expected_control_revision: root.control_revision,
                subagent_choice: Some(
                    desk_agent_protocol::ai_agent::subagent::SubAgentStopChoice::IncludeSubAgents,
                ),
            },
        )
        .await
        .unwrap();
    let current = |id: i64| {
        let db = db.clone();
        async move {
            command::Entity::find_by_id(id)
                .one(&db)
                .await
                .unwrap()
                .unwrap()
        }
    };
    assert_stop_only(&foreground, &current(foreground.id).await);
    assert_eq!(current(service.id).await, service);

    let subagent = subagent_store::find_on(&db, &root.conversation_id, "1", &subagent.subagent_id)
        .await
        .unwrap();
    store
        .delete_for_owner(
            &root.conversation_id,
            "1",
            &root.device_id,
            &subagent.subagent_id,
            u64::try_from(subagent.version).unwrap(),
        )
        .await
        .unwrap();
    assert_stop_only(&service, &current(service.id).await);
}

/// A scheduled binding keeps a subagent update from waking the main
/// conversation: the mailbox keeps the update, and the wake after the
/// release claims it once.
#[tokio::test]
async fn a_main_wake_waits_for_the_release_of_a_scheduled_binding() {
    main_wake_after_release(false).await;
}

#[tokio::test]
async fn main_wake_yields_to_adjustments_and_consumes_once_after_recovery() {
    main_wake_after_release(true).await;
}

async fn main_wake_after_release(adjust: bool) {
    use sea_orm::ActiveModelTrait;
    let db = database().await;
    let mut session = PersistedAgentSession::new(
        "wake-root",
        "1",
        "DEVICE",
        1,
        scope(),
        "2026-12-01T00:00:00Z",
    );
    session.surface = desk_diagnose_core::session::AgentSessionSurface::AiAgent;
    // A scheduled run saved its answer and has not settled yet.
    session.trigger_origin = desk_diagnose_core::session::TriggerOrigin::ScheduledContinuation;
    session.current_request_id = Some("run".into());
    session.scheduled_request = Some(Box::new(
        desk_diagnose_core::ai_agent::scheduled_retrieval::ScheduledRequestBinding {
            schedule_id: "schedule".into(),
            run_id: "run".into(),
            execution_target: desk_diagnose_core::dynamic_run::AgentInputTarget::fixed(
                "DEVICE".into(),
            ),
            original_read_context: None,
            recorded_at_unix_ms: 1,
        },
    ));
    let write = |session: PersistedAgentSession| {
        let db = db.clone();
        async move {
            session_row::Entity::update_many()
                .col_expr(
                    session_row::Column::StateJson,
                    sea_orm::sea_query::Expr::value(session.encode_json_for_storage().unwrap()),
                )
                .filter(session_row::Column::ConversationId.eq("wake-root"))
                .exec(&db)
                .await
                .unwrap();
        }
    };
    session_row::ActiveModel {
        conversation_id: Set("wake-root".into()),
        actor_id: Set("1".into()),
        device_id: Set("DEVICE".into()),
        state_json: Set(session.encode_json_for_storage().unwrap()),
        version: Set(0),
        lease_token: Set(0),
        created_at: Set(desk_agent_data_store::datetime::utc_now()),
        updated_at: Set(desk_agent_data_store::datetime::utc_now()),
        ..Default::default()
    }
    .insert(&db)
    .await
    .unwrap();
    subagent_row::ActiveModel {
        subagent_id: Set("agent-1".into()),
        actor_id: Set("1".into()),
        device_id: Set("DEVICE".into()),
        root_conversation_id: Set("wake-root".into()),
        child_conversation_id: Set("wake-child".into()),
        origin_key: Set("origin".into()),
        name: Set("disk".into()),
        instructions: Set("Check the disks".into()),
        creation_label_json: Set("{}".into()),
        activation: Set(1),
        activation_model_calls: Set(0),
        activation_tool_calls: Set(0),
        model_calls_used: Set(0),
        tool_calls_used: Set(0),
        ended_seq: Set(0),
        version: Set(1),
        created_at: Set(0),
        updated_at: Set(0),
        ..Default::default()
    }
    .insert(&db)
    .await
    .unwrap();
    let payload = desk_diagnose_core::subagent::mailbox::MailboxPayload {
        content: desk_diagnose_core::subagent::mailbox::MailboxContent::Message {
            task_id: None,
            text: "120 GB free".into(),
        },
        label: desk_diagnose_core::model_message_labels::model_bound_user_message(
            "issuing".into(),
            "Check the disks".into(),
            destination(),
        )
        .unwrap()
        .data_envelope
        .unwrap(),
        read_context: None,
    };
    let notice = |key: &str| mailbox_row::ActiveModel {
        entry_key: Set(key.into()),
        subagent_id: Set("agent-1".into()),
        root_conversation_id: Set("wake-root".into()),
        direction: Set(MailboxDirection::ToMain.as_str().into()),
        kind: Set(payload.content.kind().into()),
        task_id: Set(None),
        payload_json: Set(payload.encode().unwrap()),
        created_at: Set(0),
        ..Default::default()
    };
    notice("update").insert(&db).await.unwrap();
    let store = SubAgentStore::new(db.clone());
    let params = desk_diagnose_core::seam::ClaimTurnParams {
        conversation_id: "wake-root".into(),
        actor_id: "1".into(),
        device_id: "DEVICE".into(),
        policy_revision: 1,
        current_pdp_scope: scope(),
        turn_id: "wake-turn".into(),
        request_id: None,
        connection_id: None,
        trigger_origin: desk_diagnose_core::session::TriggerOrigin::SubAgentCompletion,
        now: desk_utils::datetime::rfc3339(jiff::Timestamp::now()),
    };
    assert!(matches!(
        store.claim_main_wake(&params, 20).await.unwrap(),
        WakeOutcome::Idle
    ));
    let [kept]: [_; 1] = mailbox(&db, MailboxDirection::ToMain)
        .await
        .try_into()
        .unwrap();
    assert!(kept.consumed_at_ms.is_none());
    session.scheduled_request = None;
    if adjust {
        use desk_diagnose_core::session::{TriggerOrigin, TurnState};
        // The scanner saw an eligible root before the adjustment arrived.
        write(session.clone()).await;
        let stale = store
            .main_session("wake-root", "1", &params.device_id)
            .await
            .unwrap();
        assert!(!subagent_store::wake::should_defer(&stale));
        session.current_request_id = None;
        session.adopt_trigger(TriggerOrigin::User, "original");
        session.current_turn_id = Some("original".into());
        session.turn_state = TurnState::Running;
        session.input_revision = 1;
        let target = session.steer_target().unwrap();
        session
            .accept_adjustment(&target, "request-b", "adjustment")
            .unwrap();
        session.input_revision = 2;
        session.latest_input_seq = 2;
        session.handled_input_seq = 1;
        session.begin_focus_epoch(2, []).unwrap();
        session.bind_agent_input_targets(&[]).unwrap();
        session.conversation.push(
            desk_diagnose_core::model_message_labels::model_bound_user_message(
                "adjustment".into(),
                "Continue".into(),
                destination(),
            )
            .unwrap(),
        );
        session.finish_turn(TurnState::Idle, &params.now);
        write(session.clone()).await;
        assert!(matches!(
            store.claim_main_wake(&params, 20).await.unwrap(),
            WakeOutcome::Idle
        ));
        // A second notice arrives after admission. Neither notice may
        // start an owner message, even if the owner never got a turn.
        notice("update-after").insert(&db).await.unwrap();
        let mut blocked = session.clone();
        for state in [TurnState::Idle, TurnState::Failed] {
            blocked.steering = None;
            if state == TurnState::Failed {
                blocked.handled_input_seq = blocked.latest_input_seq;
            }
            blocked.finish_turn(state, &params.now);
            write(blocked.clone()).await;
            assert!(matches!(
                store.claim_main_wake(&params, 20).await.unwrap(),
                WakeOutcome::Idle
            ));
        }
        session.bind_adjustments("owner").unwrap();
        session.handled_input_seq = session.latest_input_seq;
        session.current_turn_id = Some("owner".into());
        session.main_stopped = true;
        write(session.clone()).await;
        assert!(matches!(
            store.claim_main_wake(&params, 20).await.unwrap(),
            WakeOutcome::Idle
        ));
        let retained = store
            .main_session("wake-root", "1", &params.device_id)
            .await
            .unwrap();
        assert_eq!(retained.automation_turns_used, 0);
        assert!(
            mailbox(&db, MailboxDirection::ToMain)
                .await
                .iter()
                .all(|row| row.consumed_at_ms.is_none())
        );
        // The owner has claimed the input. A stale lease no longer
        // prevents the recovered, settled conversation from waking.
        session.main_stopped = false;
        session.finish_turn(TurnState::Failed, &params.now);
        session_row::Entity::update_many()
            .col_expr(
                session_row::Column::LeaseDeadline,
                sea_orm::sea_query::Expr::value(
                    desk_agent_data_store::datetime::utc_now()
                        - desk_agent_data_store::datetime::database_interval(
                            jiff::SignedDuration::from_secs(60),
                        ),
                ),
            )
            .filter(session_row::Column::ConversationId.eq("wake-root"))
            .exec(&db)
            .await
            .unwrap();
    }
    write(session).await;
    let WakeOutcome::Claimed(claimed) = store.claim_main_wake(&params, 20).await.unwrap() else {
        panic!("the released conversation is woken");
    };
    assert_eq!(
        claimed.session.current_turn_id.as_deref(),
        Some("wake-turn")
    );
    assert!(
        claimed
            .session
            .conversation
            .last()
            .unwrap()
            .text
            .contains("120 GB free")
    );
    let delivered = mailbox(&db, MailboxDirection::ToMain).await;
    assert_eq!(delivered.len(), if adjust { 2 } else { 1 });
    for row in delivered {
        assert_eq!(row.consumer_turn_id.as_deref(), Some("wake-turn"));
    }
    assert_eq!(claimed.session.automation_turns_used, 1);
    assert!(store.wake_candidates(8).await.unwrap().is_empty());
    assert!(matches!(
        store.claim_main_wake(&params, 20).await.unwrap(),
        WakeOutcome::Idle
    ));
}

#[tokio::test]
async fn wake_and_fresh_children_compacted_notifications_recall_and_clear_once() {
    use desk_agent_protocol::tool_names::CONVERSATION_LOAD_HISTORY as LOAD_CONVERSATION_HISTORY_TOOL_NAME;
    use desk_diagnose_core::{
        chat::{ChatMessage, ToolCall},
        conversation_history::{HistoryLoadContext, HistoryPage, load_history_page_bounded},
        model_context::{
            CompressorProvenanceV1, ContextBuildPlan, PinnedContextPolicy,
            apply_validated_checkpoint, parse_validated_context_summary, plan_model_context,
        },
        model_profile::WireProtocol,
        replay::SourceContextKey,
        session::{PendingModelEventKind, TurnState},
    };
    use sea_orm::{ActiveModelTrait, EntityTrait, QueryFilter};
    use std::collections::HashSet;

    // Part A: wake.rs appends SubagentNotification, compacts, recalls via work_state msgN, clears, and never double-wakes.
    let db = database().await;
    let mut session = PersistedAgentSession::new(
        "wake-compact",
        "1",
        "DEVICE",
        1,
        scope(),
        "2026-12-01T00:00:00Z",
    );
    session.surface = desk_diagnose_core::session::AgentSessionSurface::AiAgent;
    session_row::ActiveModel {
        conversation_id: Set("wake-compact".into()),
        actor_id: Set("1".into()),
        device_id: Set("DEVICE".into()),
        state_json: Set(session.encode_json_for_storage().unwrap()),
        version: Set(0),
        lease_token: Set(0),
        created_at: Set(desk_agent_data_store::datetime::utc_now()),
        updated_at: Set(desk_agent_data_store::datetime::utc_now()),
        ..Default::default()
    }
    .insert(&db)
    .await
    .unwrap();
    subagent_row::ActiveModel {
        subagent_id: Set("agent-compact".into()),
        actor_id: Set("1".into()),
        device_id: Set("DEVICE".into()),
        root_conversation_id: Set("wake-compact".into()),
        child_conversation_id: Set("wake-child-compact".into()),
        origin_key: Set("origin".into()),
        name: Set("disk".into()),
        instructions: Set("Check the disks".into()),
        creation_label_json: Set("{}".into()),
        activation: Set(1),
        activation_model_calls: Set(0),
        activation_tool_calls: Set(0),
        model_calls_used: Set(0),
        tool_calls_used: Set(0),
        ended_seq: Set(0),
        version: Set(1),
        created_at: Set(0),
        updated_at: Set(0),
        ..Default::default()
    }
    .insert(&db)
    .await
    .unwrap();
    let payload = desk_diagnose_core::subagent::mailbox::MailboxPayload {
        content: desk_diagnose_core::subagent::mailbox::MailboxContent::Message {
            task_id: None,
            text: "120 GB free".into(),
        },
        label: desk_diagnose_core::model_message_labels::model_bound_user_message(
            "issuing".into(),
            "Check the disks".into(),
            destination(),
        )
        .unwrap()
        .data_envelope
        .unwrap(),
        read_context: None,
    };
    mailbox_row::ActiveModel {
        entry_key: Set("update-compact".into()),
        subagent_id: Set("agent-compact".into()),
        root_conversation_id: Set("wake-compact".into()),
        direction: Set(MailboxDirection::ToMain.as_str().into()),
        kind: Set(payload.content.kind().into()),
        task_id: Set(None),
        payload_json: Set(payload.encode().unwrap()),
        created_at: Set(0),
        ..Default::default()
    }
    .insert(&db)
    .await
    .unwrap();

    let store = SubAgentStore::new(db.clone());
    let params = desk_diagnose_core::seam::ClaimTurnParams {
        conversation_id: "wake-compact".into(),
        actor_id: "1".into(),
        device_id: "DEVICE".into(),
        policy_revision: 1,
        current_pdp_scope: scope(),
        turn_id: "wake-turn-1".into(),
        request_id: None,
        connection_id: None,
        trigger_origin: desk_diagnose_core::session::TriggerOrigin::SubAgentCompletion,
        now: desk_utils::datetime::rfc3339(jiff::Timestamp::now()),
    };
    let WakeOutcome::Claimed(mut claimed) = store.claim_main_wake(&params, 20).await.unwrap()
    else {
        panic!("wake must claim session and deliver notification");
    };
    let notice_id = claimed
        .session
        .conversation
        .last()
        .unwrap()
        .message_id
        .clone();
    assert!(claimed.session.pending_model_events.iter().any(|e| {
        e.message_id == notice_id && e.kind == PendingModelEventKind::SubagentNotification
    }));

    // Compact history covering notice_id, persist, reload, surface msgN in work_state, and recall body.
    for i in 1..=260 {
        let mut filler = desk_diagnose_core::model_message_labels::model_bound_user_message(
            format!("fill-u-{i}"),
            "fill ".repeat(700),
            destination(),
        )
        .unwrap();
        filler.turn_id = Some("wake-turn-1".into());
        claimed.session.conversation.push(filler);
        claimed.session.conversation.push(ChatMessage::text(
            format!("fill-a-{i}"),
            desk_diagnose_core::chat::ChatRole::Assistant,
            "ok",
        ));
    }
    let source = SourceContextKey::derive(
        WireProtocol::OpenAiChatCompletions,
        "gateway",
        "gpt-test",
        "openai",
    );
    let policy = PinnedContextPolicy::checkpoint_summary(source, 1, 256_000, 1).unwrap();
    let ContextBuildPlan::NeedsCompression(plan) = plan_model_context(
        &claimed.session.conversation,
        &claimed.session.model_context_state,
        &policy,
        claimed.session.version,
    )
    .unwrap() else {
        panic!("expected compaction plan over 260 turns");
    };
    let cited = plan
        .input
        .summarize_only_range
        .allowed_source_message_ids
        .last()
        .unwrap()
        .clone();
    let validated = parse_validated_context_summary(
        &serde_json::json!({
            "goals": [{"text": "Compacted subagent notification", "source_message_ids": [cited]}],
            "historical_constraints": [],
            "reported_observations": [],
            "completed_actions": [],
            "unresolved_questions": [],
            "next_steps": [],
            "important_identifiers": [],
            "omitted_evidence": []
        })
        .to_string(),
        &plan,
        CompressorProvenanceV1::for_call(
            &policy,
            1,
            "d".repeat(64),
            "2026-12-01T00:05:00Z",
            "wake-turn-1",
        ),
    )
    .unwrap();
    let (next_state, view, _) = apply_validated_checkpoint(
        &plan,
        validated,
        &claimed.session.conversation,
        &claimed.session.model_context_state,
        claimed.session.version,
    )
    .unwrap();
    claimed.session.model_context_state = next_state;
    session_row::Entity::update_many()
        .col_expr(
            session_row::Column::StateJson,
            sea_orm::sea_query::Expr::value(claimed.session.encode_json_for_storage().unwrap()),
        )
        .filter(session_row::Column::ConversationId.eq("wake-compact"))
        .exec(&db)
        .await
        .unwrap();
    let persisted_row = session_row::Entity::find()
        .filter(session_row::Column::ConversationId.eq("wake-compact"))
        .one(&db)
        .await
        .unwrap()
        .unwrap();
    let mut reloaded = PersistedAgentSession::decode_json(&persisted_row.state_json).unwrap();
    assert!(!view.messages.iter().any(|m| m.message_id == notice_id));
    assert!(reloaded.pending_model_events.iter().any(|e| {
        e.message_id == notice_id && e.kind == PendingModelEventKind::SubagentNotification
    }));

    let recall_call = ToolCall {
        id: "hist-wake".into(),
        name: LOAD_CONVERSATION_HISTORY_TOOL_NAME.into(),
        arguments_json: serde_json::json!({ "around_message_id": &notice_id, "limit": 4 })
            .to_string(),
    };
    let covered_through = reloaded
        .model_context_state
        .entries
        .first()
        .and_then(|e| e.checkpoint.as_ref())
        .map(|cp| cp.v1().covered_through_message_id.clone())
        .unwrap();
    let hist = load_history_page_bounded(
        &recall_call,
        &reloaded.conversation,
        None,
        Some(&covered_through),
        &HistoryLoadContext {
            ui_references: Some(&reloaded.ui_references),
            call_id: &recall_call.id,
            ..Default::default()
        },
        10_000,
    )
    .unwrap();
    let page: HistoryPage = serde_json::from_str(&hist.content).unwrap();
    assert!(
        page.messages
            .iter()
            .any(|m| m.message_id == notice_id && m.text.contains("120 GB free"))
    );

    let cleared = HashSet::from([notice_id]);
    reloaded.clear_pending_model_events(&cleared);
    assert!(reloaded.pending_model_events.is_empty());
    reloaded.finish_turn(TurnState::Idle, "2026-12-01T00:06:00Z");
    session_row::Entity::update_many()
        .col_expr(
            session_row::Column::StateJson,
            sea_orm::sea_query::Expr::value(reloaded.encode_json_for_storage().unwrap()),
        )
        .filter(session_row::Column::ConversationId.eq("wake-compact"))
        .exec(&db)
        .await
        .unwrap();
    let params_second = desk_diagnose_core::seam::ClaimTurnParams {
        turn_id: "wake-turn-2".into(),
        ..params
    };
    assert!(matches!(
        store.claim_main_wake(&params_second, 20).await.unwrap(),
        WakeOutcome::Idle
    ));
    let [consumed]: [_; 1] = mailbox(&db, MailboxDirection::ToMain)
        .await
        .try_into()
        .unwrap();
    assert!(consumed.consumed_at_ms.is_some());

    // Part B: fresh_children path records PendingModelEventKind::SubagentNotification and consumes mailbox once.
    let AssignedRun {
        db: fresh_db,
        root,
        subagent,
        task,
        ..
    } = desk_diagnose_core::future::boxed(assigned_run).await;
    finish_task(&fresh_db, &subagent, &task).await;
    let claim_fresh = || {
        let db = fresh_db.clone();
        let root = root.clone();
        async move {
            let txn = crate::db::begin_write(&db, session_row::Entity)
                .await
                .unwrap();
            let result = ScheduleStore::claim_fresh_children_on(
                &txn,
                crate::schedule_store::FreshTaskClaim {
                    owner: 1,
                    run_id: &root.conversation_id,
                    node_id: "children-node",
                    lease_seconds: 90,
                    policy_revision: root.policy_revision,
                    scope: root.scope_snapshot.clone(),
                },
            )
            .await;
            txn.commit().await.unwrap();
            result
        }
    };
    let round = claim_fresh().await.unwrap();
    let fresh_notice_id = &round.conversation.last().unwrap().message_id;
    assert!(round.pending_model_events.iter().any(|e| {
        e.message_id == *fresh_notice_id && e.kind == PendingModelEventKind::SubagentNotification
    }));
    assert!(
        mailbox(&fresh_db, MailboxDirection::ToMain).await[0]
            .consumed_at_ms
            .is_some()
    );
    assert!(claim_fresh().await.is_err());
}

async fn scheduled_root() -> (
    DatabaseConnection,
    ScheduleStore,
    i64,
    PersistedAgentSession,
) {
    let db = database().await;
    let (schedule, definition) =
        crate::schedule_store::tests::enabled_fresh_task_on(db.clone(), Some("1"), 1, None).await;
    let queued = schedule
        .enqueue_manual(1, &definition.schedule_id, "subagent-run")
        .await
        .unwrap();
    let txn = db.begin().await.unwrap();
    let work = ScheduleStore::claim_queued_on(&txn, &queued.run_id, "source-node", 90)
        .await
        .unwrap();
    let authority = desk_agent_data_store::schedule::lock_run_authority(
        &txn,
        1,
        "1",
        &work.run_id,
        "source-node",
        work.lease_epoch,
    )
    .await
    .unwrap();
    let initial = ScheduleStore::insert_fresh_session_on(&txn, &authority, 1, scope())
        .await
        .unwrap();
    txn.commit().await.unwrap();
    let (root, _) = SubAgentStore::new(db.clone())
        .initialize_scheduled_source(&initial, "source-node", work.lease_epoch, &destination())
        .await
        .unwrap();

    (db, schedule, work.lease_epoch, *root)
}

#[tokio::test]
async fn fork_skill_commits_a_private_child_and_wakes_after_its_report() {
    use desk_agent_protocol::ai_agent::skill::{SkillExecutionContext, SkillOrigin, SkillScope};
    use desk_diagnose_core::skills::{SkillCatalog, StoredSkillEntry};
    let (db, _, _, mut root) = desk_diagnose_core::future::boxed(scheduled_root).await;
    let call = committed_call(
        &db,
        &mut root,
        "fork-call",
        "skill_load",
        serde_json::json!({"skill_ref":"platform/checker"}),
    )
    .await;
    let catalog = SkillCatalog {
        stored: vec![StoredSkillEntry {
            skill_id: "frozen".into(),
            scope: SkillScope::Platform,
            name: "checker".into(),
            description: "Check disks".into(),
            version: 4,
            origin: SkillOrigin::Imported,
            size_bytes: 10,
            resources: vec![],
            disable_model_invocation: false,
            user_invocable: true,
            argument_hint: None,
            when_to_use: None,
            execution_context: SkillExecutionContext::Fork,
        }],
        ..Default::default()
    };
    root.skills
        .apply(root.input_revision, &call, &catalog)
        .unwrap();
    let store = SubAgentStore::new(db.clone());
    assert!(
        store
            .fork_skills(&mut root, Some(&call), "fork-result")
            .await
            .unwrap()
    );
    assert!(root.skills.loaded_stored(root.input_revision).is_empty());
    assert!(root.subagent_wait.is_some());
    assert!(
        subagent_store::persistent_on(&db, &root.conversation_id, "1")
            .await
            .unwrap()
            .is_empty()
    );
    let row = subagent_row::Entity::find()
        .one(&db)
        .await
        .unwrap()
        .unwrap();
    assert!(row.ephemeral_fork);
    assert!(
        subagent_store::find_persistent_on(&db, &root.conversation_id, "1", &row.subagent_id)
            .await
            .is_err()
    );
    let child = tools::child_session_on(&db, &row).await.unwrap();
    assert_eq!(
        child.skills.loaded_stored(child.input_revision),
        [("frozen".into(), 4)]
    );
    assert_eq!(
        child.approval_delegation_conversation_id(),
        root.conversation_id
    );
    assert_eq!(
        child.has_direct_approval_origin(),
        root.has_direct_approval_origin()
    );
    assert!(child.scope_snapshot.granted.is_empty());
    let task = task_row::Entity::find().one(&db).await.unwrap().unwrap();
    assert_eq!(task.group_id, root.delegation_group_id.clone().unwrap());
    assert_eq!(task.details, root.authorization_requirement().unwrap().text);
    assert_eq!(mailbox(&db, MailboxDirection::ToSubAgent).await.len(), 1);
    assert!(
        wake::pending_updates_on(&db, &root)
            .await
            .unwrap()
            .2
            .is_none()
    );
    finish_task(&db, &row, &task).await;
    assert_eq!(
        wake::pending_updates_on(&db, &root).await.unwrap().2,
        Some(desk_diagnose_core::subagent::wait::WaitStatus::Ready)
    );
    assert!(
        subagent_store::pending_on(&db, MailboxDirection::ToSubAgent, &row.subagent_id, 1)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(mailbox(&db, MailboxDirection::ToMain).await.len(), 1);
    desk_diagnose_core::subagent::wait::resolve(
        &mut root,
        desk_diagnose_core::subagent::wait::WaitStatus::Ready,
    )
    .unwrap();
    assert!(root.subagent_wait.is_none());
    assert!(root.conversation.last().unwrap().text.contains("ready"));
}

async fn input_fixture() -> (DatabaseConnection, PersistedAgentSession) {
    use sea_orm::ActiveModelTrait;
    let db = database().await;
    let now = desk_agent_data_store::datetime::utc_now();
    let mut parent = PersistedAgentSession::new("root", "1", "1", 1, scope(), now.to_rfc3339());
    parent.surface = desk_diagnose_core::session::AgentSessionSurface::AiAgent;
    parent.begin_focus_epoch(1, Vec::new()).unwrap();
    parent.input_revision = 1;
    parent
        .bind_agent_request_targets(vec![parent.device_id.clone()])
        .unwrap();
    let owner = desk_diagnose_core::model_message_labels::model_bound_user_message(
        "source-message".into(),
        "Investigate these independent symptoms".into(),
        destination(),
    )
    .unwrap();
    parent.conversation.push(owner.clone());
    parent
        .begin_turn(
            "parent-turn",
            Some("parent-request".into()),
            Some("browser".into()),
            1,
            scope(),
            now.to_rfc3339(),
        )
        .unwrap();
    let txn = crate::db::begin_write(&db, session_row::Entity)
        .await
        .unwrap();
    initialize_input_group_on(
        &txn,
        &mut parent,
        owner,
        None,
        None,
        now.timestamp_millis(),
        Default::default(),
    )
    .await
    .unwrap();
    session_row::ActiveModel {
        conversation_id: Set(parent.conversation_id.clone()),
        actor_id: Set(parent.actor_id.clone()),
        device_id: Set(parent.device_id.clone()),
        conversation_schema_version: Set(Some(i32::from(
            desk_diagnose_core::session::CONVERSATION_SCHEMA_VERSION,
        ))),
        state_json: Set(parent.encode_json_for_storage().unwrap()),
        version: Set(parent.version),
        lease_token: Set(parent.lease_token as i64),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(&txn)
    .await
    .unwrap();
    txn.commit().await.unwrap();
    (db, parent)
}

async fn main_input_session() -> (
    DatabaseConnection,
    PersistedAgentSession,
    impl desk_diagnose_core::seam::SessionSeam,
) {
    let (db, root) = input_fixture().await;
    let store = crate::agent_session_store::SignalAgentSessionStore::new(db.clone());
    (db, root, store)
}

#[tokio::test]
async fn idle_children_are_filtered_in_sql_and_waiting_device_is_discovered() {
    let (db, _, _, mut root) = desk_diagnose_core::future::boxed(scheduled_root).await;
    let created = execute(
        &db,
        &mut root,
        "device-wait",
        desk_agent_protocol::tool_names::SUBAGENT_MANAGE,
        serde_json::json!({"operation":"create","name": "device-wait", "instructions": "Wait for device"}),
    )
    .await
    .unwrap();
    let child_row = subagent_row::Entity::find()
        .filter(subagent_row::Column::SubagentId.eq(created["subagent_id"].as_str().unwrap()))
        .one(&db)
        .await
        .unwrap()
        .unwrap();
    let store = SubAgentStore::new(db.clone());
    assert!(store.mailbox_candidates(0, 8).await.unwrap().0.is_empty());

    let mut child_session = tools::child_session_on(&db, &child_row).await.unwrap();
    child_session.subagent_wait = Some(desk_diagnose_core::subagent::wait::SubAgentWait {
        wait_id: "wait-dev-1".into(),
        tool_call_id: "call-dev-1".into(),
        result_message_id: "msg-dev-1".into(),
        target: desk_diagnose_core::subagent::wait::WaitTarget::Device {
            target_ref: "main".into(),
        },
    });
    session_row::Entity::update_many()
        .col_expr(
            session_row::Column::StateJson,
            sea_orm::sea_query::Expr::value(child_session.encode_json_for_storage().unwrap()),
        )
        .filter(session_row::Column::ConversationId.eq(&child_row.child_conversation_id))
        .exec(&db)
        .await
        .unwrap();
    let (candidates, _) = store.mailbox_candidates(0, 8).await.unwrap();
    assert_eq!(candidates.len(), 1);
    assert!(!candidates[0].has_input);
    assert!(candidates[0].waiting_device.is_some());
}

#[tokio::test]
async fn summary_projects_waiting_device_and_cancel_stops_only_when_no_tasks_remain() {
    let (db, mut root) = input_fixture().await;
    let store = SubAgentStore::new(db.clone());
    let created = execute(
        &db,
        &mut root,
        "create-agent",
        desk_agent_protocol::tool_names::SUBAGENT_MANAGE,
        serde_json::json!({"operation":"create","name":"ops","instructions":"check"}),
    )
    .await
    .unwrap();
    let subagent_id = created["subagent_id"].as_str().unwrap().to_owned();
    let t1 = execute(
        &db,
        &mut root,
        "assign-1",
        desk_agent_protocol::tool_names::SUBAGENT_MANAGE_TASK,
        serde_json::json!({
            "operation": "assign",
            "subagent_id": subagent_id,
            "title": "Task 1",
            "details": "d1",
            "acceptance_criteria": []
        }),
    )
    .await
    .unwrap();
    let t2 = execute(
        &db,
        &mut root,
        "assign-2",
        desk_agent_protocol::tool_names::SUBAGENT_MANAGE_TASK,
        serde_json::json!({
            "operation": "assign",
            "subagent_id": subagent_id,
            "title": "Task 2",
            "details": "d2",
            "acceptance_criteria": []
        }),
    )
    .await
    .unwrap();
    let row = subagent_row::Entity::find()
        .filter(subagent_row::Column::SubagentId.eq(&subagent_id))
        .one(&db)
        .await
        .unwrap()
        .unwrap();
    let mut child = tools::child_session_on(&db, &row).await.unwrap();
    let now = desk_agent_data_store::datetime::utc_now();
    // First set a public device wait through the real projection writer.
    child.subagent_wait = Some(desk_diagnose_core::subagent::wait::SubAgentWait {
        wait_id: "w-dev-public".into(),
        tool_call_id: "c-dev-public".into(),
        result_message_id: "m-dev-public".into(),
        target: desk_diagnose_core::subagent::wait::WaitTarget::Device {
            target_ref: "dev-public".into(),
        },
    });
    let txn = crate::db::begin_write(&db, session_row::Entity)
        .await
        .unwrap();
    child.version = session::write_child_session_on(&txn, &child, now)
        .await
        .unwrap();
    txn.commit().await.unwrap();
    let waiting = snapshot::summary_on(&db, &row).await.unwrap();
    assert_eq!(waiting.waiting_device_ref.as_deref(), Some("dev-public"));
    let listed_waiting = execute(
        &db,
        &mut root,
        "list-agents-waiting",
        desk_agent_protocol::tool_names::SUBAGENT_LIST,
        serde_json::json!({"target":"agents"}),
    )
    .await
    .unwrap();
    assert_eq!(
        listed_waiting["subagents"][0]["waiting_device_ref"],
        serde_json::json!("dev-public")
    );
    assert!(listed_waiting["subagents"][0].get("instructions").is_none());

    // Now overwrite with an unmatched numeric device id via the real writer.
    child.subagent_wait = Some(desk_diagnose_core::subagent::wait::SubAgentWait {
        wait_id: "w-dev".into(),
        tool_call_id: "c-dev".into(),
        result_message_id: "m-dev".into(),
        target: desk_diagnose_core::subagent::wait::WaitTarget::Device {
            target_ref: "99999".into(),
        },
    });
    let txn = crate::db::begin_write(&db, session_row::Entity)
        .await
        .unwrap();
    child.version = session::write_child_session_on(&txn, &child, now)
        .await
        .unwrap();
    txn.commit().await.unwrap();
    let summary = snapshot::summary_on(&db, &row).await.unwrap();
    assert!(!summary.active_turn);
    assert_eq!(summary.waiting_device_ref, None);
    let listed = execute(
        &db,
        &mut root,
        "list-agents",
        desk_agent_protocol::tool_names::SUBAGENT_LIST,
        serde_json::json!({"target":"agents"}),
    )
    .await
    .unwrap();
    assert_eq!(
        listed["subagents"][0]["active_turn"],
        serde_json::json!(false)
    );
    assert_eq!(
        listed["subagents"][0]["waiting_device_ref"],
        serde_json::json!(null)
    );

    let first = store
        .cancel_task_for_owner(
            &root.conversation_id,
            &root.actor_id,
            &root.device_id,
            &subagent_id,
            t1["task_id"].as_str().unwrap(),
            1,
        )
        .await
        .unwrap();
    assert!(!first.subagent_stopped);
    assert!(
        tools::child_session_on(&db, &row)
            .await
            .unwrap()
            .subagent_wait
            .is_some()
    );

    let second = execute(
        &db,
        &mut root,
        "cancel-2",
        desk_agent_protocol::tool_names::SUBAGENT_MANAGE_TASK,
        serde_json::json!({
            "operation": "cancel",
            "task_id": t2["task_id"].as_str().unwrap(),
            "expected_revision": 1
        }),
    )
    .await
    .unwrap();
    assert_eq!(second["subagent_stopped"], serde_json::json!(true));
    assert!(
        tools::child_session_on(&db, &row)
            .await
            .unwrap()
            .subagent_wait
            .is_none()
    );

    let mut attention = Vec::new();
    owner_attention::augment_owner_attention_on(&db, &root.actor_id, None, &mut attention)
        .await
        .unwrap();
    assert_eq!(attention.len(), 1);
    let after_one = store
        .mark_read_for_owner(
            &root.conversation_id,
            &root.actor_id,
            &root.device_id,
            &subagent_id,
            &[t1["task_id"].as_str().unwrap().to_owned()],
        )
        .await
        .unwrap();
    assert_eq!(after_one.unread_tasks, 1);
    attention.clear();
    owner_attention::augment_owner_attention_on(&db, &root.actor_id, None, &mut attention)
        .await
        .unwrap();
    assert_eq!(attention.len(), 1);
    let after_all = store
        .mark_read_for_owner(
            &root.conversation_id,
            &root.actor_id,
            &root.device_id,
            &subagent_id,
            &[t2["task_id"].as_str().unwrap().to_owned()],
        )
        .await
        .unwrap();
    assert_eq!(after_all.unread_tasks, 0);
    attention.clear();
    owner_attention::augment_owner_attention_on(&db, &root.actor_id, None, &mut attention)
        .await
        .unwrap();
    assert!(attention.is_empty());
}

include!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../signal-facade/tests/fixtures/subagent_acknowledgement.rs"
));

#[tokio::test]
async fn snapshot_and_list_avoid_state_json_decode_and_support_64_agents() {
    let (db, mut root) = input_fixture().await;
    // Empty list fast path.
    assert!(snapshot_on(&db, &root).await.unwrap().subagents.is_empty());
    let empty_list = execute(
        &db,
        &mut root,
        "list-empty",
        desk_agent_protocol::tool_names::SUBAGENT_LIST,
        serde_json::json!({"target":"agents"}),
    )
    .await
    .unwrap();
    assert_eq!(empty_list, serde_json::json!({"subagents": []}));

    // Default limit is 16; 17th is refused.
    let mut created_ids = Vec::new();
    for i in 0..16 {
        let res = execute(
            &db,
            &mut root,
            &format!("create-default-{i}"),
            desk_agent_protocol::tool_names::SUBAGENT_MANAGE,
            serde_json::json!({
                "operation":"create",
                "name": format!("agent-{i}"),
                "instructions": format!("Full instructions {i}")
            }),
        )
        .await
        .unwrap();
        assert_eq!(res["instructions"], format!("Full instructions {i}"));
        created_ids.push(res["subagent_id"].as_str().unwrap().to_owned());
    }
    let refused_17 = execute(
        &db,
        &mut root,
        "create-default-16",
        desk_agent_protocol::tool_names::SUBAGENT_MANAGE,
        serde_json::json!({"operation":"create","name":"agent-16","instructions":"overflow"}),
    )
    .await;
    assert!(refused_17.is_err());

    // Raise policy to 64 and fill up to 64; 65th is refused.
    let policy = crate::subagent_policy::read(&db).await.unwrap();
    let mut limits = policy.limits;
    limits.max_subagents_per_root = 64;
    crate::subagent_policy::update(
        &db,
        &desk_agent_protocol::ai_agent::subagent_policy::UpdateSubAgentPolicy {
            expected_revision: policy.revision,
            limits,
        },
    )
    .await
    .unwrap();
    for i in 16..64 {
        let res = execute(
            &db,
            &mut root,
            &format!("create-max-{i}"),
            desk_agent_protocol::tool_names::SUBAGENT_MANAGE,
            serde_json::json!({
                "operation":"create",
                "name": format!("agent-{i}"),
                "instructions": format!("Full instructions {i}")
            }),
        )
        .await
        .unwrap();
        created_ids.push(res["subagent_id"].as_str().unwrap().to_owned());
    }
    let refused_65 = execute(
        &db,
        &mut root,
        "create-max-64",
        desk_agent_protocol::tool_names::SUBAGENT_MANAGE,
        serde_json::json!({"operation":"create","name":"agent-64","instructions":"overflow"}),
    )
    .await;
    assert!(refused_65.is_err());

    // Corrupt every child session's state_json to prove neither snapshot_on nor
    // subagent_list(target="agents") decodes state_json.
    let first_row = subagent_row::Entity::find()
        .filter(subagent_row::Column::SubagentId.eq(&created_ids[0]))
        .one(&db)
        .await
        .unwrap()
        .unwrap();
    session_row::Entity::update_many()
        .col_expr(
            session_row::Column::StateJson,
            sea_orm::sea_query::Expr::value("{corrupted"),
        )
        .filter(session_row::Column::ActorId.eq(&root.actor_id))
        .filter(session_row::Column::ConversationId.ne(&root.conversation_id))
        .exec(&db)
        .await
        .unwrap();

    let snap = snapshot_on(&db, &root).await.unwrap();
    assert_eq!(snap.subagents.len(), 64);

    let listed = execute(
        &db,
        &mut root,
        "list-all-64",
        desk_agent_protocol::tool_names::SUBAGENT_LIST,
        serde_json::json!({"target":"agents"}),
    )
    .await
    .unwrap();
    let arr = listed["subagents"].as_array().unwrap();
    assert_eq!(arr.len(), 64);
    for item in arr {
        assert!(item.get("instructions").is_none());
        assert!(item.get("waiting_for_owner").is_some());
    }

    // Single lookup returns {"subagents":[<with full instructions>]}.
    let single = execute(
        &db,
        &mut root,
        "list-single",
        desk_agent_protocol::tool_names::SUBAGENT_LIST,
        serde_json::json!({"target":"agents","subagent_id": created_ids[0]}),
    )
    .await
    .unwrap();
    let single_arr = single["subagents"].as_array().unwrap();
    assert_eq!(single_arr.len(), 1);
    assert_eq!(single_arr[0]["instructions"], "Full instructions 0");

    // Deleted, cross-root and ephemeral fork ids are rejected by single lookup.
    subagent_row::Entity::update_many()
        .col_expr(
            subagent_row::Column::EphemeralFork,
            sea_orm::sea_query::Expr::value(true),
        )
        .filter(subagent_row::Column::SubagentId.eq(&created_ids[1]))
        .exec(&db)
        .await
        .unwrap();
    subagent_row::Entity::update_many()
        .col_expr(
            subagent_row::Column::DeletedAtMs,
            sea_orm::sea_query::Expr::value(Some(1_i64)),
        )
        .filter(subagent_row::Column::SubagentId.eq(&created_ids[2]))
        .exec(&db)
        .await
        .unwrap();
    subagent_row::Entity::update_many()
        .col_expr(
            subagent_row::Column::RootConversationId,
            sea_orm::sea_query::Expr::value("other-root"),
        )
        .filter(subagent_row::Column::SubagentId.eq(&created_ids[3]))
        .exec(&db)
        .await
        .unwrap();
    for (label, id) in [
        ("list-fork", created_ids[1].as_str()),
        ("list-deleted", created_ids[2].as_str()),
        ("list-cross-root", created_ids[3].as_str()),
        ("list-missing", "nonexistent"),
    ] {
        assert!(
            execute(
                &db,
                &mut root,
                label,
                desk_agent_protocol::tool_names::SUBAGENT_LIST,
                serde_json::json!({"target":"agents","subagent_id": id}),
            )
            .await
            .is_err(),
            "{label} should reject {id}"
        );
    }

    // Missing child session projection fails closed.
    session_row::Entity::delete_many()
        .filter(session_row::Column::ConversationId.eq(&first_row.child_conversation_id))
        .exec(&db)
        .await
        .unwrap();
    assert!(snapshot_on(&db, &root).await.is_err());
}

#[tokio::test]
async fn approval_scan_finds_all_pending_subagents_past_historical_forks() {
    use sea_orm::ActiveModelTrait;
    let (db, root) = input_fixture().await;
    let now_ms = jiff::Timestamp::now().as_millisecond() as u64;
    let now = desk_agent_data_store::datetime::utc_now();
    // Raise policy to 64.
    let policy = crate::subagent_policy::read(&db).await.unwrap();
    let mut limits = policy.limits;
    limits.max_subagents_per_root = 64;
    crate::subagent_policy::update(
        &db,
        &desk_agent_protocol::ai_agent::subagent_policy::UpdateSubAgentPolicy {
            expected_revision: policy.revision,
            limits,
        },
    )
    .await
    .unwrap();
    // Enable an active approval delegation for root.
    let delegation = desk_diagnose_core::approval_delegation::ApprovalDelegation::new_usage_only(
        "del-scale".into(),
        root.conversation_id.clone(),
        root.actor_id.clone(),
        root.device_id.clone(),
        "owner-switch".into(),
        now_ms,
    )
    .unwrap();
    crate::entity::agent_approval_delegation::ActiveModel {
        delegation_id: Set(delegation.delegation_id.clone()),
        conversation_id: Set(root.conversation_id.clone()),
        actor_id: Set(root.actor_id.clone()),
        device_id: Set(root.device_id.clone()),
        state_json: Set(serde_json::to_string(&delegation).unwrap()),
        version: Set(delegation.ledger_version as i64),
        status: Set("active".into()),
        created_at: Set(now_ms as i64),
        updated_at: Set(now_ms as i64),
        ..Default::default()
    }
    .insert(&db)
    .await
    .unwrap();

    // Seed 4 historical ended forks (1 still holding a pending approval), 64 persistent
    // subagents (last one holding a pending approval), and 2 active forks (last one pending).
    let label = desk_diagnose_core::model_message_labels::model_bound_user_message(
        "m".into(),
        "q".into(),
        destination(),
    )
    .unwrap()
    .data_envelope
    .unwrap();
    let seed_child = async |id: &str, fork: bool, ended_seq: i64, pending: bool| {
        let child_conv = format!("child-{id}");
        subagent_row::ActiveModel {
            subagent_id: Set(id.into()),
            actor_id: Set(root.actor_id.clone()),
            device_id: Set(root.device_id.clone()),
            root_conversation_id: Set(root.conversation_id.clone()),
            child_conversation_id: Set(child_conv.clone()),
            origin_key: Set(format!("origin-{id}")),
            ephemeral_fork: Set(fork),
            name: Set(id.into()),
            instructions: Set("x".into()),
            creation_label_json: Set(serde_json::to_string(&label).unwrap()),
            device_refs_json: Set(None),
            activation: Set(0),
            activation_model_calls: Set(100),
            activation_tool_calls: Set(100),
            model_calls_used: Set(0),
            tool_calls_used: Set(0),
            ended_seq: Set(ended_seq),
            deleted_at_ms: Set(None),
            version: Set(1),
            created_at: Set(now_ms as i64),
            updated_at: Set(now_ms as i64),
            ..Default::default()
        }
        .insert(&db)
        .await
        .unwrap();
        let identity = desk_diagnose_core::subagent::SubAgentIdentity::of_root(id, &root).unwrap();
        let mut child = PersistedAgentSession::new_subagent(
            &child_conv,
            &root,
            identity,
            root.admitted_agent_request_targets().unwrap_or_default(),
            now.to_rfc3339(),
        )
        .unwrap();
        child.input_revision = 1;
        if pending {
            child
                .permission_requests
                .push(desk_diagnose_core::dynamic_run::PermissionRequest {
                    schema_version:
                        desk_diagnose_core::dynamic_run::PERMISSION_REQUEST_SCHEMA_VERSION,
                    request_id: format!("perm-{id}"),
                    input_revision: 1,
                    state: desk_diagnose_core::dynamic_run::PermissionRequestState::Pending,
                    items: vec![desk_diagnose_core::dynamic_run::GrantRequestItem {
                        item_id: format!("item-{id}"),
                        provider_id: "desktop.session".into(),
                        tool_name: "desktop_inspect_session".into(),
                        expected_effect:
                            desk_agent_protocol::capability_provider::CapabilityEffect::ReadDevice,
                        resource_scope: vec!["target:current_device".into()],
                        operation_scope: vec!["observe".into()],
                        export_destinations: vec![],
                        canonical_input_json: None,
                        canonical_input_digest_sha256: None,
                        command_confirmation: None,
                        selected_device_target: Some(
                            desk_diagnose_core::request_devices::SelectedDeviceTarget {
                                device_id: root.device_id.clone(),
                                target_ref: root.device_id.clone(),
                                connection_id: "host".into(),
                                readiness_revision: 1,
                            },
                        ),
                        launch_confirmation: None,
                        skill_materialize_confirmation: None,
                        suggested_max_uses: 2,
                        reason: "Inspect session".into(),
                    }],
                    created_at: now.to_rfc3339(),
                    input_source: None,
                    group: None,
                });
        }
        let encoded = child.encode_json_for_storage().unwrap();
        assert!(PersistedAgentSession::decode_boxed_json(&encoded).is_ok());
        let proj = crate::agent_session_store::AgentSessionProjection::from_session(&child);
        let mut active = session_row::ActiveModel {
            conversation_id: Set(child_conv),
            actor_id: Set(root.actor_id.clone()),
            device_id: Set(root.device_id.clone()),
            conversation_schema_version: Set(Some(i32::from(
                desk_diagnose_core::session::CONVERSATION_SCHEMA_VERSION,
            ))),
            state_json: Set(encoded),
            version: Set(1),
            lease_token: Set(0),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        };
        crate::agent_session_store::apply_projection_to_active(&mut active, &proj);
        active.insert(&db).await.unwrap();
    };
    for i in 0..4 {
        seed_child(&format!("ended-fork-{i}"), true, 1, i == 3).await;
    }
    for i in 0..64 {
        seed_child(&format!("persist-{i}"), false, 0, i == 63).await;
    }
    for i in 0..2 {
        seed_child(&format!("active-fork-{i}"), true, 0, i == 1).await;
    }
    // Verify pending_permission_reviews itself returns all 3 pending children past
    // the historical ended forks, 64 persistent subagents, and 2 active forks.
    let (reviews, _) = crate::agent_approval_store::pending_permission_reviews(&db, 0, 64, now_ms)
        .await
        .unwrap();
    let review_convs: std::collections::BTreeSet<String> = reviews
        .into_iter()
        .map(|item| item.conversation_id)
        .collect();
    assert_eq!(
        review_convs,
        std::collections::BTreeSet::from([
            "child-ended-fork-3".to_string(),
            "child-persist-63".to_string(),
            "child-active-fork-1".to_string(),
        ])
    );
}
