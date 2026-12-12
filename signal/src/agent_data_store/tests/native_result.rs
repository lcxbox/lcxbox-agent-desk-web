use super::super::history::record_scope_gap_on;
use super::*;
use crate::entity::{
    agent_history as history, agent_history_coverage as coverage, agent_origin as origin,
    agent_search_document as document,
};
use sea_orm::PaginatorTrait;

#[tokio::test]
async fn native_coverage_records_only_the_original_observed_interval_without_inventing_source_records()
 {
    let store = setup().await;
    let policy = AgentDataPolicy::default();
    store.settings(1, &policy).await.unwrap();
    ensure_quota_on(&store.db, "1").await.unwrap();
    let before = quota::Entity::find().one(&store.db).await.unwrap().unwrap();
    let txn = store.db.begin().await.unwrap();
    record_scope_gap_on(&txn, "1", 1000, &policy, "omitted_policy")
        .await
        .unwrap();
    record_scope_gap_on(&txn, "1", 500, &policy, "omitted_policy")
        .await
        .unwrap();
    txn.commit().await.unwrap();
    let row = coverage::Entity::find()
        .filter(coverage::Column::Reason.eq("omitted_policy"))
        .one(&store.db)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row.source_count, 2);
    assert_eq!(
        (row.earliest_recorded_at_ms, row.latest_recorded_at_ms),
        (500, 1000)
    );
    assert!(row.conversation_id.is_empty());
    assert_eq!(row.indexed_through_ms, None);
    assert_eq!(history::Entity::find().count(&store.db).await.unwrap(), 0);
    assert_eq!(origin::Entity::find().count(&store.db).await.unwrap(), 0);
    assert_eq!(document::Entity::find().count(&store.db).await.unwrap(), 0);
    let after = quota::Entity::find().one(&store.db).await.unwrap().unwrap();
    assert_eq!(
        (
            after.history_records,
            after.history_body_bytes,
            after.term_records,
            after.metadata_bytes
        ),
        (
            before.history_records,
            before.history_body_bytes,
            before.term_records,
            before.metadata_bytes
        )
    );
}

#[tokio::test]
async fn native_coverage_rejects_success_labels_and_outer_rollback_restores_the_original_metadata()
{
    let store = setup().await;
    let policy = AgentDataPolicy::default();
    store.settings(1, &policy).await.unwrap();
    ensure_quota_on(&store.db, "1").await.unwrap();
    let before = quota::Entity::find().one(&store.db).await.unwrap().unwrap();
    let txn = store.db.begin().await.unwrap();
    for (time, reason) in [(1000, "indexed"), (1000, "partial"), (0, "omitted_error")] {
        assert!(
            record_scope_gap_on(&txn, "1", time, &policy, reason)
                .await
                .is_err()
        );
    }
    record_scope_gap_on(&txn, "1", 1000, &policy, "omitted_error")
        .await
        .unwrap();
    txn.rollback().await.unwrap();
    assert_eq!(
        quota::Entity::find().one(&store.db).await.unwrap().unwrap(),
        before
    );
    assert_eq!(
        coverage::Entity::find()
            .filter(coverage::Column::SourceCount.gt(0))
            .count(&store.db)
            .await
            .unwrap(),
        0
    );
}
