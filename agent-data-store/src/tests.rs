use super::*;
use desk_agent_protocol::ai_agent::user_instructions::AgentDataPolicy;
use sea_orm::{
    ColumnTrait, ConnectionTrait, Database, EntityTrait, QueryFilter, Schema, TransactionTrait,
};
mod main_request;
mod memory_gc;
mod memory_index;
mod memory_quota;
mod projection;
mod retrieval_cache;

#[tokio::test]
async fn device_roster_preserves_retained_generations_and_fences_stale_writes() {
    let TestStore { db } = setup().await;
    let txn = db.begin().await.unwrap();
    let initial = device_roster::replace(&txn, "owner", "root", 0, vec!["a".into(), "b".into()])
        .await
        .unwrap();
    txn.commit().await.unwrap();
    assert_eq!(initial.revision, 1);
    assert_eq!(initial.members["a"], 1);
    assert_eq!(initial.members["b"], 1);

    let txn = db.begin().await.unwrap();
    let reordered = device_roster::replace(&txn, "owner", "root", 1, vec!["b".into(), "a".into()])
        .await
        .unwrap();
    assert_eq!(initial, reordered);
    let removed = device_roster::replace(&txn, "owner", "root", 1, vec!["b".into()])
        .await
        .unwrap();
    txn.commit().await.unwrap();
    assert_eq!(removed.revision, 2);
    assert_eq!(removed.members["b"], 1);
    assert!(matches!(
        device_roster::load(&db, "another-owner", "root").await,
        Err(AgentStoreError::Inaccessible)
    ));

    let txn = db.begin().await.unwrap();
    assert!(matches!(
        device_roster::replace(&txn, "owner", "root", 1, vec![]).await,
        Err(AgentStoreError::Stale {
            current_revision: 2
        })
    ));
    let rejoined = device_roster::replace(&txn, "owner", "root", 2, vec!["a".into(), "b".into()])
        .await
        .unwrap();
    txn.commit().await.unwrap();
    assert_eq!(rejoined.revision, 3);
    assert_eq!(rejoined.members["a"], 3);
    assert_eq!(rejoined.members["b"], 1);
    assert_eq!(
        device_roster::load(&db, "owner", "root").await.unwrap(),
        Some(rejoined)
    );
}

#[test]
fn unavailable_sources_are_tool_errors_but_authorization_and_storage_failures_are_not() {
    let source = AgentStoreError::SourceUnavailable.into_agent_error();
    assert!(source.safe_for_model);
    assert_eq!(
        source.kind,
        desk_agent_protocol::AgentErrorKind::InvalidInput
    );
    assert!(
        source
            .message
            .contains("from read_memories, search_memories")
    );

    let unobserved = AgentStoreError::UnobservedMemoryTarget.into_agent_error();
    assert!(unobserved.safe_for_model);
    assert_eq!(
        unobserved.kind,
        desk_agent_protocol::AgentErrorKind::InvalidInput
    );
    assert_eq!(
        unobserved.message,
        "Cannot update or forget a memory before reading its current content in this conversation. Call read_memories or search_memories first, then retry."
    );

    let budget = AgentStoreError::ReplyBudget("custom reply budget error").into_agent_error();
    assert!(budget.safe_for_model);
    assert_eq!(
        budget.kind,
        desk_agent_protocol::AgentErrorKind::InvalidInput
    );
    assert_eq!(budget.message, "custom reply budget error");

    for error in [
        AgentStoreError::Inaccessible,
        AgentStoreError::Invalid("native gate rejected"),
        AgentStoreError::Backend(DbErr::Custom("unavailable".into())),
    ] {
        assert!(!error.into_agent_error().safe_for_model);
    }
}

struct TestStore {
    db: sea_orm::DatabaseConnection,
}
async fn setup() -> TestStore {
    let db = Database::connect("sqlite::memory:").await.unwrap();
    entity::register_schema(sea_orm::SchemaBuilder::new(Schema::new(
        db.get_database_backend(),
    )))
    .sync(&db)
    .await
    .unwrap();
    db.execute_unprepared(
        "CREATE UNIQUE INDEX IF NOT EXISTS uq_agent_memory_active_summary \
         ON agent_memory (actor_id, scope_key, summary) WHERE status = 'active' AND body != ''",
    )
    .await
    .unwrap();
    TestStore { db }
}
fn destination(model: &str) -> desk_agent_protocol::data_lineage::DestinationIdentity {
    desk_agent_protocol::data_lineage::DestinationIdentity::Model {
        connection_id: "gateway".into(),
        connection_revision: 1,
        model_id: model.into(),
        profile_revision: 1,
    }
}

#[tokio::test]
async fn schema_reopen_preserves_committed_agent_rows_and_metadata_charge() {
    let store = setup().await;
    ensure_quota_on(&store.db, "owner").await.unwrap();
    crate::projection::prepare_on(
        &store.db,
        &projection::proof("{}", "schema"),
        "{}",
        &AgentDataPolicy::default(),
        1001,
    )
    .await
    .unwrap();
    let before = entity::agent_quota::Entity::find()
        .all(&store.db)
        .await
        .unwrap();
    entity::register_schema(sea_orm::SchemaBuilder::new(Schema::new(
        store.db.get_database_backend(),
    )))
    .sync(&store.db)
    .await
    .unwrap();
    assert_eq!(
        entity::agent_quota::Entity::find()
            .all(&store.db)
            .await
            .unwrap(),
        before
    );
    assert!(
        crate::projection::load_on(
            &store.db,
            "1",
            &projection::proof("{}", "schema").usage.projection_id
        )
        .await
        .unwrap()
        .is_some()
    );
}

#[tokio::test]
async fn a_subagent_uses_its_devices_among_the_main_conversations_current_ones() {
    use desk_diagnose_core::dynamic_run::AgentInputTarget;
    use desk_diagnose_core::native_ids::{Kind, stable};
    use desk_diagnose_core::session::{AgentSessionSurface, PersistedAgentSession};
    use sea_orm::sea_query::{Alias, ColumnDef, Query, Table};
    let store = setup().await;
    // Both hosts store conversations with these subject columns.
    store
        .db
        .execute(
            &Table::create()
                .table(Alias::new("agent_session"))
                .col(
                    ColumnDef::new(Alias::new("conversation_id"))
                        .string()
                        .not_null(),
                )
                .col(ColumnDef::new(Alias::new("actor_id")).string().not_null())
                .col(ColumnDef::new(Alias::new("device_id")).string().not_null())
                .col(ColumnDef::new(Alias::new("state_json")).text().not_null())
                .to_owned(),
        )
        .await
        .unwrap();
    let scope = desk_agent_protocol::AgentScope {
        granted: vec![],
        expires_at: None,
        policy_name: None,
    };
    let device = |name: &str| AgentInputTarget::fixed(name.into());
    let owner_state = |devices: &[AgentInputTarget], revision: u64| {
        let mut owner = PersistedAgentSession::new("root", "owner", "", 1, scope.clone(), "now");
        owner.surface = AgentSessionSurface::AiAgent;
        owner.input_revision = revision;
        owner.bind_agent_input_targets(devices).unwrap();
        owner.encode_json_for_storage().unwrap()
    };
    let save_owner = |state: String| {
        let db = store.db.clone();
        async move {
            db.execute(
                &Query::delete()
                    .from_table(Alias::new("agent_session"))
                    .to_owned(),
            )
            .await
            .unwrap();
            db.execute(
                &Query::insert()
                    .into_table(Alias::new("agent_session"))
                    .columns([
                        Alias::new("conversation_id"),
                        Alias::new("actor_id"),
                        Alias::new("device_id"),
                        Alias::new("state_json"),
                    ])
                    .values_panic(["root".into(), "owner".into(), "".into(), state.into()])
                    .to_owned(),
            )
            .await
            .unwrap();
        }
    };
    save_owner(owner_state(&[device("mac"), device("linux")], 1)).await;
    let child_id = stable(Kind::ChildConversation, &"child");
    let child = PersistedAgentSession::subagent_for_test(
        &child_id,
        "owner",
        "",
        "root",
        &[device("mac"), device("linux")],
    );
    let label = desk_diagnose_core::model_message_labels::model_bound_user_message(
        "creation".into(),
        "Compare the devices".into(),
        destination("model"),
    )
    .unwrap()
    .data_envelope
    .unwrap();
    let (subagent, created) = crate::subagent_store::create_on(
        &store.db,
        crate::subagent_store::NewSubAgent {
            subagent_id: "subagent",
            child_conversation_id: &child_id,
            root_conversation_id: "root",
            actor_id: "owner",
            device_id: "",
            origin_key: "creation",
            name: "Comparer",
            instructions: "Compare",
            devices: None,
            creation_label: &label,
            limits: desk_diagnose_core::subagent::policy::initial().limits,
            now_ms: 1,
        },
    )
    .await
    .unwrap();
    assert!(created);
    assert!(
        device_roster::permits_current_target(&store.db, &child, "linux")
            .await
            .unwrap()
    );
    // The owner's next input drops Linux: the child can no longer use it.
    save_owner(owner_state(&[device("mac")], 2)).await;
    assert!(
        !device_roster::permits_current_target(&store.db, &child, "linux")
            .await
            .unwrap()
    );
    assert!(
        device_roster::permits_current_target(&store.db, &child, "mac")
            .await
            .unwrap()
    );
    // A central request, such as a web read, has no device target to check.
    assert!(
        device_roster::permits_current_target(&store.db, &child, "")
            .await
            .unwrap()
    );
    assert_eq!(
        device_roster::current_request_devices(&store.db, &child)
            .await
            .unwrap(),
        ["mac"]
    );
    // A fixed subset narrows the main conversation's devices further.
    save_owner(owner_state(&[device("mac"), device("linux")], 3)).await;
    let subset = ["linux".to_string()];
    crate::subagent_store::update_on(
        &store.db,
        &subagent,
        crate::subagent_store::SubAgentChange {
            expected_version: 1,
            name: None,
            instructions: None,
            devices: Some(Some(&subset)),
        },
        2,
    )
    .await
    .unwrap();
    assert!(
        !device_roster::permits_current_target(&store.db, &child, "mac")
            .await
            .unwrap()
    );
    assert!(
        device_roster::permits_current_target(&store.db, &child, "linux")
            .await
            .unwrap()
    );
}
