//! Drive a bounded set of adjustment attempts while scanning for more.
//! The host owns this loop and all attempts, including cancellation.
use super::{ACTIVATED, AgentStoreError, activation_due, request, retry_due, wait_for_scan};
use desk_agent_protocol::AgentError;
use desk_diagnose_core::future::phase;
use futures_util::{StreamExt, stream::FuturesUnordered};
use sea_orm::{
    ColumnTrait, ConnectionTrait, DatabaseConnection, EntityTrait, ExprTrait, QueryFilter,
    QueryOrder, QuerySelect, sea_query::Expr,
};
use std::{collections::BTreeSet, future::Future, pin::Pin};

const CONCURRENCY: usize = 4;
const PAGE_SIZE: u64 = 32;

fn heads_after(after: i64) -> sea_orm::Select<request::Entity> {
    use request::Column;
    let now = jiff::Timestamp::now().as_millisecond();
    request::Entity::find()
        .filter(Column::Id.gt(after))
        .filter(Column::State.eq(ACTIVATED))
        .filter(Column::PendingInputJson.is_not_null())
        .filter(Expr::col(Column::SteeringHeadId).equals(Column::RequestId))
        .filter(retry_due(now))
        .filter(activation_due(now))
        .order_by_asc(Column::Id)
}

pub async fn next_page(
    db: &impl ConnectionTrait,
    after: i64,
    limit: u64,
) -> Result<Vec<request::Model>, AgentStoreError> {
    Ok(heads_after(after).limit(limit).all(db).await?)
}

#[derive(Default, Clone, Copy)]
struct Cursor {
    after: i64,
    upper: Option<i64>,
}

impl Cursor {
    async fn page(
        self,
        db: &DatabaseConnection,
        available: usize,
    ) -> Result<(i64, Vec<request::Model>), AgentStoreError> {
        if let Some(upper) = self.upper {
            let rows = heads_after(self.after)
                .filter(request::Column::Id.lte(upper))
                .limit(PAGE_SIZE)
                .all(db)
                .await?;
            return Ok((upper, rows));
        }
        // A single short page needs no second query. Bound longer passes
        // so continuous inserts cannot starve old promotions.
        let rows = next_page(db, self.after, PAGE_SIZE).await?;
        let last = rows.last().map_or(0, |row| row.id);
        let upper = if rows.len() > available {
            request::Entity::find()
                .select_only()
                .column(request::Column::Id)
                .order_by_desc(request::Column::Id)
                .into_tuple::<i64>()
                .one(db)
                .await?
                .unwrap_or(last)
        } else {
            last
        };
        Ok((upper, rows))
    }
}

type Attempt<'a> = Pin<Box<dyn Future<Output = i64> + 'a>>;

#[derive(Default)]
struct Scanner<'a> {
    cursor: Cursor,
    busy: BTreeSet<i64>,
    running: FuturesUnordered<Attempt<'a>>,
}

impl<'a> Scanner<'a> {
    async fn step<F: Future<Output = Result<(), AgentError>> + 'a>(
        &mut self,
        db: &DatabaseConnection,
        enabled: &impl Fn() -> bool,
        process: &impl Fn(request::Model) -> F,
    ) {
        if self.running.len() == CONCURRENCY {
            let id = self.running.next().await.expect("full adjustment pool");
            self.busy.remove(&id);
        }

        // A row read before an attempt finished may already be stale when
        // the query returns. Reconsider it only on a fresh scan.
        let busy_at_start = self.busy.clone();
        let cursor = self.cursor;
        let available = CONCURRENCY - self.running.len();
        let scan = async {
            wait_for_scan().await;
            if !enabled() {
                return None;
            }
            Some(cursor.page(db, available).await)
        };
        tokio::pin!(scan);
        // The query may need a connection held by a running transaction.
        // Keep polling both and never restart the query on task completion.
        let (upper, rows) = loop {
            tokio::select! {
                Some(id) = self.running.next(), if !self.running.is_empty() => {
                    self.busy.remove(&id);
                }
                result = &mut scan => match result {
                    None => return,
                    Some(Err(_)) => {
                        log::warn!("[main-request] adjustment scan unavailable");
                        return;
                    }
                    Some(Ok(page)) => break page,
                }
            }
        };

        let last_page = rows.len() < PAGE_SIZE as usize;
        let mut rows = rows.into_iter();
        while self.running.len() < CONCURRENCY
            && let Some(row) = rows.next()
        {
            let id = row.id;
            self.cursor.after = id;
            if busy_at_start.contains(&id) {
                continue;
            }
            self.busy.insert(id);
            let work = process(row);
            self.running.push(phase(|| async move {
                if let Err(error) = work.await {
                    log::debug!("[main-request] adjustment deferred: {:?}", error.kind);
                }
                id
            }));
        }
        if self.cursor.after >= upper || (last_page && rows.len() == 0) {
            self.cursor = Cursor::default();
        } else {
            self.cursor.upper = Some(upper);
        }
    }
}

pub async fn run<F: Future<Output = Result<(), AgentError>>>(
    db: &DatabaseConnection,
    enabled: impl Fn() -> bool,
    process: impl Fn(request::Model) -> F,
) {
    let mut scanner = Scanner::default();
    loop {
        scanner.step(db, &enabled, &process).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::main_request::{recovery_heads, steering::notify};
    use sea_orm::{ConnectOptions, Database, Schema, Set, TransactionTrait};
    use std::{cell::RefCell, time::Duration};
    use tokio::{sync::Notify, time::timeout};

    async fn single_connection() -> DatabaseConnection {
        let mut opts = ConnectOptions::new("sqlite::memory:");
        opts.max_connections(1)
            .acquire_timeout(Duration::from_secs(8));
        let db = Database::connect(opts).await.unwrap();
        let schema = Schema::new(db.get_database_backend());
        db.execute(&schema.create_table_from_entity(request::Entity))
            .await
            .unwrap();
        db
    }

    async fn insert(db: &DatabaseConnection, id: i64, steering: bool) {
        let key = id.to_string();
        request::Entity::insert(request::ActiveModel {
            id: Set(id),
            request_id: Set(key.clone()),
            actor_id: Set("owner".to_string()),
            conversation_id: Set("root".to_string()),
            client_message_id: Set(key.clone()),
            submission_sha256: Set("digest".to_string()),
            state: Set(if steering {
                ACTIVATED
            } else {
                crate::main_request::QUEUED
            }
            .into()),
            coordinated: Set(false),
            coordination_attempts: Set(0),
            pending_input_json: Set(Some("{}".to_string())),
            input_revision: Set(steering.then_some(id)),
            steering_head_id: Set(steering.then_some(key)),
            accepted_at_ms: Set(0),
            updated_at_ms: Set(0),
            ..Default::default()
        })
        .exec(db)
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn a_waiting_scan_keeps_the_transaction_owner_running() {
        let db = single_connection().await;
        insert(&db, 1, true).await;
        insert(&db, 2, false).await;
        assert!(recovery_heads(&db, 0, 10).await.unwrap().is_empty());

        let holding = Notify::new();
        let release = Notify::new();
        let process = |_: request::Model| async {
            let txn = db.begin().await.unwrap();
            holding.notify_one();
            release.notified().await;
            request::Entity::update_many()
                .filter(request::Column::Id.eq(1))
                .col_expr(
                    request::Column::PendingInputJson,
                    Expr::value(None::<String>),
                )
                .exec(&txn)
                .await
                .unwrap();
            txn.commit().await.unwrap();
            Ok(())
        };
        let mut scanner = Scanner::default();
        notify();
        scanner.step(&db, &|| true, &process).await;
        tokio::select! {
            () = holding.notified() => {}
            _ = scanner.running.next() => panic!("transaction ended before scan"),
        }
        // The scan notifies the owner immediately before polling the query.
        // The only connection cannot become available until that owner runs.
        notify();
        let start_scan = || {
            release.notify_one();
            true
        };
        timeout(Duration::from_secs(3), async {
            scanner.step(&db, &start_scan, &process).await;
            let ordinary = recovery_heads(&db, 0, 10).await.unwrap();
            assert_eq!(ordinary.len(), 1);
            assert_eq!(ordinary[0].id, 2);
            assert_eq!(ordinary[0].activation_attempts, 0);
        })
        .await
        .expect("scan starved the connection owner");
    }

    #[tokio::test]
    async fn a_full_pool_releases_a_slot_before_the_newer_revision_is_scheduled() {
        let db = single_connection().await;
        for id in 1..=4 {
            insert(&db, id, true).await;
        }
        let entered = std::cell::Cell::new(0);
        let full = Notify::new();
        let pool = &db;
        let process = |row: request::Model| {
            let entered = &entered;
            let full = &full;
            async move {
                entered.set(entered.get() + 1);
                if entered.get() == CONCURRENCY {
                    full.notify_one();
                }
                if row.id == 4 {
                    super::super::run(pool, "root", Some(4), super::super::wait_for_adjustment())
                        .await;
                    Ok(())
                } else {
                    std::future::pending().await
                }
            }
        };
        let mut scanner = Scanner::default();
        notify();
        scanner.step(&db, &|| true, &process).await;
        assert_eq!(scanner.running.len(), CONCURRENCY);
        let promote = async {
            full.notified().await;
            // The running model has already released the recovery payload.
            super::super::run(&db, "root", Some(4), super::super::release_on(&db, None))
                .await
                .unwrap();
            insert(&db, 5, true).await;
            notify();
        };
        timeout(Duration::from_secs(4), async {
            tokio::join!(scanner.step(&db, &|| true, &process), promote);
        })
        .await
        .expect("a blocked call must detect a newer input on its own");
        assert_eq!(scanner.busy, BTreeSet::from([1, 2, 3, 5]));
    }

    #[tokio::test]
    async fn bounded_pass_revisits_a_promoted_row_despite_continuous_inserts() {
        let db = single_connection().await;
        insert(&db, 1, false).await;
        for id in 2..=35 {
            insert(&db, id, true).await;
        }
        let seen = RefCell::new(Vec::new());
        let process = |row: request::Model| {
            seen.borrow_mut().push(row.id);
            std::future::ready(Ok(()))
        };
        let mut scanner = Scanner::default();
        notify();
        scanner.step(&db, &|| true, &process).await;
        assert_eq!(*seen.borrow(), [2, 3, 4, 5]);
        assert_eq!(scanner.cursor.after, 5);
        assert_eq!(scanner.cursor.upper, Some(35));
        request::Entity::update_many()
            .filter(request::Column::Id.eq(1))
            .col_expr(request::Column::State, Expr::value(ACTIVATED))
            .col_expr(request::Column::InputRevision, Expr::value(1_i64))
            .col_expr(request::Column::SteeringHeadId, Expr::value("1"))
            .exec(&db)
            .await
            .unwrap();
        for id in 36..=70 {
            insert(&db, id, true).await;
            notify();
            scanner.step(&db, &|| true, &process).await;
            assert!(scanner.running.len() <= CONCURRENCY);
            if seen.borrow().contains(&1) {
                break;
            }
        }
        assert_eq!(seen.borrow()[..35], (2..=35).chain([1]).collect::<Vec<_>>());
    }

    #[tokio::test]
    async fn gate_and_scan_errors_preserve_the_last_successful_position() {
        let db = single_connection().await;
        let unavailable = Database::connect("sqlite::memory:").await.unwrap();
        let seen = RefCell::new(Vec::new());
        let process = |row: request::Model| {
            seen.borrow_mut().push(row.id);
            std::future::ready(Ok(()))
        };
        let mut scanner = Scanner::default();
        for id in 1..=5 {
            insert(&db, id, true).await;
        }
        notify();
        scanner.step(&db, &|| true, &process).await;
        notify();
        scanner.step(&db, &|| false, &process).await;
        notify();
        scanner.step(&unavailable, &|| true, &process).await;
        assert_eq!(scanner.cursor.after, 4);
        assert_eq!(scanner.cursor.upper, Some(5));
        assert_eq!(*seen.borrow(), [1, 2, 3, 4]);
        notify();
        scanner.step(&db, &|| true, &process).await;
        assert_eq!(*seen.borrow(), [1, 2, 3, 4, 5]);
        assert_eq!(scanner.cursor.after, 0);
    }

    #[tokio::test]
    async fn cancellation_drops_a_blocked_scan_and_rolls_back_the_owner() {
        let db = single_connection().await;
        insert(&db, 1, true).await;
        let holding = Notify::new();
        let process = |_: request::Model| async {
            let txn = db.begin().await.unwrap();
            request::Entity::delete_many().exec(&txn).await.unwrap();
            holding.notify_one();
            std::future::pending().await
        };
        let mut scanner = Scanner::default();
        notify();
        scanner.step(&db, &|| true, &process).await;
        tokio::select! {
            () = holding.notified() => {}
            _ = scanner.running.next() => panic!("transaction unexpectedly ended"),
        }
        notify();
        {
            let enabled = || true;
            let pending = scanner.step(&db, &enabled, &process);
            tokio::pin!(pending);
            assert!(futures_util::poll!(pending).is_pending());
        }
        drop(scanner);
        let rows = timeout(Duration::from_secs(3), next_page(&db, 0, 10))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, 1);
    }
}
