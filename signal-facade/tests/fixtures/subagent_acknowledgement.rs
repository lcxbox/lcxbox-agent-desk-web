#[tokio::test]
async fn accepted_list_response_consumes_seen_updates_then_named_wait_returns_unavailable() {
    use desk_agent_protocol::ai_agent::subagent::SubAgentTaskState;
    use desk_diagnose_core::{
        seam::{ModelRequest, SessionSeam},
        subagent::seen::sent_tasks,
    };
    use serde_json::json;

    let (db, mut root, store) = desk_diagnose_core::future::boxed(main_input_session).await;
    let agent = execute(
        &db,
        &mut root,
        "create",
        desk_agent_protocol::tool_names::SUBAGENT_MANAGE,
        json!({
            "operation":"create","name":"checker", "instructions":"Check disk capacity"
        }),
    )
    .await
    .unwrap();
    let task = execute(
        &db,
        &mut root,
        "assign",
        desk_agent_protocol::tool_names::SUBAGENT_MANAGE_TASK,
        json!({
            "operation":"assign","subagent_id":agent["subagent_id"],"title":"Disk usage"
        }),
    )
    .await
    .unwrap();
    let child = subagent_row::Entity::find()
        .one(&db)
        .await
        .unwrap()
        .unwrap();
    let row = task_row::Entity::find().one(&db).await.unwrap().unwrap();
    let (running, child) = subagent_store::change_task_on(
        &db,
        &child,
        &row,
        subagent_store::TaskChange {
            expected_revision: 1,
            state: SubAgentTaskState::InProgress,
            result: None,
            by: TaskActor::Subagent,
        },
        &subagent_store::creation_label(&child).unwrap(),
        2,
    )
    .await
    .unwrap();
    finish_task(&db, &child, &running).await;
    execute(&db, &mut root, "list", desk_agent_protocol::tool_names::SUBAGENT_LIST, json!({"target":"tasks"}))
        .await
        .unwrap();
    root.ui_references.observe(&root.conversation).unwrap();
    let mut request = ModelRequest::text_only(
        root.conversation.clone(),
        desk_diagnose_core::prompt::ResponseFormatSpec::None,
    );
    request.use_case = desk_diagnose_core::model_profile::ModelUseCase::Agent;
    request.ui_references = Some(root.ui_references.clone());
    let wire = desk_diagnose_core::ui_model_ids::project_request(&request);
    let seen = sent_tasks(
        &request,
        wire.messages
            .iter()
            .filter_map(|m| Some((m.tool_call_id.as_deref()?, m.text.as_str()))),
    );
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].revision, 3);
    store.save(&mut root).await.unwrap();
    let mut stale = root.clone();
    stale.lease_token += 1;
    assert!(store.save_response(&mut stale, &seen).await.is_err());
    assert_eq!(
        wake::pending_updates_on(&db, &root).await.unwrap().1.len(),
        2
    );
    let txn = db.begin().await.unwrap();
    subagent_store::consume_seen_on(&txn, &root, &seen, 5)
        .await
        .unwrap();
    assert!(
        wake::pending_updates_on(&txn, &root)
            .await
            .unwrap()
            .1
            .is_empty()
    );
    txn.rollback().await.unwrap();
    assert_eq!(
        wake::pending_updates_on(&db, &root).await.unwrap().1.len(),
        2
    );
    store.save_response(&mut root, &seen).await.unwrap();
    assert!(
        wake::pending_updates_on(&db, &root)
            .await
            .unwrap()
            .2
            .is_none()
    );
    let entries = mailbox(&db, MailboxDirection::ToMain).await;
    assert_eq!(entries.len(), 2);
    assert!(
        entries
            .iter()
            .all(|r| r.consumer_turn_id == root.current_turn_id)
    );
    let receipt = execute(
        &db,
        &mut root,
        "wait",
        desk_agent_protocol::tool_names::SUBAGENT_WAIT,
        json!({"task_ids":[task["task_id"]]}),
    )
    .await
    .unwrap();
    assert_eq!(receipt["status"], "unavailable");
    assert!(root.subagent_wait.is_none());
    let receipt = execute(&db, &mut root, "any", desk_agent_protocol::tool_names::SUBAGENT_WAIT, json!({}))
        .await
        .unwrap();
    assert_eq!(receipt["status"], "waiting");
    assert!(root.subagent_wait.is_some());
}

#[tokio::test]
async fn accepted_list_response_preserves_newer_revisions_unrelated_groups_and_messages() {
    use desk_agent_protocol::ai_agent::subagent::{SubAgentTaskResult, SubAgentTaskState};
    use desk_diagnose_core::{
        native_ids::{self, Kind},
        seam::{ModelRequest, SessionSeam},
        subagent::seen::sent_tasks,
    };
    use serde_json::json;
    let (db, mut root, store) = desk_diagnose_core::future::boxed(main_input_session).await;
    execute(
        &db,
        &mut root,
        "create",
        desk_agent_protocol::tool_names::SUBAGENT_MANAGE,
        json!({
            "operation":"create","name":"checker","instructions":"Check disk capacity"
        }),
    )
    .await
    .unwrap();
    let mut child = subagent_row::Entity::find()
        .one(&db)
        .await
        .unwrap()
        .unwrap();
    let label = subagent_store::creation_label(&child).unwrap();
    let mut latest = None;
    let mut expected = std::collections::BTreeSet::<String>::new();
    for (n, title) in ["first", "second", "other", "progress"].iter().enumerate() {
        let group = if n == 2 {
            "another-group"
        } else {
            root.delegation_group_id.as_deref().unwrap()
        };
        let id = native_ids::stable(Kind::Task, title);
        let assigned = subagent_store::assign_on(
            &db,
            &child,
            &id,
            group,
            &format!("assign:{n}"),
            &core_tools::AssignRequest {
                subagent_id: child.subagent_id.clone(),
                title: title.to_string(),
                details: String::new(),
                acceptance_criteria: vec![],
            },
            &label,
            None,
            1,
        )
        .await
        .unwrap();
        let independent = SubAgentTaskResult {
            summary: "separate partial report".into(),
            evidence_refs: vec![],
        };
        let (running, _) = subagent_store::change_task_on(
            &db,
            &child,
            &assigned,
            subagent_store::TaskChange {
                expected_revision: 1,
                state: SubAgentTaskState::InProgress,
                result: (n == 1).then_some(&independent),
                by: TaskActor::Subagent,
            },
            &label,
            2,
        )
        .await
        .unwrap();
        if n == 3 {
            latest = Some(running);
        } else {
            finish_task(&db, &child, &running).await;
            child = subagent_row::Entity::find()
                .one(&db)
                .await
                .unwrap()
                .unwrap();
        }
        if n == 1 || n == 2 {
            expected.insert(format!("state:{id}:2:to_main"));
        }
        if n == 2 || n == 3 {
            expected.insert(format!("state:{id}:3:to_main"));
        }
    }
    execute(&db, &mut root, "list", desk_agent_protocol::tool_names::SUBAGENT_LIST, json!({"target":"tasks"}))
        .await
        .unwrap();
    root.ui_references.observe(&root.conversation).unwrap();
    let mut request = ModelRequest::text_only(
        root.conversation.clone(),
        desk_diagnose_core::prompt::ResponseFormatSpec::None,
    );
    request.ui_references = Some(root.ui_references.clone());
    let wire = desk_diagnose_core::ui_model_ids::project_request(&request);
    let seen = sent_tasks(
        &request,
        wire.messages
            .iter()
            .filter_map(|m| Some((m.tool_call_id.as_deref()?, m.text.as_str()))),
    );
    assert_eq!(seen.len(), 4);
    finish_task(&db, &child, &latest.unwrap()).await;
    subagent_store::send_message_on(
        &db,
        &child,
        MailboxDirection::ToMain,
        "question",
        None,
        "need input",
        &label,
        None,
        4,
    )
    .await
    .unwrap();
    expected.insert("question".into());
    store.save_response(&mut root, &seen).await.unwrap();
    let remaining = wake::pending_updates_on(&db, &root).await.unwrap().0;
    assert_eq!(
        remaining
            .into_iter()
            .map(|row| row.entry_key)
            .collect::<std::collections::BTreeSet<_>>(),
        expected
    );
    let replay = mailbox(&db, MailboxDirection::ToMain).await;
    store.save_response(&mut root, &seen).await.unwrap();
    assert_eq!(mailbox(&db, MailboxDirection::ToMain).await, replay);
}
