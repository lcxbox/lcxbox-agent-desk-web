// Both host fixtures supply a real store, source row and one-time continuation.
async fn paused_continuation() -> (ScheduleStore, entity::Model, session_row::Model) {
    let (store, task, row, _) = fixture().await;
    let active = activate(&store, 1, &task.schedule_id, task.revision)
        .await
        .unwrap();
    let paused = store
        .pause(
            1,
            &task.schedule_id,
            active.revision,
            store.database_time().await.unwrap(),
        )
        .await
        .unwrap();
    let before = session_row::Entity::find_by_id(row.id)
        .one(&store.db)
        .await
        .unwrap()
        .unwrap();
    (store, paused, before)
}

#[tokio::test]
async fn resume_commits_exactly_one_receipt_without_expanding_scope() {
    use super::super::tests::AcceptSubject;
    let (store, task, row) = paused_continuation().await;
    let resume = |revision| store.resume_task(1, &task.schedule_id, revision, &AcceptSubject);
    assert!(matches!(
        resume(task.revision - 1).await,
        Err(ScheduleStoreError::Conflict)
    ));
    let active = resume(task.revision).await.unwrap();
    assert_eq!(active.status, "active");
    assert_eq!(active.revision, task.revision + 1);
    assert!(matches!(
        resume(active.revision).await,
        Err(ScheduleStoreError::Conflict)
    ));
    let updated = session_row::Entity::find_by_id(row.id)
        .one(&store.db)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(updated.version, row.version + 1);
    let before = PersistedAgentSession::decode_json(&row.state_json).unwrap();
    let after = PersistedAgentSession::decode_json(&updated.state_json).unwrap();
    assert_eq!(after.scope_snapshot, before.scope_snapshot);
    assert_eq!(after.input_revision, before.input_revision);
    assert_eq!(after.conversation.len(), before.conversation.len() + 1);
    assert_eq!(
        after.conversation.last().unwrap().message_id,
        format!(
            "schedule-decision:{}:{}",
            active.schedule_id, active.revision
        )
    );
    assert!(
        after
            .conversation
            .last()
            .unwrap()
            .text
            .contains("scheduled_task_activated")
    );
}

#[tokio::test]
async fn resume_rolls_back_activation_when_receipt_conflicts_with_live_turn() {
    use super::super::tests::AcceptSubject;
    let (store, task, row) = paused_continuation().await;
    let mut session = PersistedAgentSession::decode_json(&row.state_json).unwrap();
    session.turn_state = desk_diagnose_core::session::TurnState::Running;
    let mut changed: session_row::ActiveModel = row.into();
    changed.state_json = Set(session.encode_json_for_storage().unwrap());
    let running = changed.update(&store.db).await.unwrap();
    assert!(matches!(
        store
            .resume_task(1, &task.schedule_id, task.revision, &AcceptSubject)
            .await,
        Err(ScheduleStoreError::Conflict)
    ));
    assert_eq!(store.read(1, &task.schedule_id).await.unwrap(), task);
    assert_eq!(
        session_row::Entity::find_by_id(running.id)
            .one(&store.db)
            .await
            .unwrap()
            .unwrap(),
        running
    );
}
