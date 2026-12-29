use super::*;
use crate::entity;
use desk_diagnose_core::subagent::policy;
use sea_orm::{Database, DatabaseConnection, Schema};

async fn db() -> DatabaseConnection {
    let db = Database::connect("sqlite::memory:").await.unwrap();
    entity::register_schema(sea_orm::SchemaBuilder::new(Schema::new(
        db.get_database_backend(),
    )))
    .sync(&db)
    .await
    .unwrap();
    db
}

fn label() -> DataEnvelope {
    desk_diagnose_core::model_message_labels::model_bound_user_message(
        "issuing".into(),
        "Check the disks".into(),
        desk_agent_protocol::data_lineage::DestinationIdentity::Model {
            connection_id: "gateway".into(),
            connection_revision: 1,
            model_id: "model".into(),
            profile_revision: 1,
        },
    )
    .unwrap()
    .data_envelope
    .unwrap()
}

async fn create(
    db: &DatabaseConnection,
    id: &str,
) -> Result<(subagent_row::Model, bool), AgentStoreError> {
    create_at(db, "root", "", id).await
}

async fn create_at(
    db: &DatabaseConnection,
    root: &str,
    device: &str,
    id: &str,
) -> Result<(subagent_row::Model, bool), AgentStoreError> {
    let label = label();
    create_on(
        db,
        NewSubAgent {
            subagent_id: id,
            child_conversation_id: &format!("child-{id}"),
            root_conversation_id: root,
            actor_id: "1",
            device_id: device,
            origin_key: &format!("create:{id}"),
            name: "Disk checker",
            instructions: "Check disks",
            devices: None,
            creation_label: &label,
            limits: policy::initial().limits,
            now_ms: 1,
        },
    )
    .await
}

fn assign(title: &str) -> AssignRequest {
    AssignRequest {
        subagent_id: String::new(),
        title: title.into(),
        details: String::new(),
        acceptance_criteria: vec![],
    }
}

async fn pending(db: &DatabaseConnection, direction: MailboxDirection, owner: &str) -> Vec<String> {
    pending_on(db, direction, owner, 100)
        .await
        .unwrap()
        .into_iter()
        .map(|row| row.kind)
        .collect()
}

async fn wake_notice(db: &DatabaseConnection, root: &str, id: &str) -> subagent_row::Model {
    let (child, _) = create_at(db, root, "device", id).await.unwrap();
    send_message_on(
        db,
        &child,
        MailboxDirection::ToMain,
        &format!("update:{id}"),
        None,
        "Ready",
        &label(),
        None,
        2,
    )
    .await
    .unwrap();
    child
}

#[tokio::test]
async fn wake_pages_reach_blocked_roots_after_wrap_and_ignore_new_entries_in_flight() {
    let db = db().await;
    for i in 0..33 {
        wake_notice(&db, &format!("root-{i:02}"), &format!("agent-{i}")).await;
    }
    wake_notice(&db, "root-01", "sibling").await;
    wake_notice(&db, "schedule-run-excluded", "scheduled").await;
    let mut cursor = wake::WakeCursor::default();
    let first = cursor.next_page(&db, 32).await.unwrap();
    assert_eq!(first.len(), 32);
    assert_eq!(first[0].root_conversation_id, "root-00");
    assert_eq!(first[31].root_conversation_id, "root-31");
    // None of the first page could claim. New roots on either side of the
    // cursor must wait for the next sweep, including those sorting later.
    wake_notice(&db, "root-99", "late").await;
    wake_notice(&db, "root-00-new", "early").await;
    let [ready]: [_; 1] = cursor.next_page(&db, 32).await.unwrap().try_into().unwrap();
    assert_eq!(ready.root_conversation_id, "root-32");
    assert_eq!(ready.actor_id, "1");
    assert_eq!(ready.device_id, "device");
    let messages = pending_on(&db, MailboxDirection::ToMain, "root-32", 2)
        .await
        .unwrap();
    consume_on(&db, &messages, "wake", 3).await.unwrap();
    let wrapped = cursor.next_page(&db, 32).await.unwrap();
    assert_eq!(wrapped[0].root_conversation_id, "root-00");
    assert_eq!(wrapped[1].root_conversation_id, "root-00-new");
    let tail = cursor.next_page(&db, 32).await.unwrap();
    assert_eq!(tail.len(), 2);
    assert_eq!(tail[0].root_conversation_id, "root-31");
    assert_eq!(tail[1].root_conversation_id, "root-99");
}

#[tokio::test]
async fn wake_pages_advance_past_a_root_without_an_identity() {
    let db = db().await;
    let missing = wake_notice(&db, "a", "missing").await;
    wake_notice(&db, "b", "live").await;
    subagent_row::Entity::delete_by_id(missing.id)
        .exec(&db)
        .await
        .unwrap();
    let mut cursor = wake::WakeCursor::default();
    assert!(cursor.next_page(&db, 1).await.unwrap().is_empty());
    assert_eq!(
        cursor.next_page(&db, 1).await.unwrap()[0].root_conversation_id,
        "b"
    );
}

#[tokio::test]
async fn creation_replays_and_is_bounded_per_main_conversation() {
    let db = db().await;
    let default_cap = desk_diagnose_core::subagent::policy::DEFAULT_SUBAGENTS_PER_ROOT;
    let (first, created) = create(&db, "a-0").await.unwrap();
    assert!(created);
    let (replayed, created) = create(&db, "a-0").await.unwrap();
    assert!(!created);
    assert_eq!(replayed, first);
    for i in 1..default_cap {
        create(&db, &format!("a-{i}")).await.unwrap();
    }
    // The default policy bounds subagents per main conversation.
    assert!(matches!(
        create(&db, "overflow").await,
        Err(AgentStoreError::Invalid(CAPACITY))
    ));
    // Deleting one frees its place.
    delete_on(&db, &first, 2).await.unwrap();
    assert!(create(&db, "overflow").await.unwrap().1);
    assert_eq!(
        live_on(&db, "root", "1").await.unwrap().len(),
        default_cap as usize
    );
    assert!(matches!(
        find_on(&db, "root", "1", "a-0").await,
        Err(AgentStoreError::Invalid(UNKNOWN_SUBAGENT))
    ));
}

#[tokio::test]
async fn tasks_flow_through_the_mailbox_to_each_side() {
    let db = db().await;
    let (subagent, _) = create(&db, "a").await.unwrap();
    let task = assign_on(
        &db,
        &subagent,
        "t1",
        "group",
        "assign:1",
        &assign("Check /var"),
        &label(),
        None,
        1,
    )
    .await
    .unwrap();
    // A replay of the same call assigns nothing new.
    assert_eq!(
        assign_on(
            &db,
            &subagent,
            "t2",
            "group",
            "assign:1",
            &assign("Check /var"),
            &label(),
            None,
            1
        )
        .await
        .unwrap(),
        task
    );
    assert_eq!(
        pending(&db, MailboxDirection::ToSubAgent, "a").await,
        ["task_assigned"]
    );
    // The subagent starts and finishes the task; each change reaches main.
    let (task, subagent) = change_task_on(
        &db,
        &subagent,
        &task,
        TaskChange {
            expected_revision: 1,
            state: SubAgentTaskState::InProgress,
            result: None,
            by: TaskActor::Subagent,
        },
        &label(),
        2,
    )
    .await
    .unwrap();
    let result = SubAgentTaskResult {
        summary: "/var/log uses 80%".into(),
        evidence_refs: vec![],
    };
    // A stale revision is rejected.
    assert!(matches!(
        change_task_on(
            &db,
            &subagent,
            &task,
            TaskChange {
                expected_revision: 1,
                state: SubAgentTaskState::Done,
                result: Some(&result),
                by: TaskActor::Subagent,
            },
            &label(),
            3,
        )
        .await,
        Err(AgentStoreError::Invalid(REVISION_CONFLICT))
    ));
    let (done, subagent) = change_task_on(
        &db,
        &subagent,
        &task,
        TaskChange {
            expected_revision: 2,
            state: SubAgentTaskState::Done,
            result: Some(&result),
            by: TaskActor::Subagent,
        },
        &label(),
        3,
    )
    .await
    .unwrap();
    assert_eq!(done.ended_seq, Some(1));
    assert_eq!(subagent.ended_seq, 1);
    assert_eq!(task_view(&done).unwrap().result, Some(result.clone()));
    assert_eq!(
        pending(&db, MailboxDirection::ToMain, "root").await,
        ["task_state_changed", "task_state_changed"]
    );
    // An ended task cannot change again, not even by the main agent.
    assert!(matches!(
        change_task_on(
            &db,
            &subagent,
            &done,
            TaskChange {
                expected_revision: 3,
                state: SubAgentTaskState::Cancelled,
                result: None,
                by: TaskActor::MainAgent,
            },
            &label(),
            4,
        )
        .await,
        Err(AgentStoreError::Invalid(TASK_ENDED))
    ));
    // The owner marks specific ended tasks read.
    assert_eq!(unread_count_on(&db, &subagent).await.unwrap(), 1);
    assert!(
        mark_read_on(&db, &subagent, &["t1".into()], 10)
            .await
            .unwrap()
    );
    assert_eq!(unread_count_on(&db, &subagent).await.unwrap(), 0);
    // Repeated mark_read keeps the original timestamp and reports no change.
    assert!(
        !mark_read_on(&db, &subagent, &["t1".into(), "t1".into()], 99)
            .await
            .unwrap()
    );
    assert!(!mark_read_on(&db, &subagent, &[], 99).await.unwrap());
    assert!(
        mark_read_on(&db, &subagent, &["bad id!".into()], 99)
            .await
            .is_err()
    );
    assert_eq!(
        task_on(&db, "a", "t1").await.unwrap().owner_read_at_ms,
        Some(10)
    );
}

#[tokio::test]
async fn a_cancellation_reaches_the_subagent_and_the_main_agent_unless_it_cancelled() {
    let db = db().await;
    let (subagent, _) = create(&db, "a").await.unwrap();
    let by_main = assign_on(
        &db,
        &subagent,
        "t1",
        "group",
        "assign:1",
        &assign("One"),
        &label(),
        None,
        1,
    )
    .await
    .unwrap();
    let by_owner = assign_on(
        &db,
        &subagent,
        "t2",
        "group",
        "assign:2",
        &assign("Two"),
        &label(),
        None,
        1,
    )
    .await
    .unwrap();
    let (_, subagent) = change_task_on(
        &db,
        &subagent,
        &by_main,
        TaskChange {
            expected_revision: 1,
            state: SubAgentTaskState::Cancelled,
            result: None,
            by: TaskActor::MainAgent,
        },
        &label(),
        2,
    )
    .await
    .unwrap();
    assert!(
        pending(&db, MailboxDirection::ToMain, "root")
            .await
            .is_empty()
    );
    change_task_on(
        &db,
        &subagent,
        &by_owner,
        TaskChange {
            expected_revision: 1,
            state: SubAgentTaskState::Cancelled,
            result: None,
            by: TaskActor::Owner,
        },
        &label(),
        3,
    )
    .await
    .unwrap();
    assert_eq!(
        pending(&db, MailboxDirection::ToSubAgent, "a").await,
        [
            "task_assigned",
            "task_assigned",
            "task_cancelled",
            "task_cancelled"
        ]
    );
    assert_eq!(
        pending(&db, MailboxDirection::ToMain, "root").await,
        ["task_state_changed"]
    );
    // A main agent cannot record a subagent's progress.
    let other = assign_on(
        &db,
        &subagent,
        "t3",
        "group",
        "assign:3",
        &assign("Three"),
        &label(),
        None,
        1,
    )
    .await
    .unwrap();
    let subagent = find_on(&db, "root", "1", "a").await.unwrap();
    assert!(
        change_task_on(
            &db,
            &subagent,
            &other,
            TaskChange {
                expected_revision: 1,
                state: SubAgentTaskState::Done,
                result: None,
                by: TaskActor::MainAgent,
            },
            &label(),
            4,
        )
        .await
        .is_err()
    );
}

#[tokio::test]
async fn a_source_end_cancels_only_its_own_group_and_claims_consume_once() {
    let db = db().await;
    let (subagent, _) = create(&db, "a").await.unwrap();
    assign_on(
        &db,
        &subagent,
        "goal-task",
        "goal-group",
        "assign:1",
        &assign("Goal"),
        &label(),
        None,
        1,
    )
    .await
    .unwrap();
    assign_on(
        &db,
        &subagent,
        "chat-task",
        "chat-group",
        "assign:2",
        &assign("Chat"),
        &label(),
        None,
        1,
    )
    .await
    .unwrap();
    let groups = ["goal-group".to_string()];
    assert!(
        group_tasks_unfinished_on(&db, "root", &groups)
            .await
            .unwrap()
    );
    let affected = subagents_with_group_tasks_on(&db, "root", &groups)
        .await
        .unwrap();
    assert_eq!(affected.len(), 1);
    let (cancelled, _) =
        cancel_unfinished_on(&db, &affected[0], Some(&groups), TaskActor::SourceEnded, 2)
            .await
            .unwrap();
    assert_eq!(cancelled, 1);
    assert!(
        !group_tasks_unfinished_on(&db, "root", &groups)
            .await
            .unwrap()
    );
    assert_eq!(
        task_on(&db, "a", "chat-task").await.unwrap().state,
        SubAgentTaskState::Todo.as_str()
    );
    // Claiming marks entries consumed exactly once.
    let rows = pending_on(&db, MailboxDirection::ToSubAgent, "a", 100)
        .await
        .unwrap();
    let entries = claimed_entries_on(&db, &rows).await.unwrap();
    assert_eq!(entries[0].subagent_name, "Disk checker");
    consume_on(&db, &rows, "turn-1", 3).await.unwrap();
    assert!(consume_on(&db, &rows, "turn-2", 4).await.is_err());
    assert!(
        pending(&db, MailboxDirection::ToSubAgent, "a")
            .await
            .is_empty()
    );
}

#[tokio::test]
async fn an_activation_renews_the_quota_and_a_stale_activation_cannot_charge() {
    let db = db().await;
    let (subagent, _) = create(&db, "a").await.unwrap();
    let mut limits = policy::initial().limits;
    limits.activation_model_calls = 1;
    let active = begin_activation_on(&db, &subagent, limits, 2)
        .await
        .unwrap();
    let call = Usage {
        model_calls: 1,
        tool_calls: 0,
        tokens: 100,
    };
    assert_eq!(charge_on(&db, "a", 1, call).await.unwrap(), Ok(()));
    assert_eq!(
        charge_on(&db, "a", 1, call).await.unwrap(),
        Err(BudgetDimension::ModelCalls)
    );
    let renewed = begin_activation_on(&db, &active, limits, 3).await.unwrap();
    assert_eq!(renewed.activation, 2);
    assert!(charge_on(&db, "a", 1, call).await.is_err());
    assert_eq!(charge_on(&db, "a", 2, call).await.unwrap(), Ok(()));
}

#[tokio::test]
async fn deletion_cancels_tasks_voids_input_and_tells_the_main_agent() {
    let db = db().await;
    let (subagent, _) = create(&db, "a").await.unwrap();
    assign_on(
        &db,
        &subagent,
        "t1",
        "group",
        "assign:1",
        &assign("One"),
        &label(),
        None,
        1,
    )
    .await
    .unwrap();
    let subagent = find_on(&db, "root", "1", "a").await.unwrap();
    let deleted = delete_on(&db, &subagent, 2).await.unwrap();
    assert!(deleted.deleted_at_ms.is_some());
    assert!(
        pending(&db, MailboxDirection::ToSubAgent, "a")
            .await
            .is_empty()
    );
    assert_eq!(
        pending(&db, MailboxDirection::ToMain, "root").await,
        ["task_state_changed", "deleted"]
    );
    assert_eq!(
        task_on(&db, "a", "t1").await.unwrap().state,
        SubAgentTaskState::Cancelled.as_str()
    );
    // Messages and tasks to a deleted subagent are refused.
    assert!(
        send_message_on(
            &db,
            &deleted,
            MailboxDirection::ToSubAgent,
            "message:1",
            None,
            "Hello",
            &label(),
            None,
            3
        )
        .await
        .is_err()
    );
    purge_on(&db, "a").await.unwrap();
    assert!(by_child_on(&db, "child-a").await.unwrap().is_none());
}

#[test]
fn effective_targets_follow_the_main_conversation_or_a_subset() {
    use desk_diagnose_core::dynamic_run::AgentInputTarget;
    let main = [
        AgentInputTarget::fixed("mac".into()),
        AgentInputTarget::fixed("linux".into()),
    ];
    let mut row = subagent_row::Model {
        ephemeral_fork: false,
        id: 1,
        subagent_id: "a".into(),
        actor_id: "1".into(),
        device_id: String::new(),
        root_conversation_id: "root".into(),
        child_conversation_id: "child".into(),
        origin_key: "origin".into(),
        name: "n".into(),
        instructions: "i".into(),
        creation_label_json: "{}".into(),
        device_refs_json: None,
        activation: 0,
        activation_model_calls: 1,
        activation_tool_calls: 1,
        model_calls_used: 0,
        tool_calls_used: 0,
        ended_seq: 0,
        deleted_at_ms: None,
        version: 1,
        created_at: 0,
        updated_at: 0,
    };
    assert_eq!(effective_targets(&row, &main).unwrap(), main);
    row.device_refs_json = Some(r#"["linux","gone"]"#.into());
    assert_eq!(effective_targets(&row, &main).unwrap(), [main[1].clone()]);
    assert_eq!(
        resolve_device_refs(&["mac".into()], &main).unwrap(),
        ["mac"]
    );
    assert!(resolve_device_refs(&["gone".into()], &main).is_err());
}

#[tokio::test]
async fn explicit_forks_have_independent_slots_until_each_task_ends() {
    use desk_agent_protocol::ai_agent::{
        ExplicitSkillInvocation,
        skill::{SkillExecutionContext, SkillOrigin, SkillScope},
    };
    use desk_diagnose_core::{
        session::PersistedAgentSession,
        skills::{SkillCatalog, StoredSkillEntry},
        subagent::wait,
    };
    let db = db().await;
    create(&db, "a").await.unwrap();
    create(&db, "b").await.unwrap();
    let mut root = PersistedAgentSession::new(
        "root",
        "1",
        "",
        1,
        desk_agent_protocol::AgentScope {
            granted: vec![],
            expires_at: None,
            policy_name: None,
        },
        "2026-01-01T00:00:00Z",
    );
    root.delegation_group_id = Some("group".into());
    let label = label();
    let dispatch = || skill_fork::Dispatch {
        label: &label,
        limits: policy::initial().limits,
        read_context: None,
        now_ms: 10,
        call_id: None,
        result_id: "explicit",
    };
    let mut catalog = SkillCatalog::default();
    let mut invocations = Vec::new();
    for name in ["first", "second", "third"] {
        catalog.stored.push(StoredSkillEntry {
            skill_id: name.into(),
            scope: SkillScope::Platform,
            name: name.into(),
            description: name.into(),
            version: 1,
            origin: SkillOrigin::Imported,
            size_bytes: 10,
            resources: vec![],
            disable_model_invocation: false,
            user_invocable: true,
            argument_hint: None,
            when_to_use: None,
            execution_context: SkillExecutionContext::Fork,
        });
        invocations.push(ExplicitSkillInvocation {
            skill_ref: format!("platform/{name}"),
            arguments: None,
        });
    }
    root.current_turn_id = Some("first".into());
    root.skills
        .activate_explicit(1, &invocations[..2], &catalog)
        .unwrap();
    let children = skill_fork::dispatch_on(&db, &mut root, dispatch())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(children.len(), 2);
    assert_eq!(persistent_on(&db, "root", "1").await.unwrap().len(), 2);
    assert!(root.conversation.is_empty());
    let wait::WaitTarget::SkillFork {
        task_ids,
        explicit: true,
    } = &root.subagent_wait.as_ref().unwrap().target
    else {
        panic!("expected an explicit wait")
    };
    assert_eq!(
        unfinished_of_on(&db, "root", task_ids).await.unwrap().len(),
        2
    );
    let mut next = root.clone();
    next.current_turn_id = Some("next".into());
    next.skills
        .activate_explicit(2, &invocations[2..], &catalog)
        .unwrap();
    assert!(
        skill_fork::dispatch_on(&db, &mut next.clone(), dispatch())
            .await
            .unwrap()
            .is_none()
    );
    for (index, (row, _)) in children.iter().enumerate() {
        let (count, updated) = cancel_unfinished_on(&db, row, None, TaskActor::SourceEnded, 11)
            .await
            .unwrap();
        assert_eq!(count, 1);
        assert_eq!(updated.ended_seq, 1);
        assert!(
            pending(&db, MailboxDirection::ToSubAgent, &row.subagent_id)
                .await
                .is_empty()
        );
        assert_eq!(
            unfinished_of_on(&db, "root", task_ids).await.unwrap().len(),
            1 - index
        );
    }
    wait::resolve(&mut root, wait::WaitStatus::Ready).unwrap();
    assert!(root.conversation.is_empty());
    assert!(root.subagent_wait.is_none());
    assert_eq!(
        skill_fork::dispatch_on(&db, &mut next, dispatch())
            .await
            .unwrap()
            .unwrap()
            .len(),
        1
    );
}

#[tokio::test]
async fn named_wait_filters_before_both_mailbox_limits_and_preserves_unrelated_entries() {
    use desk_diagnose_core::{
        session::PersistedAgentSession,
        subagent::wait::{SubAgentWait, WaitTarget},
    };
    let db = db().await;
    let (agent, _) = create(&db, "child").await.unwrap();
    for task in ["selected", "other"] {
        assign_on(
            &db,
            &agent,
            task,
            "group",
            &format!("assign:{task}"),
            &assign(task),
            &label(),
            None,
            1,
        )
        .await
        .unwrap();
    }
    let mut root = PersistedAgentSession::new(
        "root",
        "1",
        "",
        1,
        desk_agent_protocol::AgentScope {
            granted: Vec::new(),
            expires_at: None,
            policy_name: None,
        },
        "2026-11-26T00:00:00Z",
    );
    let selected = vec!["selected".to_owned()];
    root.subagent_wait = Some(SubAgentWait {
        wait_id: "wait".into(),
        tool_call_id: "call".into(),
        result_message_id: "receipt".into(),
        target: WaitTarget::Updates {
            task_ids: selected.clone(),
        },
    });
    assert!(!updates_unavailable_on(&db, &root, &selected).await.unwrap());
    for n in 0..20 {
        send_message_on(
            &db,
            &agent,
            MailboxDirection::ToMain,
            &format!("other-{n}"),
            Some("other"),
            &"a".repeat(8192),
            &label(),
            None,
            2,
        )
        .await
        .unwrap();
    }
    assert!(main_page_on(&db, &root).await.unwrap().0.is_empty());
    assert!(
        updates_unavailable_on(&db, &root, &["ended".into()])
            .await
            .unwrap()
    );
    let matching = send_message_on(
        &db,
        &agent,
        MailboxDirection::ToMain,
        "matching",
        Some("selected"),
        "ready",
        &label(),
        None,
        3,
    )
    .await
    .unwrap();
    let question = send_message_on(
        &db,
        &agent,
        MailboxDirection::ToMain,
        "question",
        None,
        "need input",
        &label(),
        None,
        4,
    )
    .await
    .unwrap();
    assert!(
        !updates_unavailable_on(&db, &root, &["ended".into()])
            .await
            .unwrap()
    );
    let (rows, entries) = main_page_on(&db, &root).await.unwrap();
    assert_eq!(rows, [matching, question]);
    assert_eq!(entries.len(), 2);
    consume_on(&db, &rows, "turn", 5).await.unwrap();
    assert!(main_page_on(&db, &root).await.unwrap().0.is_empty());
    assert_eq!(
        pending(&db, MailboxDirection::ToMain, "root").await.len(),
        20
    );
    root.subagent_wait = None;
    let (page, entries) = main_page_on(&db, &root).await.unwrap();
    assert!(
        !entries.is_empty() && entries.len() < desk_diagnose_core::subagent::MAX_CLAIMED_ENTRIES
    );
    assert_eq!(entries.len(), page.len());
}

#[tokio::test]
async fn state_change_without_summary_clears_stale_result() {
    let db = db().await;
    let (subagent, _) = create(&db, "a").await.unwrap();
    let task = assign_on(
        &db,
        &subagent,
        "t1",
        "group",
        "origin",
        &assign("Check disk"),
        &label(),
        None,
        1,
    )
    .await
    .unwrap();
    let blocked = SubAgentTaskResult {
        summary: "Waiting for device".into(),
        evidence_refs: vec![],
    };
    let (task, subagent) = change_task_on(
        &db,
        &subagent,
        &task,
        TaskChange {
            expected_revision: 1,
            state: SubAgentTaskState::Blocked,
            result: Some(&blocked),
            by: TaskActor::Subagent,
        },
        &label(),
        2,
    )
    .await
    .unwrap();
    assert_eq!(task_view(&task).unwrap().result, Some(blocked.clone()));
    // Same state without a new summary preserves the current summary.
    let (task, subagent) = change_task_on(
        &db,
        &subagent,
        &task,
        TaskChange {
            expected_revision: 2,
            state: SubAgentTaskState::Blocked,
            result: None,
            by: TaskActor::Subagent,
        },
        &label(),
        3,
    )
    .await
    .unwrap();
    assert_eq!(task_view(&task).unwrap().result, Some(blocked));
    // Transitioning to a new state without a summary clears the old one.
    let (task, subagent) = change_task_on(
        &db,
        &subagent,
        &task,
        TaskChange {
            expected_revision: 3,
            state: SubAgentTaskState::InProgress,
            result: None,
            by: TaskActor::Subagent,
        },
        &label(),
        4,
    )
    .await
    .unwrap();
    assert_eq!(task_view(&task).unwrap().result, None);
    // Transitioning to cancelled without a summary also keeps no stale result.
    let (task, _) = change_task_on(
        &db,
        &subagent,
        &task,
        TaskChange {
            expected_revision: 4,
            state: SubAgentTaskState::Cancelled,
            result: None,
            by: TaskActor::Owner,
        },
        &label(),
        5,
    )
    .await
    .unwrap();
    assert_eq!(task_view(&task).unwrap().result, None);
}

#[tokio::test]
async fn mark_read_only_marks_listed_ended_tasks_of_the_subagent() {
    let db = db().await;
    let (a, _) = create(&db, "a").await.unwrap();
    let (b, _) = create(&db, "b").await.unwrap();
    let t_old = assign_on(
        &db,
        &a,
        "t_old",
        "group",
        "o1",
        &assign("Older"),
        &label(),
        None,
        1,
    )
    .await
    .unwrap();
    let t_new = assign_on(
        &db,
        &a,
        "t_new",
        "group",
        "o2",
        &assign("Newer"),
        &label(),
        None,
        2,
    )
    .await
    .unwrap();
    let t_open = assign_on(
        &db,
        &a,
        "t_open",
        "group",
        "o3",
        &assign("Open"),
        &label(),
        None,
        3,
    )
    .await
    .unwrap();
    let t_other = assign_on(
        &db,
        &b,
        "t_other",
        "group",
        "o4",
        &assign("Other"),
        &label(),
        None,
        4,
    )
    .await
    .unwrap();
    // Newer task ends first (seq 1); older task ends later (seq 2).
    let (t_new, a) = change_task_on(
        &db,
        &a,
        &t_new,
        TaskChange {
            expected_revision: 1,
            state: SubAgentTaskState::Cancelled,
            result: None,
            by: TaskActor::Owner,
        },
        &label(),
        5,
    )
    .await
    .unwrap();
    let (t_old, a) = change_task_on(
        &db,
        &a,
        &t_old,
        TaskChange {
            expected_revision: 1,
            state: SubAgentTaskState::Cancelled,
            result: None,
            by: TaskActor::Owner,
        },
        &label(),
        6,
    )
    .await
    .unwrap();
    let (t_other, b) = change_task_on(
        &db,
        &b,
        &t_other,
        TaskChange {
            expected_revision: 1,
            state: SubAgentTaskState::Cancelled,
            result: None,
            by: TaskActor::Owner,
        },
        &label(),
        7,
    )
    .await
    .unwrap();
    assert_eq!(t_new.ended_seq, Some(1));
    assert_eq!(t_old.ended_seq, Some(2));
    assert_eq!(unread_count_on(&db, &a).await.unwrap(), 2);
    // Viewing only t_new leaves t_old unread and ignores t_open / t_other.
    mark_read_on(
        &db,
        &a,
        &[
            t_new.task_id.clone(),
            t_open.task_id.clone(),
            t_other.task_id.clone(),
        ],
        10,
    )
    .await
    .unwrap();
    assert_eq!(unread_count_on(&db, &a).await.unwrap(), 1);
    assert_eq!(unread_count_on(&db, &b).await.unwrap(), 1);
    assert!(
        task_view(&task_on(&db, "a", "t_new").await.unwrap())
            .unwrap()
            .owner_read
    );
    assert!(
        !task_view(&task_on(&db, "a", "t_old").await.unwrap())
            .unwrap()
            .owner_read
    );
    assert!(
        task_on(&db, "a", "t_open")
            .await
            .unwrap()
            .owner_read_at_ms
            .is_none()
    );
    assert!(
        task_on(&db, "b", "t_other")
            .await
            .unwrap()
            .owner_read_at_ms
            .is_none()
    );
    // Oversized batch is rejected.
    let too_many: Vec<String> = (0..51).map(|i| format!("t{i}")).collect();
    assert!(mark_read_on(&db, &a, &too_many, 11).await.is_err());
    // Consume t_other's assignment entry so only its cancellation entry remains.
    let assigned_entries = pending_on(&db, MailboxDirection::ToSubAgent, "b", 10)
        .await
        .unwrap()
        .into_iter()
        .filter(|row| row.kind == "task_assigned")
        .collect::<Vec<_>>();
    consume_on(&db, &assigned_entries, "turn-b", 7)
        .await
        .unwrap();
    // Unclaimed assignment/cancellation notices alone do not count as pending messages.
    assert!(!has_pending_non_cancel_input_on(&db, "b").await.unwrap());
    send_message_on(
        &db,
        &b,
        MailboxDirection::ToSubAgent,
        "msg-b",
        None,
        "Please continue",
        &label(),
        None,
        8,
    )
    .await
    .unwrap();
    assert!(has_pending_non_cancel_input_on(&db, "b").await.unwrap());
}

#[tokio::test]
async fn batch_summaries_and_counts_match_per_subagent_queries() {
    let db = db().await;
    assert!(
        persistent_summaries_on(&db, "root", "1")
            .await
            .unwrap()
            .is_empty()
    );
    assert!(unfinished_counts_on(&db, &[]).await.unwrap().is_empty());
    assert!(unread_counts_on(&db, &[]).await.unwrap().is_empty());

    let (a, _) = create(&db, "a").await.unwrap();
    let (b, _) = create(&db, "b").await.unwrap();
    let (_c, _) = create(&db, "c").await.unwrap();
    let summaries = persistent_summaries_on(&db, "root", "1").await.unwrap();
    assert_eq!(summaries.len(), 3);
    assert_eq!(summaries[0].subagent_id, "a");
    assert_eq!(summaries[1].subagent_id, "b");
    assert_eq!(summaries[2].subagent_id, "c");

    // Assign mixed tasks across a and b; leave c with none.
    let t1 = assign_on(&db, &a, "t1", "g", "o1", &assign("1"), &label(), None, 2)
        .await
        .unwrap();
    let t2 = assign_on(&db, &a, "t2", "g", "o2", &assign("2"), &label(), None, 3)
        .await
        .unwrap();
    let _t3 = assign_on(&db, &b, "t3", "g", "o3", &assign("3"), &label(), None, 4)
        .await
        .unwrap();
    let t4 = assign_on(&db, &b, "t4", "g", "o4", &assign("4"), &label(), None, 5)
        .await
        .unwrap();
    let a = subagent_row::Entity::find_by_id(a.id)
        .one(&db)
        .await
        .unwrap()
        .unwrap();
    let b = subagent_row::Entity::find_by_id(b.id)
        .one(&db)
        .await
        .unwrap()
        .unwrap();
    let done = SubAgentTaskResult {
        summary: "ok".into(),
        evidence_refs: vec![],
    };
    let (_, a) = change_task_on(
        &db,
        &a,
        &t1,
        TaskChange {
            expected_revision: 1,
            state: SubAgentTaskState::Done,
            result: Some(&done),
            by: TaskActor::Subagent,
        },
        &label(),
        6,
    )
    .await
    .unwrap();
    let (_, a) = change_task_on(
        &db,
        &a,
        &t2,
        TaskChange {
            expected_revision: 1,
            state: SubAgentTaskState::InProgress,
            result: None,
            by: TaskActor::Subagent,
        },
        &label(),
        7,
    )
    .await
    .unwrap();
    let (_, b) = change_task_on(
        &db,
        &b,
        &t4,
        TaskChange {
            expected_revision: 1,
            state: SubAgentTaskState::Done,
            result: Some(&done),
            by: TaskActor::Subagent,
        },
        &label(),
        8,
    )
    .await
    .unwrap();
    assert!(mark_read_on(&db, &b, &["t4".into()], 9).await.unwrap());

    let ids: Vec<String> = summaries.iter().map(|s| s.subagent_id.clone()).collect();
    let unfinished = unfinished_counts_on(&db, &ids).await.unwrap();
    let unread = unread_counts_on(&db, &ids).await.unwrap();
    assert_eq!(unfinished.get("a").copied().unwrap_or(0), 1);
    assert_eq!(unfinished.get("b").copied().unwrap_or(0), 1);
    assert_eq!(unfinished.get("c").copied().unwrap_or(0), 0);
    assert_eq!(unread.get("a").copied().unwrap_or(0), 1);
    assert_eq!(unread.get("b").copied().unwrap_or(0), 0);
    assert_eq!(unread.get("c").copied().unwrap_or(0), 0);
    assert_eq!(unfinished_count_on(&db, "a").await.unwrap(), 1);
    assert_eq!(unread_count_on(&db, &a).await.unwrap(), 1);
    assert_eq!(unread_count_on(&db, &b).await.unwrap(), 0);
}
