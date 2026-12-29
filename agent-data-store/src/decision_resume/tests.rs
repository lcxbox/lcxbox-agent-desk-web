use super::*;
use desk_diagnose_core::proposal_review::DecisionPause;
use sea_orm::{ActiveModelTrait, Database, DatabaseConnection, Schema};

async fn db() -> DatabaseConnection {
    let db = Database::connect("sqlite::memory:").await.unwrap();
    crate::entity::register_schema(sea_orm::SchemaBuilder::new(Schema::new(
        db.get_database_backend(),
    )))
    .sync(&db)
    .await
    .unwrap();
    db
}

fn paused(kind: DecisionKind, id: &str) -> PersistedAgentSession {
    let mut session = PersistedAgentSession::new(
        "chat",
        "1",
        "",
        1,
        desk_agent_protocol::AgentScope {
            granted: vec![],
            expires_at: None,
            policy_name: None,
        },
        "2026-11-14T00:00:00Z",
    );
    session.input_revision = 2;
    session.decision_pause = Some(DecisionPause {
        kind,
        id: id.into(),
        turn_id: "turn".into(),
        call_id: "call".into(),
        input_revision: 2,
        requested_at_unix_ms: 1,
    });
    session
}

#[tokio::test]
async fn a_record_leaves_pending_exactly_once() {
    let db = db().await;
    let session = paused(DecisionKind::Directory, "dir");
    assert!(paused_on(&session, DecisionKind::Directory, "dir"));
    insert_on(&db, &session, "", DecisionKind::Directory, "dir", 10)
        .await
        .unwrap();
    let pending = pending_on(&db, 0, 10).await.unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].input_revision, 2);
    let id = pending[0].id;
    assert!(transition_on(&db, id, PENDING, STARTED, 11).await.unwrap());
    // A second instance loses the same claim.
    assert!(!transition_on(&db, id, PENDING, STARTED, 11).await.unwrap());
    assert!(pending_on(&db, 0, 10).await.unwrap().is_empty());
    assert_eq!(started_on(&db, 0, 10).await.unwrap().len(), 1);
    assert!(transition_on(&db, id, STARTED, DONE, 12).await.unwrap());
    assert_eq!(
        find_on(&db, DecisionKind::Directory, "dir")
            .await
            .unwrap()
            .unwrap()
            .state,
        DONE
    );
}

#[tokio::test]
async fn withdrawing_supersedes_unclaimed_resumes_and_frees_the_proposal() {
    let db = db().await;
    let session = paused(DecisionKind::Skill, "p1");
    insert_on(&db, &session, "", DecisionKind::Skill, "p1", 10)
        .await
        .unwrap();
    let pause = session.decision_pause.clone().unwrap();
    withdraw_on(&db, &session, &pause, 20).await.unwrap();
    let record = find_on(&db, DecisionKind::Skill, "p1")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(record.state, SUPERSEDED);
    assert!(pending_on(&db, 0, 10).await.unwrap().is_empty());
    // A running turn is never paused, and another request is not this one.
    let mut running = paused(DecisionKind::Skill, "p1");
    running.turn_state = desk_diagnose_core::session::TurnState::Running;
    assert!(!paused_on(&running, DecisionKind::Skill, "p1"));
    assert!(!paused_on(&session, DecisionKind::Skill, "p2"));
}

#[tokio::test]
async fn purge_terminal_before_on_batches_done_and_superseded_only() {
    let db = db().await;
    let rows = [
        ("r-done-old-1", DONE, 100_i64),
        ("r-done-old-2", DONE, 150),
        ("r-sup-old-3", SUPERSEDED, 180),
        ("r-pending-old", PENDING, 120),
        ("r-started-old", STARTED, 130),
        ("r-done-fresh", DONE, 200),
    ];
    for (req_id, state, updated_at) in rows {
        resume::ActiveModel {
            kind: Set("skill".into()),
            request_id: Set(req_id.into()),
            conversation_id: Set("chat".into()),
            actor_id: Set("1".into()),
            device_id: Set("dev".into()),
            input_revision: Set(1),
            state: Set(state.into()),
            created_at_ms: Set(50),
            updated_at_ms: Set(updated_at),
            ..Default::default()
        }
        .insert(&db)
        .await
        .unwrap();
    }

    let deleted = purge_terminal_before_on(&db, 200, 2, 10).await.unwrap();
    assert_eq!(deleted, 3);

    let remaining: Vec<String> = resume::Entity::find()
        .order_by_asc(resume::Column::RequestId)
        .all(&db)
        .await
        .unwrap()
        .into_iter()
        .map(|row| row.request_id)
        .collect();
    assert_eq!(
        remaining,
        vec!["r-done-fresh", "r-pending-old", "r-started-old"]
    );
}
