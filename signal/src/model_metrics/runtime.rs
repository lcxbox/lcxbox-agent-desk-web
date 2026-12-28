//! Background-only SQLite initialization and process-local observation handles.

use crate::config::connection::DatabaseConnection;
use std::{
    path::PathBuf,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use desk_diagnose_core::model_observability::{Attribution, ObservationContext, ObservationEvent};
use desk_signal_facade::{
    model::model_metrics::MetricsSettings,
    service::model_metrics::collector::{
        self, AggregateProgress, Collector, MetricsBackend, WriterHealth,
    },
};
use sea_orm::{
    ConnectOptions, ConnectionTrait, Database, DbErr, EntityTrait, QuerySelect, Schema,
    TransactionTrait,
};

use super::{entity::*, store::Store};

static COLLECTOR: OnceLock<Arc<Collector>> = OnceLock::new();
static STORE: OnceLock<Store> = OnceLock::new();

pub fn initialize(config_dir: &str, configuration: std::sync::Arc<crate::config::ConfigContext>) {
    let (collector, receiver) = Collector::channel();
    if COLLECTOR.set(collector.clone()).is_err() {
        return;
    }
    let backend = Arc::new(LocalBackend {
        path: PathBuf::from(config_dir).join("model-metrics.sqlite"),
        creating_current_schema: AtomicBool::new(false),
        configuration,
    });
    tokio::spawn(collector::run(collector, receiver, backend));
}

pub async fn shutdown() {
    if let Some(collector) = COLLECTOR.get() {
        collector.shutdown().await;
    }
}

pub fn state() -> desk_signal_facade::model::model_metrics::ComponentState {
    COLLECTOR.get().map_or(
        desk_signal_facade::model::model_metrics::ComponentState::Initializing,
        |collector| collector.state(),
    )
}

pub fn store() -> Option<&'static Store> {
    STORE.get()
}

pub fn context(attribution: Attribution) -> Option<ObservationContext> {
    COLLECTOR.get()?.context(
        uuid::Uuid::new_v4().to_string(),
        jiff::Timestamp::now().as_millisecond(),
        attribution,
    )
}

/// Already validated, owned facts only. Submission never awaits the writer.
pub fn submit(event: ObservationEvent) {
    use desk_diagnose_core::model_observability::ObservabilitySeam;
    if let Some(collector) = COLLECTOR.get() {
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| collector.submit(event)));
    }
}

struct LocalBackend {
    configuration: std::sync::Arc<crate::config::ConfigContext>,
    path: PathBuf,
    creating_current_schema: AtomicBool,
}

impl LocalBackend {
    async fn connect(&self) -> Result<&'static Store, ()> {
        if let Some(store) = STORE.get() {
            return Ok(store);
        }
        let store = open_current_store(
            &self.path,
            &self.creating_current_schema,
            self.configuration.clone(),
        )
        .await
        .map_err(storage_failure!("open"))?;
        let _ = STORE.set(store);
        STORE.get().ok_or(())
    }
}

macro_rules! metric_tables {
    ($action:ident) => {
        $action!(model_metric_event);
        $action!(model_metric_compact);
        $action!(model_metric_record);
        $action!(model_metric_rollup);
        $action!(model_metric_state);
        $action!(model_metric_health);
    };
}

const ALL_METRICS_TABLES: [&str; 7] = [
    "model_metric_lease",
    "model_metric_event",
    "model_metric_compact",
    "model_metric_record",
    "model_metric_rollup",
    "model_metric_state",
    "model_metric_health",
];

async fn maybe_rebuild_retired_schema(
    write_db: &sea_orm::DatabaseConnection,
    configuration: &std::sync::Arc<crate::config::ConfigContext>,
) -> Result<bool, DbErr> {
    use sea_orm::Statement;
    let state_exists = write_db
        .query_one_raw(Statement::from_string(
            write_db.get_database_backend(),
            "SELECT 1 AS ok FROM sqlite_master WHERE type = 'table' AND name = 'model_metric_state'"
                .to_string(),
        ))
        .await?
        .is_some();
    if !state_exists {
        return Ok(false);
    }
    let version = write_db
        .query_one_raw(Statement::from_string(
            write_db.get_database_backend(),
            "SELECT schema_version FROM model_metric_state WHERE id = 1".to_string(),
        ))
        .await?
        .and_then(|r| r.try_get::<i32>("", "schema_version").ok());
    if !version.is_some_and(|v| (1..super::STORE_SCHEMA_VERSION).contains(&v)) {
        return Ok(false);
    }
    let txn = write_db.begin().await?;
    for table in ALL_METRICS_TABLES {
        txn.execute_raw(Statement::from_string(
            txn.get_database_backend(),
            format!("DROP TABLE IF EXISTS {table}"),
        ))
        .await?;
    }
    txn.commit().await?;
    let init_db = DatabaseConnection::new(write_db.clone(), configuration.clone());
    create_schema(&init_db).await?;
    Ok(true)
}

async fn open_current_store(
    path: &std::path::Path,
    creating_current_schema: &AtomicBool,
    configuration: std::sync::Arc<crate::config::ConfigContext>,
) -> Result<Store, DbErr> {
    let existing = tokio::fs::try_exists(path)
        .await
        .map_err(|error| DbErr::Custom(format!("cannot inspect metrics database: {error}")))?;
    if !existing {
        creating_current_schema.store(true, Ordering::Relaxed);
    }
    let url = format!(
        "sqlite://{}?mode=rwc",
        path.to_string_lossy().replace('\\', "/")
    );
    let mut options = ConnectOptions::new(url.clone());
    options
        .max_connections(1)
        .min_connections(0)
        .connect_timeout(Duration::from_secs(5))
        .acquire_timeout(Duration::from_secs(5))
        .sqlx_logging(false);
    options.map_sqlx_sqlite_opts(|options| {
        options
            .journal_mode(sea_orm::sqlx::sqlite::SqliteJournalMode::Wal)
            .synchronous(sea_orm::sqlx::sqlite::SqliteSynchronous::Normal)
            .busy_timeout(Duration::from_millis(500))
            .pragma("cache_size", "-2048")
            .pragma("wal_autocheckpoint", "256")
            .pragma("journal_size_limit", "1048576")
    });
    let write_db = Database::connect(options).await?;
    if creating_current_schema.load(Ordering::Relaxed) {
        let init_db = DatabaseConnection::new(write_db.clone(), configuration.clone());
        create_schema(&init_db).await?;
    } else if !maybe_rebuild_retired_schema(&write_db, &configuration).await? {
        // Prepare the actual entity projections without scanning any rows.
        // An unchanged version alone cannot detect a missing column.
        macro_rules! check {
            ($entity:ident) => {
                $entity::Entity::find().limit(0).all(&write_db).await?;
            };
        }
        metric_tables!(check);
    }
    let read_url = format!(
        "sqlite://{}?mode=ro",
        path.to_string_lossy().replace('\\', "/")
    );
    let mut read_options = ConnectOptions::new(read_url);
    read_options
        .max_connections(2)
        .min_connections(0)
        .connect_timeout(Duration::from_secs(5))
        .acquire_timeout(Duration::from_secs(5))
        .sqlx_logging(false);
    read_options.map_sqlx_sqlite_opts(|options| {
        options
            .read_only(true)
            .busy_timeout(Duration::from_millis(500))
            .pragma("cache_size", "-2048")
    });
    let read_db = Database::connect(read_options).await?;
    let db = DatabaseConnection::with_read_pool(write_db, Some(read_db), configuration);
    let store = Store::new(db, false, "local".into());
    store
        .initialize_settings(jiff::Timestamp::now().as_millisecond())
        .await?;
    creating_current_schema.store(false, Ordering::Relaxed);
    Ok(store)
}

pub async fn create_schema(db: &DatabaseConnection) -> Result<(), DbErr> {
    let txn = db.begin().await?;
    let backend = txn.get_database_backend();
    let schema = Schema::new(backend);
    macro_rules! create {
        ($entity:ident) => {
            txn.execute(
                schema
                    .create_table_from_entity($entity::Entity)
                    .if_not_exists(),
            )
            .await?;
            for mut index in schema.create_index_from_entity($entity::Entity) {
                txn.execute(index.if_not_exists()).await?;
            }
        };
    }
    metric_tables!(create);
    macro_rules! index {
        ($name:literal, $entity:ident, $($column:ident),+ $(,)?) => {
            txn.execute(&sea_orm::sea_query::Index::create().if_not_exists()
                .name($name).table($entity::Entity)$(.col($entity::Column::$column))+.to_owned()).await?;
        };
    }
    index!(
        "idx_model_metric_rollup_range",
        model_metric_rollup,
        SeriesKind,
        GranularityMs,
        BucketMs
    );
    index!(
        "idx_model_metric_rollup_model",
        model_metric_rollup,
        ModelId,
        SeriesKind,
        GranularityMs,
        BucketMs
    );
    index!(
        "idx_model_metric_rollup_tool",
        model_metric_rollup,
        Tool,
        SeriesKind,
        GranularityMs,
        BucketMs
    );
    index!(
        "idx_model_metric_rollup_runtime",
        model_metric_rollup,
        RuntimeCategory,
        SeriesKind,
        GranularityMs,
        BucketMs
    );
    index!(
        "idx_model_metric_event_pending",
        model_metric_event,
        Applied,
        Binding,
        Id
    );
    index!(
        "idx_model_metric_event_association",
        model_metric_event,
        AssociationPending,
        NextAssociationAtMs,
        AssociationAlias,
        Id
    );
    index!(
        "idx_model_metric_record_unassociated",
        model_metric_record,
        Kind,
        ReceivedAtMs,
        ObjectId
    );
    index!(
        "idx_model_metric_record_session",
        model_metric_record,
        SessionLink,
        StartedAtMs,
        ObjectId
    );
    index!(
        "idx_model_metric_record_page",
        model_metric_record,
        Kind,
        StartedAtMs,
        ObjectId
    );
    index!(
        "idx_model_metric_record_model",
        model_metric_record,
        ModelId,
        Kind,
        StartedAtMs,
        ObjectId
    );
    index!(
        "idx_model_metric_record_retention",
        model_metric_record,
        RetentionPriority,
        StartedAtMs,
        ObjectId
    );
    index!(
        "idx_model_metric_rollup_cleanup",
        model_metric_rollup,
        BucketMs,
        Id
    );
    index!(
        "idx_model_metric_compact_children",
        model_metric_compact,
        CallId,
        Kind,
        ObjectId
    );
    index!(
        "idx_model_metric_compact_cleanup",
        model_metric_compact,
        StartedAtMs,
        ObjectId
    );
    txn.commit().await
}

#[async_trait::async_trait]
impl MetricsBackend for LocalBackend {
    async fn settings(&self) -> Result<MetricsSettings, ()> {
        Ok(self.configuration.read().await.model_metrics.clone())
    }
    async fn persist(&self, events: &[ObservationEvent], now: i64) -> Result<u32, ()> {
        MetricsBackend::persist(self.connect().await?, events, now).await
    }
    async fn persist_runtime_rollups(
        &self,
        batch: &[desk_signal_facade::service::model_metrics::runtime_accumulator::RuntimeBucketBatch],
        now: i64,
    ) -> Result<u32, ()> {
        MetricsBackend::persist_runtime_rollups(self.connect().await?, batch, now).await
    }
    async fn refresh_watermarks(&self, now: i64) -> Result<(), ()> {
        MetricsBackend::refresh_watermarks(self.connect().await?, now).await
    }
    async fn aggregate(&self, now: i64) -> Result<AggregateProgress, ()> {
        MetricsBackend::aggregate(self.connect().await?, now).await
    }
    async fn cleanup(&self, now: i64) -> Result<(), ()> {
        let store = self.connect().await?;
        MetricsBackend::cleanup(store, now).await?;
        // File allocation includes the WAL; a missing or unreadable sample stays
        // unavailable instead of being replaced by the logical quota charge.
        if let Ok(main) = tokio::fs::metadata(&self.path).await {
            let mut wal_path = self.path.as_os_str().to_owned();
            wal_path.push("-wal");
            let wal = match tokio::fs::metadata(PathBuf::from(wal_path)).await {
                Ok(value) => Some(value.len()),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Some(0),
                Err(_) => None,
            };
            if let Some(bytes) = wal
                .and_then(|wal| main.len().checked_add(wal))
                .and_then(|value| i64::try_from(value).ok())
            {
                let _ = store
                    .record_physical_allocation(bytes, now)
                    .await
                    .map_err(storage_failure!("record allocation"));
            }
        }
        Ok(())
    }
    async fn report(&self, health: &WriterHealth) -> Result<(), ()> {
        MetricsBackend::report(self.connect().await?, health).await
    }
}

#[cfg(test)]
mod tests;
