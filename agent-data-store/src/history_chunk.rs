//! Append-only storage rules for `agent_session_history_chunk`.
//!
//! Callers must hold the exclusive `agent_session` lock when appending a chunk
//! and delete chunks in the same transaction as `agent_session` deletion/expiry.

use sea_orm::{
    ActiveModelTrait, ColumnTrait, ConnectionTrait, DbErr, EntityTrait, QueryFilter, QueryOrder,
    Set,
};

use crate::entity::agent_session_history_chunk as chunk;

/// Index names shared between SQLite (`web/signal/src/db.rs`) and Manager
/// PostgreSQL (`backend/manager/src/service/schema_constraints.rs`).
pub const UNIQUE_CONV_SEQ_INDEX: &str = "uq_agent_session_history_chunk_conv_seq";
pub const ACTOR_CONV_INDEX: &str = "idx_agent_session_history_chunk_actor_conv";

/// Input row for appending one immutable history chunk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewHistoryChunk {
    pub conversation_id: String,
    pub actor_id: String,
    pub chunk_seq: u32,
    pub start_index: u32,
    pub message_count: u32,
    pub first_message_id: String,
    pub last_message_id: String,
    pub chunk_json: String,
    pub created_at_ms: i64,
}

/// Append one immutable history chunk; uniqueness on `(conversation_id, chunk_seq)`
/// rejects duplicate writes.
pub async fn append_chunk_on<C: ConnectionTrait>(
    db: &C,
    row: NewHistoryChunk,
) -> Result<(), DbErr> {
    let chunk_seq =
        i32::try_from(row.chunk_seq).map_err(|_| DbErr::Custom("chunk_seq overflow".into()))?;
    let start_index =
        i32::try_from(row.start_index).map_err(|_| DbErr::Custom("start_index overflow".into()))?;
    let message_count = i32::try_from(row.message_count)
        .map_err(|_| DbErr::Custom("message_count overflow".into()))?;
    chunk::ActiveModel {
        conversation_id: Set(row.conversation_id),
        actor_id: Set(row.actor_id),
        chunk_seq: Set(chunk_seq),
        start_index: Set(start_index),
        message_count: Set(message_count),
        first_message_id: Set(row.first_message_id),
        last_message_id: Set(row.last_message_id),
        chunk_json: Set(row.chunk_json),
        created_at_ms: Set(row.created_at_ms),
        ..Default::default()
    }
    .insert(db)
    .await?;
    Ok(())
}

/// Load specific history chunks for one conversation ordered by `chunk_seq ASC`.
pub async fn load_chunks_by_seq_on<C: ConnectionTrait>(
    db: &C,
    conversation_id: &str,
    chunk_seqs: &[u32],
) -> Result<Vec<chunk::Model>, DbErr> {
    if chunk_seqs.is_empty() {
        return Ok(Vec::new());
    }
    let seqs: Vec<i32> = chunk_seqs
        .iter()
        .copied()
        .map(|seq| i32::try_from(seq).map_err(|_| DbErr::Custom("chunk_seq overflow".into())))
        .collect::<Result<_, _>>()?;
    chunk::Entity::find()
        .filter(chunk::Column::ConversationId.eq(conversation_id))
        .filter(chunk::Column::ChunkSeq.is_in(seqs))
        .order_by_asc(chunk::Column::ChunkSeq)
        .all(db)
        .await
}

/// Load all history chunks for one conversation ordered by `chunk_seq ASC`.
pub async fn load_all_chunks_on<C: ConnectionTrait>(
    db: &C,
    conversation_id: &str,
) -> Result<Vec<chunk::Model>, DbErr> {
    chunk::Entity::find()
        .filter(chunk::Column::ConversationId.eq(conversation_id))
        .order_by_asc(chunk::Column::ChunkSeq)
        .all(db)
        .await
}

/// Delete all history chunks belonging to one conversation.
pub async fn delete_for_conversation_on<C: ConnectionTrait>(
    db: &C,
    conversation_id: &str,
) -> Result<u64, DbErr> {
    let result = chunk::Entity::delete_many()
        .filter(chunk::Column::ConversationId.eq(conversation_id))
        .exec(db)
        .await?;
    Ok(result.rows_affected)
}

/// Delete all history chunks belonging to a batch of conversations.
pub async fn delete_for_conversations_on<C: ConnectionTrait>(
    db: &C,
    conversation_ids: &[String],
) -> Result<u64, DbErr> {
    if conversation_ids.is_empty() {
        return Ok(0);
    }
    let result = chunk::Entity::delete_many()
        .filter(chunk::Column::ConversationId.is_in(conversation_ids.iter().cloned()))
        .exec(db)
        .await?;
    Ok(result.rows_affected)
}

#[cfg(test)]
mod tests {
    use super::*;
    use sea_orm::{Database, Schema};

    async fn setup_db() -> sea_orm::DatabaseConnection {
        let db = Database::connect("sqlite::memory:").await.unwrap();
        let builder = db.get_database_backend();
        let schema = Schema::new(builder);
        let stmt = builder.build(
            schema
                .create_table_from_entity(chunk::Entity)
                .if_not_exists(),
        );
        db.execute_raw(stmt).await.unwrap();
        db.execute_unprepared(&format!(
            "CREATE UNIQUE INDEX IF NOT EXISTS {UNIQUE_CONV_SEQ_INDEX} ON agent_session_history_chunk (conversation_id, chunk_seq)"
        ))
        .await
        .unwrap();
        db.execute_unprepared(&format!(
            "CREATE INDEX IF NOT EXISTS {ACTOR_CONV_INDEX} ON agent_session_history_chunk (actor_id, conversation_id)"
        ))
        .await
        .unwrap();
        db
    }

    fn sample_chunk(conv: &str, actor: &str, seq: u32) -> NewHistoryChunk {
        NewHistoryChunk {
            conversation_id: conv.into(),
            actor_id: actor.into(),
            chunk_seq: seq,
            start_index: seq * 32,
            message_count: 32,
            first_message_id: format!("m{}", seq * 32),
            last_message_id: format!("m{}", seq * 32 + 31),
            chunk_json: format!(r#"{{"chunk_seq":{seq}}}"#),
            created_at_ms: 1_700_000_000_000 + i64::from(seq),
        }
    }

    #[tokio::test]
    async fn append_load_unique_constraint_and_delete_roundtrip() {
        let db = setup_db().await;
        append_chunk_on(&db, sample_chunk("conv-1", "actor-a", 1))
            .await
            .unwrap();
        append_chunk_on(&db, sample_chunk("conv-1", "actor-a", 0))
            .await
            .unwrap();
        append_chunk_on(&db, sample_chunk("conv-2", "actor-a", 0))
            .await
            .unwrap();
        append_chunk_on(&db, sample_chunk("conv-3", "actor-b", 0))
            .await
            .unwrap();

        // Duplicate (conversation_id, chunk_seq) must fail via unique index.
        assert!(
            append_chunk_on(&db, sample_chunk("conv-1", "actor-a", 0))
                .await
                .is_err()
        );

        assert!(
            load_chunks_by_seq_on(&db, "conv-1", &[])
                .await
                .unwrap()
                .is_empty()
        );
        let selected = load_chunks_by_seq_on(&db, "conv-1", &[1, 0]).await.unwrap();
        assert_eq!(
            selected.iter().map(|r| r.chunk_seq).collect::<Vec<_>>(),
            vec![0, 1]
        );
        let all = load_all_chunks_on(&db, "conv-1").await.unwrap();
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].first_message_id, "m0");
        assert_eq!(all[1].last_message_id, "m63");

        assert_eq!(delete_for_conversation_on(&db, "conv-1").await.unwrap(), 2);
        assert!(load_all_chunks_on(&db, "conv-1").await.unwrap().is_empty());

        assert_eq!(delete_for_conversations_on(&db, &[]).await.unwrap(), 0);
        assert_eq!(
            delete_for_conversations_on(&db, &["conv-2".into(), "conv-3".into()])
                .await
                .unwrap(),
            2
        );
        assert!(load_all_chunks_on(&db, "conv-2").await.unwrap().is_empty());
        assert!(load_all_chunks_on(&db, "conv-3").await.unwrap().is_empty());
    }
}
