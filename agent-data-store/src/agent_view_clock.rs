//! Leaf presentation clock shared by Manager and standalone Signal.
//!
//! Top-level write transactions record affected conversation IDs in
//! [`ClockBumps`] and call [`ClockBumps::flush_on`] immediately before commit
//! so `agent_view_clock` rows are always locked last in deterministic sorted
//! order. Snapshot reads combine `agent_session.version + clock.seq` and
//! expose `clock.generation` without taking write locks.

use std::collections::BTreeSet;

use sea_orm::sea_query::{Expr, OnConflict};
use sea_orm::{ColumnTrait, ConnectionTrait, DbErr, EntityTrait, ExprTrait, QueryFilter, Set};

use crate::entity::agent_view_clock;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ViewClock {
    pub generation: i64,
    pub seq: i64,
    pub safety_retraction_revision: u64,
}

impl Default for ViewClock {
    fn default() -> Self {
        Self {
            generation: 1,
            seq: 0,
            safety_retraction_revision: 0,
        }
    }
}

/// Reads the presentation clock for `conversation_id`, returning `(1, 0, 0)` when
/// no child-table bump or session retirement has occurred yet.
pub async fn read_on<C: ConnectionTrait>(
    db: &C,
    conversation_id: &str,
) -> Result<ViewClock, DbErr> {
    let Some(row) = agent_view_clock::Entity::find_by_id(conversation_id.to_owned())
        .one(db)
        .await?
    else {
        return Ok(ViewClock::default());
    };
    if row.generation < 1 || row.seq < 0 {
        return Err(DbErr::Custom("invalid agent view clock".into()));
    }
    let safety_retraction_revision = u64::try_from(row.safety_retraction_revision)
        .map_err(|_| DbErr::Custom("invalid agent view clock".into()))?;
    Ok(ViewClock {
        generation: row.generation,
        seq: row.seq,
        safety_retraction_revision,
    })
}

/// Computes the externally visible snapshot sequence number.
pub fn compose_seq(session_version: i64, clock_seq: i64) -> Result<i64, DbErr> {
    if session_version < 0 || clock_seq < 0 {
        return Err(DbErr::Custom("invalid agent view clock sequence".into()));
    }
    session_version
        .checked_add(clock_seq)
        .ok_or_else(|| DbErr::Custom("agent view clock exhausted".into()))
}

/// Atomically increments `agent_view_clock.seq` for `conversation_id`.
pub async fn bump_on<C: ConnectionTrait>(db: &C, conversation_id: &str) -> Result<(), DbErr> {
    if conversation_id.is_empty() {
        return Ok(());
    }
    agent_view_clock::Entity::insert(agent_view_clock::ActiveModel {
        conversation_id: Set(conversation_id.to_owned()),
        generation: Set(1),
        seq: Set(1),
        safety_retraction_revision: Set(0),
    })
    .on_conflict(
        OnConflict::column(agent_view_clock::Column::ConversationId)
            .value(
                agent_view_clock::Column::Seq,
                Expr::col((agent_view_clock::Entity, agent_view_clock::Column::Seq)).add(1),
            )
            .to_owned(),
    )
    .exec_without_returning(db)
    .await?;
    Ok(())
}

/// Atomically increments `agent_view_clock.safety_retraction_revision` without
/// modifying `generation` or `seq`.
pub async fn bump_safety_retraction_on<C: ConnectionTrait>(
    db: &C,
    conversation_id: &str,
) -> Result<(), DbErr> {
    if conversation_id.is_empty() {
        return Ok(());
    }
    agent_view_clock::Entity::insert(agent_view_clock::ActiveModel {
        conversation_id: Set(conversation_id.to_owned()),
        generation: Set(1),
        seq: Set(0),
        safety_retraction_revision: Set(1),
    })
    .on_conflict(
        OnConflict::column(agent_view_clock::Column::ConversationId)
            .value(
                agent_view_clock::Column::SafetyRetractionRevision,
                Expr::col((
                    agent_view_clock::Entity,
                    agent_view_clock::Column::SafetyRetractionRevision,
                ))
                .add(1),
            )
            .to_owned(),
    )
    .exec_without_returning(db)
    .await?;
    Ok(())
}

/// Sorted collector of conversation IDs whose view clock must be bumped at the
/// end of the enclosing top-level transaction.
#[derive(Debug, Default)]
pub struct ClockBumps(BTreeSet<String>);

impl ClockBumps {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn record(&mut self, conversation_id: impl Into<String>) {
        let id = conversation_id.into();
        if !id.is_empty() {
            self.0.insert(id);
        }
    }

    pub fn record_opt(&mut self, conversation_id: Option<&str>) {
        if let Some(id) = conversation_id {
            self.record(id);
        }
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Flushes all recorded bumps in sorted `conversation_id` order.
    pub async fn flush_on<C: ConnectionTrait>(&self, db: &C) -> Result<(), DbErr> {
        for conversation_id in &self.0 {
            bump_on(db, conversation_id).await?;
        }
        Ok(())
    }
}

/// Retires a deleted session while folding its final `version` into `seq` and
/// advancing `generation`, guaranteeing strictly monotonic sequence numbers and
/// a fresh generation if the same `conversation_id` is later recreated.
pub async fn retire_session_on<C: ConnectionTrait>(
    db: &C,
    conversation_id: &str,
    deleted_version: i64,
) -> Result<(), DbErr> {
    if conversation_id.is_empty() {
        return Ok(());
    }
    let delta = std::cmp::max(deleted_version, 0)
        .checked_add(1)
        .ok_or_else(|| DbErr::Custom("agent view clock exhausted".into()))?;
    agent_view_clock::Entity::insert(agent_view_clock::ActiveModel {
        conversation_id: Set(conversation_id.to_owned()),
        generation: Set(2),
        seq: Set(delta),
        safety_retraction_revision: Set(0),
    })
    .on_conflict(
        OnConflict::column(agent_view_clock::Column::ConversationId)
            .values([
                (
                    agent_view_clock::Column::Generation,
                    Expr::col((
                        agent_view_clock::Entity,
                        agent_view_clock::Column::Generation,
                    ))
                    .add(1),
                ),
                (
                    agent_view_clock::Column::Seq,
                    Expr::col((agent_view_clock::Entity, agent_view_clock::Column::Seq)).add(delta),
                ),
            ])
            .to_owned(),
    )
    .exec_without_returning(db)
    .await?;
    Ok(())
}

/// Deletes the clock row permanently (only for irreversible account removal).
pub async fn delete_on<C: ConnectionTrait>(db: &C, conversation_id: &str) -> Result<(), DbErr> {
    if conversation_id.is_empty() {
        return Ok(());
    }
    agent_view_clock::Entity::delete_many()
        .filter(agent_view_clock::Column::ConversationId.eq(conversation_id))
        .exec(db)
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::entity_table::EntityTableExt;
    use sea_orm::{Database, DbBackend, Schema};

    async fn memory_db() -> sea_orm::DatabaseConnection {
        let db = Database::connect("sqlite::memory:").await.unwrap();
        let schema = Schema::new(DbBackend::Sqlite);
        db.execute(
            schema
                .entity_table(agent_view_clock::Entity)
                .if_not_exists(),
        )
        .await
        .unwrap();
        db
    }

    #[tokio::test]
    async fn bump_and_flush_advance_seq_in_sorted_order() {
        let db = memory_db().await;
        assert_eq!(read_on(&db, "conv-a").await.unwrap(), ViewClock::default());

        bump_on(&db, "conv-a").await.unwrap();
        assert_eq!(
            read_on(&db, "conv-a").await.unwrap(),
            ViewClock {
                generation: 1,
                seq: 1,
                safety_retraction_revision: 0,
            }
        );
        bump_on(&db, "conv-a").await.unwrap();
        assert_eq!(
            read_on(&db, "conv-a").await.unwrap(),
            ViewClock {
                generation: 1,
                seq: 2,
                safety_retraction_revision: 0,
            }
        );

        let mut bumps = ClockBumps::new();
        assert!(bumps.is_empty());
        bumps.record("");
        bumps.record_opt(None);
        bumps.record("conv-b");
        bumps.record("conv-a");
        bumps.record("conv-b");
        assert!(!bumps.is_empty());
        bumps.flush_on(&db).await.unwrap();

        assert_eq!(read_on(&db, "conv-a").await.unwrap().seq, 3);
        assert_eq!(read_on(&db, "conv-b").await.unwrap().seq, 1);
    }

    #[tokio::test]
    async fn retire_folds_deleted_version_and_advances_generation() {
        let db = memory_db().await;

        // Session retired without prior clock row.
        retire_session_on(&db, "fresh", 7).await.unwrap();
        let fresh = read_on(&db, "fresh").await.unwrap();
        assert_eq!(
            fresh,
            ViewClock {
                generation: 2,
                seq: 8,
                safety_retraction_revision: 0,
            }
        );
        assert!(compose_seq(0, fresh.seq).unwrap() > compose_seq(7, 0).unwrap());

        // Session retired after prior clock bumps.
        bump_on(&db, "bumped").await.unwrap();
        bump_on(&db, "bumped").await.unwrap();
        let before = read_on(&db, "bumped").await.unwrap();
        let old_seq = compose_seq(5, before.seq).unwrap();
        retire_session_on(&db, "bumped", 5).await.unwrap();
        let after = read_on(&db, "bumped").await.unwrap();
        assert_eq!(
            after,
            ViewClock {
                generation: before.generation + 1,
                seq: before.seq + 6,
                safety_retraction_revision: 0,
            }
        );
        assert!(compose_seq(0, after.seq).unwrap() > old_seq);

        delete_on(&db, "bumped").await.unwrap();
        assert_eq!(read_on(&db, "bumped").await.unwrap(), ViewClock::default());
    }

    #[tokio::test]
    async fn bump_safety_retraction_is_monotonic_and_preserved_across_bump_and_retire() {
        let db = memory_db().await;

        // Empty conversation id is a no-op.
        bump_safety_retraction_on(&db, "").await.unwrap();
        assert_eq!(read_on(&db, "").await.unwrap(), ViewClock::default());

        // First retraction inserts (1, 0, 1).
        bump_safety_retraction_on(&db, "conv-r").await.unwrap();
        assert_eq!(
            read_on(&db, "conv-r").await.unwrap(),
            ViewClock {
                generation: 1,
                seq: 0,
                safety_retraction_revision: 1,
            }
        );

        // Consecutive retractions only increment safety_retraction_revision.
        bump_safety_retraction_on(&db, "conv-r").await.unwrap();
        assert_eq!(
            read_on(&db, "conv-r").await.unwrap(),
            ViewClock {
                generation: 1,
                seq: 0,
                safety_retraction_revision: 2,
            }
        );

        // Regular bump and session retirement preserve safety_retraction_revision.
        bump_on(&db, "conv-r").await.unwrap();
        assert_eq!(
            read_on(&db, "conv-r").await.unwrap(),
            ViewClock {
                generation: 1,
                seq: 1,
                safety_retraction_revision: 2,
            }
        );
        retire_session_on(&db, "conv-r", 4).await.unwrap();
        assert_eq!(
            read_on(&db, "conv-r").await.unwrap(),
            ViewClock {
                generation: 2,
                seq: 6,
                safety_retraction_revision: 2,
            }
        );
    }

    #[tokio::test]
    async fn read_rejects_corrupted_clock_values() {
        let db = memory_db().await;
        agent_view_clock::Entity::insert(agent_view_clock::ActiveModel {
            conversation_id: Set("bad-gen".into()),
            generation: Set(0),
            seq: Set(1),
            safety_retraction_revision: Set(0),
        })
        .exec(&db)
        .await
        .unwrap();
        assert!(read_on(&db, "bad-gen").await.is_err());

        agent_view_clock::Entity::insert(agent_view_clock::ActiveModel {
            conversation_id: Set("bad-seq".into()),
            generation: Set(1),
            seq: Set(-1),
            safety_retraction_revision: Set(0),
        })
        .exec(&db)
        .await
        .unwrap();
        assert!(read_on(&db, "bad-seq").await.is_err());

        agent_view_clock::Entity::insert(agent_view_clock::ActiveModel {
            conversation_id: Set("bad-retraction".into()),
            generation: Set(1),
            seq: Set(0),
            safety_retraction_revision: Set(-1),
        })
        .exec(&db)
        .await
        .unwrap();
        assert!(read_on(&db, "bad-retraction").await.is_err());
        assert!(compose_seq(-1, 0).is_err());
        assert!(compose_seq(i64::MAX, 1).is_err());
    }
}
