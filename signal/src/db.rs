use crate::config::connection::DatabaseConnection;
use sea_orm::sea_query::Index;
use sea_orm::{
    ConnectOptions, ConnectionTrait, Database, DbErr, EntityTrait, FromQueryResult, Schema,
    Statement, TransactionTrait,
};
use std::collections::HashSet;
use std::path::Path;
#[cfg(windows)]
use std::path::PathBuf;
use std::time::Duration;
use tokio::sync::OnceCell;

use crate::entity::{
    agent_action_item, agent_approval_delegation, agent_approval_review, agent_approval_trace,
    agent_approval_trace_part, agent_capability_dispatch_outbox, agent_capability_grant,
    agent_exec_task, agent_goal_open_request, agent_goal_run, agent_grant_reservation,
    agent_run_event, agent_session, device_code, host_remote_access_state, model_egress_receipt,
    turn_usage,
};
use crate::error::DeskSignalError;
use sea_orm::sqlx::sqlite::{SqliteJournalMode, SqliteSynchronous};

/// Begin a write-capable SQLite transaction before establishing any read snapshot.
/// The entity must already exist; no row is changed and row triggers do not fire.
/// Keep device/network I/O outside the transaction. Pure reads should use begin().
#[track_caller]
pub(crate) fn begin_write<E: EntityTrait>(
    db: &DatabaseConnection,
    _entity: E,
) -> impl std::future::Future<Output = Result<crate::config::connection::DatabaseTransaction, DbErr>>
+ Send
+ '_ {
    let caller = std::panic::Location::caller();
    async move {
        let mut txn = reserve_writer::<E>(db).await?;
        txn.name_holder(caller);
        Ok(txn)
    }
}

async fn reserve_writer<E: EntityTrait>(
    db: &DatabaseConnection,
) -> Result<crate::config::connection::DatabaseTransaction, DbErr> {
    use sea_orm::{Iterable, PrimaryKeyToColumn, QueryFilter};
    let column = E::PrimaryKey::iter()
        .next()
        .ok_or_else(|| DbErr::Custom("write transaction entity has no primary key".into()))?
        .into_column();
    let txn = db.begin().await?;
    // SeaORM's SQLite begin is deferred. Reserve the WAL writer with a zero-row
    // UPDATE so busy_timeout applies before any snapshot can become stale.
    if let Err(error) = E::update_many()
        .col_expr(column, sea_orm::sea_query::Expr::col(column))
        .filter(sea_orm::sea_query::Expr::cust("0 = 1"))
        .exec(&txn)
        .await
    {
        txn.rollback().await.ok();
        return Err(error);
    }
    Ok(txn)
}

static DB_CONN: OnceCell<DatabaseConnection> = OnceCell::const_new();

pub(crate) fn path_to_sqlite_url(path: &Path) -> String {
    // let abs_path = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());

    let path_str = path.to_string_lossy();
    let stripped_path = path_str.strip_prefix(r"\\?\").unwrap_or(&path_str);

    // Convert Windows backslash to URL slash
    let normalized_path = stripped_path.replace("\\", "/");

    // URL encode the path
    format!("sqlite://{}?mode=rwc", normalized_path)
}

/// Stage 3 grant reservation/dispatch facts require a local filesystem whose
/// lock and flush semantics are under this host's control. SQLite WAL on UNC,
/// mapped network drives or removable media is not an OSS durability boundary.
fn validate_signal_db_location(path: &Path) -> Result<(), DbErr> {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|error| DbErr::Custom(format!("resolve signal database directory: {error}")))?
            .join(path)
    };
    validate_signal_db_location_platform(&absolute)
}

#[cfg(windows)]
fn validate_signal_db_location_platform(path: &Path) -> Result<(), DbErr> {
    use std::os::windows::ffi::OsStrExt;
    use std::path::{Component, Prefix};
    use windows::Win32::Storage::FileSystem::{GetDriveTypeW, GetVolumeInformationW};
    use windows::core::PCWSTR;

    const DRIVE_FIXED: u32 = 3;
    let prefix = path
        .components()
        .next()
        .ok_or_else(|| DbErr::Custom("signal database path has no Windows volume prefix".into()))?;
    let root = match prefix {
        Component::Prefix(prefix) => match prefix.kind() {
            Prefix::Disk(letter) | Prefix::VerbatimDisk(letter) => {
                PathBuf::from(format!("{}:\\", char::from(letter)))
            }
            Prefix::UNC(..)
            | Prefix::VerbatimUNC(..)
            | Prefix::DeviceNS(..)
            | Prefix::Verbatim(..) => {
                return Err(DbErr::Custom(
                    "signal database must not use a UNC, network-share or device path".into(),
                ));
            }
        },
        _ => {
            return Err(DbErr::Custom(
                "signal database path is not rooted on a local Windows volume".into(),
            ));
        }
    };
    let mut wide = root.as_os_str().encode_wide().collect::<Vec<_>>();
    wide.push(0);
    // SAFETY: `wide` is a live, NUL-terminated UTF-16 root path for the duration
    // of the call. GetDriveTypeW neither retains nor mutates the buffer.
    let drive_type = unsafe { GetDriveTypeW(PCWSTR(wide.as_ptr())) };
    if drive_type != DRIVE_FIXED {
        return Err(DbErr::Custom(format!(
            "signal database requires a fixed local Windows volume; drive type {drive_type} is unsupported"
        )));
    }
    let mut filesystem_name = [0_u16; 64];
    // SAFETY: both buffers remain live for the call, and the root is the same
    // NUL-terminated local volume root already validated by GetDriveTypeW.
    unsafe {
        GetVolumeInformationW(
            PCWSTR(wide.as_ptr()),
            None,
            None,
            None,
            None,
            Some(&mut filesystem_name),
        )
        .map_err(|error| DbErr::Custom(format!("query signal database volume: {error}")))?;
    }
    let filesystem_name = String::from_utf16_lossy(
        &filesystem_name[..filesystem_name
            .iter()
            .position(|unit| *unit == 0)
            .unwrap_or(filesystem_name.len())],
    );
    if !supported_windows_signal_db_filesystem(&filesystem_name) {
        return Err(DbErr::Custom(format!(
            "signal database requires an explicitly supported local filesystem (NTFS or ReFS); {filesystem_name:?} is unsupported"
        )));
    }
    Ok(())
}

#[cfg(windows)]
fn supported_windows_signal_db_filesystem(name: &str) -> bool {
    name.eq_ignore_ascii_case("NTFS") || name.eq_ignore_ascii_case("ReFS")
}

#[cfg(not(windows))]
fn validate_signal_db_location_platform(_path: &Path) -> Result<(), DbErr> {
    Ok(())
}

/// One pooled connection serializes this instance's SQLite writers before a
/// read snapshot is opened. It also covers SeaORM autocommit/RETURNING writes.
fn sqlite_connection_options(url: String) -> ConnectOptions {
    let mut options = ConnectOptions::new(url);
    options
        .max_connections(1)
        .min_connections(1)
        .connect_timeout(Duration::from_secs(8))
        .sqlx_logging(false);
    options.map_sqlx_sqlite_opts(|options| {
        options
            .journal_mode(SqliteJournalMode::Wal)
            .synchronous(SqliteSynchronous::Full)
            .foreign_keys(true)
            .busy_timeout(Duration::from_secs(5))
    });
    options
}

pub(crate) fn sqlite_read_connection_options(url: &str) -> ConnectOptions {
    let read_url = url
        .replace("?mode=rwc", "?mode=ro")
        .replace("&mode=rwc", "&mode=ro");
    let mut options = ConnectOptions::new(read_url);
    options
        .max_connections(4)
        .min_connections(1)
        .connect_timeout(Duration::from_secs(8))
        .sqlx_logging(false);
    options.map_sqlx_sqlite_opts(|options| {
        options
            .read_only(true)
            .foreign_keys(true)
            .busy_timeout(Duration::from_secs(5))
    });
    options
}

/// Initialize database connection and return it.
pub async fn init_db(
    config_dir: &str,
    configuration: std::sync::Arc<crate::config::ConfigContext>,
) -> Result<&'static DatabaseConnection, DeskSignalError> {
    DB_CONN
        .get_or_try_init(|| async {
            let db_path = Path::new(config_dir).join("desk_signal.db");
            validate_signal_db_location(&db_path)?;

            let db_url = path_to_sqlite_url(&db_path);
            log::info!("Connecting to SQLite database at {}", db_url);

            let opt = sqlite_connection_options(db_url.clone());
            let writer = Database::connect(opt).await?;
            let verify_conn = DatabaseConnection::new(writer.clone(), configuration.clone());
            verify_sqlite_durability(&verify_conn).await?;
            let reader = Database::connect(sqlite_read_connection_options(&db_url)).await?;
            let db = DatabaseConnection::with_read_pool(writer, Some(reader), configuration);

            initialize_schema(&db).await?;
            let recovery_now = u64::try_from(jiff::Timestamp::now().as_millisecond())
                .map_err(|_| DbErr::Custom("system clock is before Unix epoch".into()))?;
            let uncertain = crate::capability_grant_store::SignalCapabilityGrantStore::new(
                db.clone(),
            )
            .recover_unfinished_dispatches_after_restart(recovery_now)
            .await?;
            if uncertain > 0 {
                log::warn!(
                    "recovered {uncertain} capability dispatch intent(s) as outcome unknown; automatic retry is forbidden"
                );
            }
            tokio::spawn(crate::approval_trace::Store::new(db.clone()).run_maintenance());
            crate::agent_exec_store::start_completion_publisher(db.clone());
            crate::agent_background_task_store::start_completion_publisher(db.clone());
            actix_web::rt::spawn(
                crate::agent_subagent_store::SubAgentStore::new(db.clone()).run_usage_reconciler(),
            );
            actix_web::rt::spawn(
                crate::schedule_store::ScheduleStore::new(db.clone())
                    .run_calendar_materializer(),
            );

            Ok(db)
        })
        .await
}

const SIGNAL_SCHEMA_VERSION: i32 = 82;
const SCHEMA_LOCK_TABLE: &str = "signal_schema_init_lock";
const LEGACY_SCHEMA_LOCK_TABLE: &str = "signal_schema_migration_lock";

#[derive(Debug, FromQueryResult)]
struct NameRow {
    name: String,
}

#[derive(Debug, FromQueryResult)]
struct UserVersionRow {
    user_version: i32,
}

/// Initialize or validate the signal database under a SQLite write lock.
pub(crate) async fn initialize_schema(db: &DatabaseConnection) -> Result<(), DbErr> {
    // Creating and touching this one-row table is the SeaORM equivalent of
    // BEGIN IMMEDIATE: the transaction obtains SQLite's write reservation before
    // reading schema state, so two startup processes cannot both classify v0.
    db.execute_unprepared(&format!(
        "CREATE TABLE IF NOT EXISTS {SCHEMA_LOCK_TABLE} (id INTEGER PRIMARY KEY CHECK (id = 1)); \
         INSERT OR IGNORE INTO {SCHEMA_LOCK_TABLE}(id) VALUES (1);"
    ))
    .await?;
    let txn = db.begin().await?;
    txn.execute_unprepared(&format!(
        "UPDATE {SCHEMA_LOCK_TABLE} SET id = id WHERE id = 1"
    ))
    .await?;

    let version = query_user_version(&txn).await?;
    let tables = application_tables(&txn).await?;
    if version == 0 && tables.is_empty() {
        create_latest_schema(&txn).await?;
    } else {
        if version != SIGNAL_SCHEMA_VERSION {
            return Err(DbErr::Custom(format!(
                "unsupported signal database schema version {version}; expected {SIGNAL_SCHEMA_VERSION}; automatic migration is not supported"
            )));
        }
        validate_latest_schema(&txn, &application_tables(&txn).await?).await?;
    }
    txn.execute_unprepared(&format!("PRAGMA user_version = {SIGNAL_SCHEMA_VERSION}"))
        .await?;
    txn.commit().await?;
    Ok(())
}

async fn create_latest_schema<C: ConnectionTrait + crate::config::ConfigConnection>(
    db: &C,
) -> Result<(), DbErr> {
    let schema = Schema::new(db.get_database_backend());
    create_schedule_schema(db).await?;
    create_entity(db, &schema, device_code::Entity).await?;
    create_entity(db, &schema, turn_usage::Entity).await?;
    create_latest_probe_observation(db).await?;
    create_latest_approval_model_probe_observation(db).await?;
    create_entity(db, &schema, host_remote_access_state::Entity).await?;
    create_entity(db, &schema, agent_session::Entity).await?;
    create_entity(
        db,
        &schema,
        crate::entity::agent_session_history_chunk::Entity,
    )
    .await?;
    create_entity(db, &schema, crate::entity::agent_origin::Entity).await?;
    create_entity(db, &schema, crate::entity::agent_history::Entity).await?;
    create_entity(
        db,
        &schema,
        crate::entity::agent_history_conversation::Entity,
    )
    .await?;
    create_entity(db, &schema, crate::entity::agent_history_coverage::Entity).await?;
    create_entity(db, &schema, crate::entity::agent_memory::Entity).await?;
    create_entity(db, &schema, crate::entity::agent_memory_source::Entity).await?;
    create_entity(db, &schema, crate::entity::agent_memory_revision::Entity).await?;
    create_entity(db, &schema, crate::entity::agent_memory_use::Entity).await?;

    create_entity(db, &schema, crate::entity::agent_memory_commit::Entity).await?;

    create_entity(db, &schema, crate::entity::agent_memory_tombstone::Entity).await?;
    create_entity(db, &schema, crate::entity::agent_search_document::Entity).await?;
    create_entity(db, &schema, crate::entity::agent_search_term::Entity).await?;
    create_entity(db, &schema, crate::entity::agent_source_use::Entity).await?;
    create_entity(db, &schema, crate::entity::agent_citation::Entity).await?;
    create_entity(db, &schema, crate::entity::agent_quota::Entity).await?;
    create_entity(db, &schema, crate::entity::agent_runtime::Entity).await?;
    create_entity(db, &schema, crate::entity::agent_device_roster::Entity).await?;
    create_entity(db, &schema, crate::entity::agent_main_request::Entity).await?;
    create_entity(db, &schema, crate::entity::agent_snapshot_input::Entity).await?;
    create_entity(db, &schema, crate::entity::agent_snapshot_root::Entity).await?;
    create_entity(db, &schema, crate::entity::agent_secret::Entity).await?;
    create_entity(db, &schema, crate::entity::agent_upload::Entity).await?;
    create_entity(db, &schema, crate::entity::agent_issue_reply::Entity).await?;
    create_entity(db, &schema, crate::entity::agent_issue_subscription::Entity).await?;
    create_entity(db, &schema, crate::entity::agent_issue_admission::Entity).await?;
    create_entity(db, &schema, crate::entity::agent_issue_event::Entity).await?;
    create_entity(db, &schema, crate::entity::agent_issue_source::Entity).await?;
    create_entity(db, &schema, crate::entity::agent_skill::Entity).await?;
    create_entity(db, &schema, crate::entity::agent_skill_version::Entity).await?;
    create_entity(db, &schema, crate::entity::agent_skill_asset::Entity).await?;
    create_entity(db, &schema, crate::entity::agent_skill_fetch::Entity).await?;
    create_entity(db, &schema, crate::entity::agent_skill_scope::Entity).await?;
    create_entity(db, &schema, crate::entity::agent_skill_proposal::Entity).await?;
    create_entity(db, &schema, crate::entity::agent_skill_scan::Entity).await?;
    create_entity(db, &schema, crate::entity::agent_owner_question::Entity).await?;
    create_entity(db, &schema, crate::entity::agent_decision_resume::Entity).await?;
    create_entity(db, &schema, crate::entity::agent_retrieval_query::Entity).await?;
    create_entity(db, &schema, crate::entity::agent_read_projection::Entity).await?;
    create_entity(db, &schema, crate::entity::agent_data_authorization::Entity).await?;
    create_entity(db, &schema, crate::entity::agent_source_suppression::Entity).await?;
    create_entity(db, &schema, crate::entity::agent_model_output::Entity).await?;
    create_entity(db, &schema, crate::entity::agent_model_input_item::Entity).await?;
    create_entity(db, &schema, crate::entity::agent_control_receipt::Entity).await?;
    create_entity(db, &schema, crate::entity::agent_device_binding::Entity).await?;
    create_entity(db, &schema, crate::entity::agent_delegation_group::Entity).await?;
    create_entity(db, &schema, crate::entity::agent_subagent::Entity).await?;
    create_entity(db, &schema, crate::entity::agent_subagent_task::Entity).await?;
    create_entity(db, &schema, crate::entity::agent_subagent_mailbox::Entity).await?;
    create_entity(
        db,
        &schema,
        crate::entity::agent_delegation_reservation::Entity,
    )
    .await?;
    create_subagent_indexes(db).await?;
    create_entity(db, &schema, agent_goal_run::Entity).await?;
    create_entity(db, &schema, agent_goal_open_request::Entity).await?;
    create_entity(db, &schema, agent_approval_delegation::Entity).await?;
    create_entity(db, &schema, agent_approval_review::Entity).await?;
    create_entity(db, &schema, crate::entity::agent_approval_attempt::Entity).await?;
    create_entity(db, &schema, agent_approval_trace::Entity).await?;
    create_entity(db, &schema, agent_approval_trace_part::Entity).await?;
    create_entity(db, &schema, crate::entity::agent_attachment::Entity).await?;
    create_entity(
        db,
        &schema,
        crate::entity::agent_file_recovery_cleanup::Entity,
    )
    .await?;
    create_entity(
        db,
        &schema,
        crate::entity::agent_file_recovery_scope::Entity,
    )
    .await?;
    create_entity(db, &schema, agent_exec_task::Entity).await?;
    create_entity(db, &schema, agent_action_item::Entity).await?;
    create_entity(db, &schema, agent_capability_grant::Entity).await?;
    create_entity(db, &schema, agent_grant_reservation::Entity).await?;
    create_entity(db, &schema, agent_capability_dispatch_outbox::Entity).await?;
    create_entity(db, &schema, model_egress_receipt::Entity).await?;
    create_entity(db, &schema, agent_run_event::Entity).await?;
    db.execute_unprepared(
        "CREATE INDEX IF NOT EXISTS idx_agent_run_event_permission_proposal ON agent_run_event (actor_id, id) WHERE kind = 'permission_requested'",
    ).await?;

    create_entity(db, &schema, crate::entity::agent_permission_resume::Entity).await?;
    create_entity(db, &schema, crate::entity::agent_view_clock::Entity).await?;
    // Cross-table agent indexes require the native receipt table above.
    create_agent_data_indexes(db).await?;

    for index in [
        Index::create()
            .if_not_exists()
            .name("idx_turn_usage_hour")
            .table(turn_usage::Entity)
            .col(turn_usage::Column::HourBucket)
            .to_owned(),
        Index::create()
            .if_not_exists()
            .name("idx-agent-exec-task-delivery")
            .table(agent_exec_task::Entity)
            .col(agent_exec_task::Column::DeliveryState)
            .col(agent_exec_task::Column::Status)
            .to_owned(),
        Index::create()
            .if_not_exists()
            .name("idx_agent_exec_task_cancel")
            .table(agent_exec_task::Entity)
            .col(agent_exec_task::Column::Status)
            .col(agent_exec_task::Column::CancelRequestedAt)
            .col(agent_exec_task::Column::Id)
            .to_owned(),
        Index::create()
            .if_not_exists()
            .unique()
            .name("idx-model-egress-export-call")
            .table(model_egress_receipt::Entity)
            .col(model_egress_receipt::Column::ExportAuthorizationId)
            .col(model_egress_receipt::Column::ModelCallOrdinal)
            .to_owned(),
        Index::create()
            .if_not_exists()
            .unique()
            .name("idx-agent-run-event-sequence")
            .table(agent_run_event::Entity)
            .col(agent_run_event::Column::RunId)
            .col(agent_run_event::Column::EventSeq)
            .to_owned(),
        Index::create()
            .if_not_exists()
            .name("idx-agent-run-event-input")
            .table(agent_run_event::Entity)
            .col(agent_run_event::Column::RunId)
            .col(agent_run_event::Column::Kind)
            .col(agent_run_event::Column::InputSeq)
            .to_owned(),
    ] {
        db.execute(&index).await?;
    }
    db.execute_unprepared(
        "CREATE UNIQUE INDEX IF NOT EXISTS uq_agent_goal_run_live_conversation \
         ON agent_goal_run (conversation_id) \
         WHERE status NOT IN ('completed', 'failed', 'cancelled')",
    )
    .await?;
    db.execute_unprepared(
        "CREATE UNIQUE INDEX IF NOT EXISTS uq_agent_goal_run_running_owner \
         ON agent_goal_run (actor_id) WHERE status = 'running'",
    )
    .await?;
    db.execute_unprepared(
        "CREATE UNIQUE INDEX IF NOT EXISTS uq_agent_goal_run_running_device \
         ON agent_goal_run (device_id) WHERE status = 'running'",
    )
    .await?;
    db.execute_unprepared(
        "CREATE INDEX IF NOT EXISTS idx_agent_goal_run_queue \
         ON agent_goal_run (status, next_attempt_at, updated_at, id)",
    )
    .await?;
    db.execute_unprepared(
        "CREATE INDEX IF NOT EXISTS idx_agent_goal_run_status_deadline \
         ON agent_goal_run (status, absolute_deadline, id)",
    )
    .await?;
    db.execute_unprepared(
        "CREATE UNIQUE INDEX IF NOT EXISTS uq_agent_goal_open_request_pending \
         ON agent_goal_open_request (conversation_id) WHERE status = 'pending'",
    )
    .await?;
    db.execute_unprepared(
        "CREATE UNIQUE INDEX IF NOT EXISTS uq_agent_approval_delegation_active \
         ON agent_approval_delegation (conversation_id) WHERE status = 'active'",
    )
    .await?;
    db.execute_unprepared(
        "CREATE INDEX IF NOT EXISTS idx_agent_approval_review_claim \
         ON agent_approval_review (status, lease_deadline, expires_at, id)",
    )
    .await?;
    db.execute_unprepared(
        "CREATE INDEX IF NOT EXISTS idx_agent_approval_review_usage \
         ON agent_approval_review (usage_settlement_state, usage_reconcile_at_ms, id)",
    )
    .await?;
    Ok(())
}

async fn create_subagent_indexes<C: ConnectionTrait + crate::config::ConfigConnection>(
    db: &C,
) -> Result<(), DbErr> {
    use crate::entity::{
        agent_delegation_reservation as reservation, agent_subagent as subagent,
        agent_subagent_mailbox as mailbox, agent_subagent_task as task,
    };
    use sea_orm::sea_query::Index;
    for index in [
        Index::create()
            .if_not_exists()
            .name("idx_delegation_usage_pending")
            .table(reservation::Entity)
            .col(reservation::Column::State)
            .col(reservation::Column::OperationKind)
            .col(reservation::Column::Id)
            .to_owned(),
        Index::create()
            .if_not_exists()
            .name("idx_subagent_root")
            .table(subagent::Entity)
            .col(subagent::Column::RootConversationId)
            .col(subagent::Column::DeletedAtMs)
            .col(subagent::Column::Id)
            .to_owned(),
        Index::create()
            .if_not_exists()
            .name("idx_subagent_task_subagent_state")
            .table(task::Entity)
            .col(task::Column::SubagentId)
            .col(task::Column::State)
            .col(task::Column::Id)
            .to_owned(),
        Index::create()
            .if_not_exists()
            .name("idx_subagent_task_root_group")
            .table(task::Entity)
            .col(task::Column::RootConversationId)
            .col(task::Column::GroupId)
            .col(task::Column::State)
            .to_owned(),
        Index::create()
            .if_not_exists()
            .name("idx_subagent_task_unread")
            .table(task::Entity)
            .col(task::Column::SubagentId)
            .col(task::Column::OwnerReadAtMs)
            .col(task::Column::EndedSeq)
            .to_owned(),
        Index::create()
            .if_not_exists()
            .name("idx_subagent_mailbox_subagent_pending")
            .table(mailbox::Entity)
            .col(mailbox::Column::SubagentId)
            .col(mailbox::Column::Direction)
            .col(mailbox::Column::ConsumedAtMs)
            .col(mailbox::Column::Id)
            .to_owned(),
        Index::create()
            .if_not_exists()
            .name("idx_subagent_mailbox_root_pending")
            .table(mailbox::Entity)
            .col(mailbox::Column::RootConversationId)
            .col(mailbox::Column::Direction)
            .col(mailbox::Column::ConsumedAtMs)
            .col(mailbox::Column::Id)
            .to_owned(),
    ] {
        db.execute(&index).await?;
    }
    Ok(())
}

async fn create_latest_probe_observation<C: ConnectionTrait + crate::config::ConfigConnection>(
    db: &C,
) -> Result<(), DbErr> {
    db.execute_unprepared(
        "CREATE TABLE model_probe_observation (\
           model_provider_id INTEGER PRIMARY KEY NOT NULL CHECK (model_provider_id = 1),\
           connection_revision INTEGER NOT NULL CHECK (connection_revision >= 1),\
           profile_revision INTEGER NOT NULL CHECK (profile_revision >= 1),\
           tested_at TEXT NOT NULL, reasoning_observed INTEGER NULL,\
           reasoning_tokens INTEGER NULL CHECK (reasoning_tokens IS NULL OR reasoning_tokens >= 0),\
           stop_reason TEXT NULL,\
           validated_capabilities TEXT NOT NULL CHECK (json_valid(validated_capabilities) AND json_type(validated_capabilities) = 'object'),\
           config_instance TEXT NOT NULL\
         )",
    )
    .await?;
    Ok(())
}

async fn create_latest_approval_model_probe_observation<
    C: ConnectionTrait + crate::config::ConfigConnection,
>(
    db: &C,
) -> Result<(), DbErr> {
    db.execute_unprepared(
        "CREATE TABLE approval_model_probe_observation (\
           approval_model_provider_id INTEGER PRIMARY KEY NOT NULL CHECK (approval_model_provider_id = 1),\
           connection_revision INTEGER NOT NULL CHECK (connection_revision >= 1),\
           profile_revision INTEGER NOT NULL CHECK (profile_revision >= 1),\
           configuration_revision INTEGER NOT NULL CHECK (configuration_revision >= 1),\
           tested_at TEXT NOT NULL, reasoning_observed INTEGER NULL,\
           reasoning_tokens INTEGER NULL CHECK (reasoning_tokens IS NULL OR reasoning_tokens >= 0),\
           stop_reason TEXT NULL,\
           validated_capabilities TEXT NOT NULL CHECK (json_valid(validated_capabilities) AND json_type(validated_capabilities) = 'object'),\
           config_instance TEXT NOT NULL\
         )",
    )
    .await?;
    Ok(())
}

async fn verify_sqlite_durability(db: &DatabaseConnection) -> Result<(), DbErr> {
    let backend = db.get_database_backend();
    let pragma = |name: &str| Statement::from_string(backend, format!("PRAGMA {name}"));
    let journal: String = db
        .query_one_raw(pragma("journal_mode"))
        .await?
        .ok_or_else(|| DbErr::Custom("SQLite did not report journal_mode".into()))?
        .try_get("", "journal_mode")?;
    let synchronous: i64 = db
        .query_one_raw(pragma("synchronous"))
        .await?
        .ok_or_else(|| DbErr::Custom("SQLite did not report synchronous".into()))?
        .try_get("", "synchronous")?;
    let foreign_keys: i64 = db
        .query_one_raw(pragma("foreign_keys"))
        .await?
        .ok_or_else(|| DbErr::Custom("SQLite did not report foreign_keys".into()))?
        .try_get("", "foreign_keys")?;
    let busy_timeout: i64 = db
        .query_one_raw(pragma("busy_timeout"))
        .await?
        .ok_or_else(|| DbErr::Custom("SQLite did not report busy_timeout".into()))?
        .try_get("", "timeout")?;
    let quick_check = db.query_all_raw(pragma("quick_check")).await?;
    let quick_check = quick_check
        .iter()
        .map(|row| row.try_get::<String>("", "quick_check"))
        .collect::<Result<Vec<_>, _>>()?;
    if !journal.eq_ignore_ascii_case("wal")
        || synchronous != 2
        || foreign_keys != 1
        || busy_timeout < 5_000
    {
        return Err(DbErr::Custom(format!(
            "unsafe SQLite durability settings: journal_mode={}, synchronous={}, foreign_keys={}, busy_timeout={}",
            journal, synchronous, foreign_keys, busy_timeout
        )));
    }
    if quick_check.as_slice() != ["ok"] {
        return Err(DbErr::Custom(format!(
            "SQLite quick_check failed: {}",
            quick_check.join("; ")
        )));
    }
    Ok(())
}

async fn validate_latest_schema<C: ConnectionTrait + crate::config::ConfigConnection>(
    db: &C,
    tables: &HashSet<String>,
) -> Result<(), DbErr> {
    use sea_orm::{EntityName, Iterable, sea_query::Iden};
    let mut remaining = tables.clone();
    // The old SQLite write lock carries no application data or schema version.
    remaining.remove(LEGACY_SCHEMA_LOCK_TABLE);
    macro_rules! check_entity {
        ($module:ident) => {{
            let table = crate::entity::$module::Entity.table_name();
            if !remaining.remove(table) {
                return Err(DbErr::Custom(format!("signal schema is missing {table}")));
            }
            let columns = table_columns(db, table).await?;
            for column in crate::entity::$module::Column::iter() {
                let name = column.to_string();
                if !columns.contains(&name) {
                    return Err(DbErr::Custom(format!(
                        "signal schema is missing {table}.{name}"
                    )));
                }
            }
        }};
    }
    check_entity!(device_code);
    check_entity!(turn_usage);
    check_entity!(model_probe_observation);
    check_entity!(approval_model_probe_observation);
    check_entity!(host_remote_access_state);
    check_entity!(agent_session);
    check_entity!(agent_view_clock);
    check_entity!(agent_origin);
    check_entity!(agent_history);
    check_entity!(agent_history_conversation);
    check_entity!(agent_history_coverage);
    check_entity!(agent_memory);
    check_entity!(agent_memory_source);
    check_entity!(agent_memory_revision);
    check_entity!(agent_memory_use);
    check_entity!(agent_memory_commit);
    check_entity!(agent_memory_tombstone);
    check_entity!(agent_search_document);
    check_entity!(agent_search_term);
    check_entity!(agent_source_use);
    check_entity!(agent_citation);
    check_entity!(agent_quota);
    check_entity!(agent_runtime);
    check_entity!(agent_device_roster);
    check_entity!(agent_main_request);
    check_entity!(agent_snapshot_input);
    check_entity!(agent_snapshot_root);
    check_entity!(agent_secret);
    check_entity!(agent_upload);
    check_entity!(agent_issue_reply);
    check_entity!(agent_issue_subscription);
    check_entity!(agent_issue_admission);
    check_entity!(agent_issue_event);
    check_entity!(agent_issue_source);
    check_entity!(agent_skill);
    check_entity!(agent_skill_version);
    check_entity!(agent_skill_scope);
    check_entity!(agent_skill_proposal);
    check_entity!(agent_skill_scan);
    check_entity!(agent_decision_resume);
    check_entity!(agent_owner_question);
    check_entity!(agent_retrieval_query);
    check_entity!(agent_read_projection);
    check_entity!(agent_data_authorization);
    check_entity!(agent_source_suppression);
    check_entity!(agent_model_output);
    check_entity!(agent_model_input_item);
    check_entity!(agent_control_receipt);
    check_entity!(agent_device_binding);
    check_entity!(agent_delegation_group);
    check_entity!(agent_subagent);
    check_entity!(agent_subagent_task);
    check_entity!(agent_subagent_mailbox);
    check_entity!(agent_delegation_reservation);
    check_entity!(agent_goal_run);
    check_entity!(agent_goal_open_request);
    check_entity!(agent_approval_delegation);
    check_entity!(agent_approval_review);
    check_entity!(agent_approval_attempt);
    check_entity!(agent_approval_trace);
    check_entity!(agent_approval_trace_part);
    check_entity!(agent_attachment);
    check_entity!(agent_skill_asset);
    check_entity!(agent_skill_fetch);
    check_entity!(agent_file_recovery_cleanup);
    check_entity!(agent_file_recovery_scope);
    check_entity!(agent_exec_task);
    check_entity!(agent_action_item);
    check_entity!(agent_capability_grant);
    check_entity!(agent_grant_reservation);
    check_entity!(agent_capability_dispatch_outbox);
    check_entity!(model_egress_receipt);
    check_entity!(agent_run_event);
    check_entity!(agent_permission_resume);
    check_entity!(agent_schedule);
    check_entity!(agent_schedule_run);
    check_entity!(agent_task_budget_reservation);
    check_entity!(agent_session_history_chunk);
    if !remaining.is_empty() {
        return Err(DbErr::Custom(format!(
            "signal schema has unexpected tables: {remaining:?}"
        )));
    }
    Ok(())
}

async fn create_schedule_schema<C: ConnectionTrait + crate::config::ConfigConnection>(
    db: &C,
) -> Result<(), DbErr> {
    use crate::entity::{agent_schedule, agent_schedule_run};
    let schema = Schema::new(db.get_database_backend());
    create_entity(db, &schema, agent_schedule::Entity).await?;
    create_entity(db, &schema, agent_schedule_run::Entity).await?;
    create_entity(
        db,
        &schema,
        crate::entity::agent_task_budget_reservation::Entity,
    )
    .await?;
    desk_agent_data_store::schedule::ensure_indexes(db).await?;
    Ok(())
}

async fn query_user_version<C: ConnectionTrait + crate::config::ConfigConnection>(
    db: &C,
) -> Result<i32, DbErr> {
    let row = UserVersionRow::find_by_statement(Statement::from_string(
        db.get_database_backend(),
        "PRAGMA user_version".to_string(),
    ))
    .one(db)
    .await?
    .ok_or_else(|| DbErr::Custom("PRAGMA user_version returned no row".to_string()))?;
    Ok(row.user_version)
}

async fn application_tables<C: ConnectionTrait + crate::config::ConfigConnection>(
    db: &C,
) -> Result<HashSet<String>, DbErr> {
    Ok(NameRow::find_by_statement(Statement::from_string(
        db.get_database_backend(),
        format!(
            "SELECT name FROM sqlite_master WHERE type = 'table' \
             AND name NOT LIKE 'sqlite_%' AND name <> '{SCHEMA_LOCK_TABLE}'"
        ),
    ))
    .all(db)
    .await?
    .into_iter()
    .map(|row| row.name)
    .collect())
}

async fn table_columns<C: ConnectionTrait + crate::config::ConfigConnection>(
    db: &C,
    table: &str,
) -> Result<HashSet<String>, DbErr> {
    Ok(NameRow::find_by_statement(Statement::from_string(
        db.get_database_backend(),
        format!("SELECT name FROM pragma_table_info('{table}')"),
    ))
    .all(db)
    .await?
    .into_iter()
    .map(|row| row.name)
    .collect())
}

async fn create_entity<C, E>(db: &C, schema: &Schema, entity: E) -> Result<(), DbErr>
where
    C: ConnectionTrait + crate::config::ConfigConnection,
    E: EntityTrait + Copy,
{
    let mut table = schema.create_table_from_entity(entity);
    table.if_not_exists();
    db.execute(&table).await?;

    for mut index in schema.create_index_from_entity(entity) {
        index.if_not_exists();
        db.execute(&index).await?;
    }
    Ok(())
}

/// Get database connection, panic if not initialized
pub fn get_db() -> &'static DatabaseConnection {
    DB_CONN.get().expect("Database connection not initialized")
}

/// Get the database connection if it has been initialized, else `None`.
///
/// Used by collect-only telemetry that runs in any server mode: the signal DB
/// exists in `default` / `signaling` modes but not in a pure `desk-server`
/// process, where the telemetry simply no-ops rather than panicking.
pub fn try_get_db() -> Option<&'static DatabaseConnection> {
    DB_CONN.get()
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use sea_orm::{FromQueryResult, Statement};

    use super::*;

    #[cfg(windows)]
    #[test]
    fn signal_db_rejects_unc_network_share() {
        let error = validate_signal_db_location(Path::new(r"\\server\share\agent\desk_signal.db"))
            .unwrap_err();
        assert!(error.to_string().contains("must not use a UNC"));
    }

    #[cfg(windows)]
    #[test]
    fn signal_db_accepts_the_current_fixed_volume() {
        let path = std::env::current_dir().unwrap().join("desk_signal.db");
        validate_signal_db_location(&path).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn signal_db_filesystem_support_is_an_explicit_allowlist() {
        assert!(supported_windows_signal_db_filesystem("NTFS"));
        assert!(supported_windows_signal_db_filesystem("refs"));
        assert!(!supported_windows_signal_db_filesystem("exFAT"));
        assert!(!supported_windows_signal_db_filesystem("FAT32"));
        assert!(!supported_windows_signal_db_filesystem("unknown"));
    }

    #[derive(FromQueryResult)]
    struct SchemaObject {
        name: String,
    }

    #[tokio::test]
    async fn current_schema_is_idempotent_and_has_no_migration_history() {
        let db = crate::config::test_support::Database::connect("sqlite::memory:")
            .await
            .unwrap();
        initialize_schema(&db).await.unwrap();
        initialize_schema(&db).await.unwrap();

        let objects = SchemaObject::find_by_statement(Statement::from_string(
            db.get_database_backend(),
            "SELECT name FROM sqlite_master \
             WHERE type IN ('table', 'index') AND name NOT LIKE 'sqlite_%'"
                .to_string(),
        ))
        .all(&db)
        .await
        .unwrap()
        .into_iter()
        .map(|object| object.name)
        .collect::<HashSet<_>>();

        for required in [
            "device_code",
            "agent_session_history_chunk",
            "uq_agent_session_history_chunk_conv_seq",
            "idx_agent_session_history_chunk_actor_conv",
            "turn_usage_hourly",
            "model_probe_observation",
            "approval_model_probe_observation",
            SCHEMA_LOCK_TABLE,
            "host_remote_access_state",
            "agent_session",
            "agent_view_clock",
            "agent_delegation_group",
            "agent_subagent",
            "agent_subagent_task",
            "agent_subagent_mailbox",
            "agent_delegation_reservation",
            "agent_goal_run",
            "agent_goal_open_request",
            "agent_approval_delegation",
            "agent_approval_review",
            "uq_agent_goal_run_live_conversation",
            "uq_agent_goal_run_running_owner",
            "uq_agent_goal_run_running_device",
            "idx_agent_goal_run_queue",
            "idx_agent_goal_run_status_deadline",
            "uq_agent_goal_open_request_pending",
            "uq_agent_approval_delegation_active",
            "idx_agent_approval_review_claim",
            "agent_attachment",
            "agent_skill_asset",
            "agent_skill_fetch",
            "agent_file_recovery_cleanup",
            "agent_file_recovery_scope",
            "agent_exec_task",
            "agent_action_item",
            "agent_capability_grant",
            "agent_grant_reservation",
            "agent_capability_dispatch_outbox",
            "model_egress_receipt",
            "agent_run_event",
            "idx_turn_usage_hour",
            "idx-agent-exec-task-delivery",
            "idx-model-egress-export-call",
            "idx-agent-run-event-sequence",
            "idx-agent-run-event-input",
            "idx_task_budget_schedule_day",
            "agent_task_budget_reservation",
            "idx_agent_memory_actor_status_updated",
            "idx_agent_memory_actor_status_accessed",
            "uq_agent_memory_active_summary",
            "idx_agent_memory_revision_expiry",
            "idx_agent_session_listing",
            "idx_agent_session_attention",
            "idx_agent_session_lease_deadline",
            "idx_agent_session_updated_id",
            "idx_agent_approval_trace_root",
            "idx_agent_main_request_steering_head",
            "idx_agent_decision_resume_state_updated",
            "idx_agent_action_item_delivery",
            "idx_agent_action_item_cancel",
            "idx_agent_action_item_conversation",
            "idx_agent_action_item_updated",
            "idx_agent_permission_resume_state_id",
            "idx_agent_permission_resume_run",
            "idx_agent_capability_dispatch_outbox_state",
            "idx_agent_exec_task_conversation",
            "idx_agent_exec_task_updated",
            "idx_agent_capability_grant_run",
            "idx_agent_grant_reservation_run",
            "idx_model_egress_receipt_state_authorized",
            "idx_model_egress_receipt_state_completed",
            "idx_agent_schedule_source_conversation",
            "idx_agent_schedule_active_run",
            "idx_agent_schedule_run_conversation",
            "idx_agent_schedule_run_owner",
            "idx_agent_schedule_run_cancel_pending",
        ] {
            assert!(
                objects.contains(required),
                "missing schema object {required}"
            );
        }
        let explain = db
            .query_all_raw(Statement::from_string(
                db.get_database_backend(),
                "EXPLAIN QUERY PLAN SELECT id FROM agent_goal_run \
                 WHERE status = 'waiting_device' ORDER BY absolute_deadline ASC LIMIT 128"
                    .to_string(),
            ))
            .await
            .unwrap();
        let details: Vec<String> = explain
            .iter()
            .map(|row| row.try_get::<String>("", "detail").unwrap_or_default())
            .collect();
        assert!(
            details
                .iter()
                .any(|d| d.contains("idx_agent_goal_run_status_deadline")),
            "expected idx_agent_goal_run_status_deadline in EXPLAIN QUERY PLAN: {details:?}"
        );

        for removed in [
            "model_provider",
            "approval_model_provider",
            "web_search_config",
            "context_management_config",
            "subagent_policy",
            "goal_budget_policy",
            "schedule_budget_policy",
            "usage_retention",
        ] {
            assert!(
                !objects.contains(removed),
                "unexpected configuration table {removed}"
            );
        }
        for table in [
            "model_probe_observation",
            "approval_model_probe_observation",
        ] {
            let foreign_keys = db
                .query_all_raw(Statement::from_string(
                    db.get_database_backend(),
                    format!("PRAGMA foreign_key_list({table})"),
                ))
                .await
                .unwrap();
            assert!(foreign_keys.is_empty());
        }
        assert!(!objects.contains("seaql_migrations"));
        assert_eq!(
            query_user_version(&db).await.unwrap(),
            SIGNAL_SCHEMA_VERSION
        );
    }

    #[tokio::test]
    async fn wal_read_pool_allows_concurrent_reads_during_write_rollback_and_close() {
        use sea_orm::{ActiveModelTrait, ColumnTrait, QueryFilter};

        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("wal_split.db");
        let db_url = path_to_sqlite_url(&db_path);

        let db = crate::config::test_support::Database::connect(&db_url)
            .await
            .unwrap();
        assert!(db.has_dedicated_read_pool());
        verify_sqlite_durability(&db).await.unwrap();
        initialize_schema(&db).await.unwrap();

        let now = desk_agent_data_store::datetime::utc_now();
        agent_run_event::ActiveModel {
            event_id: sea_orm::Set("evt-committed".into()),
            run_id: sea_orm::Set("run-wal".into()),
            event_seq: sea_orm::Set(1),
            input_revision: sea_orm::Set(1),
            kind: sea_orm::Set("user_message".into()),
            source_envelope_ids_json: sea_orm::Set("[]".into()),
            result_envelope_ids_json: sea_orm::Set("[]".into()),
            payload_json: sea_orm::Set("{}".into()),
            payload_schema_version: sea_orm::Set(1),
            created_at: sea_orm::Set(now),
            ..Default::default()
        }
        .insert(&db)
        .await
        .unwrap();

        // Hold the single WAL writer lock open with an active write transaction.
        let write_txn = begin_write(&db, agent_run_event::Entity).await.unwrap();
        agent_run_event::ActiveModel {
            event_id: sea_orm::Set("evt-uncommitted".into()),
            run_id: sea_orm::Set("run-wal".into()),
            event_seq: sea_orm::Set(2),
            input_revision: sea_orm::Set(1),
            kind: sea_orm::Set("user_message".into()),
            source_envelope_ids_json: sea_orm::Set("[]".into()),
            result_envelope_ids_json: sea_orm::Set("[]".into()),
            payload_json: sea_orm::Set("{}".into()),
            payload_schema_version: sea_orm::Set(1),
            created_at: sea_orm::Set(now),
            ..Default::default()
        }
        .insert(&write_txn)
        .await
        .unwrap();

        // Concurrent read pool succeeds without blocking on the active writer and
        // preserves snapshot isolation (does not observe uncommitted row).
        let read_rows = tokio::time::timeout(
            Duration::from_secs(2),
            agent_run_event::Entity::find()
                .filter(agent_run_event::Column::RunId.eq("run-wal"))
                .all(&db.read()),
        )
        .await
        .expect("read pool must not block behind active write txn")
        .unwrap();
        assert_eq!(read_rows.len(), 1);
        assert_eq!(read_rows[0].event_id, "evt-committed");

        // Writing through `.read()` must fail cleanly (read-only pool).
        let write_err = db
            .read()
            .execute_unprepared("DELETE FROM agent_run_event")
            .await
            .unwrap_err();
        assert!(
            write_err.to_string().to_lowercase().contains("readonly"),
            "unexpected error on read-only pool write: {write_err}"
        );

        write_txn.rollback().await.unwrap();

        let after_rollback = agent_run_event::Entity::find()
            .filter(agent_run_event::Column::RunId.eq("run-wal"))
            .all(&db.read())
            .await
            .unwrap();
        assert_eq!(after_rollback.len(), 1);

        db.close().await.unwrap();

        let reopened = crate::config::test_support::Database::connect(&db_url)
            .await
            .unwrap();
        let persisted = agent_run_event::Entity::find()
            .filter(agent_run_event::Column::RunId.eq("run-wal"))
            .all(&reopened.read())
            .await
            .unwrap();
        assert_eq!(persisted.len(), 1);
        reopened.close().await.unwrap();
    }

    #[tokio::test]
    async fn wal_read_pool_keeps_snapshots_configs_scanners_and_cleanup_unblocked() {
        use sea_orm::{ActiveModelTrait, Set};

        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("wal_concurrency.db");
        let db_url = path_to_sqlite_url(&db_path);
        let db = crate::config::test_support::Database::connect(&db_url)
            .await
            .unwrap();
        assert!(db.has_dedicated_read_pool());
        verify_sqlite_durability(&db).await.unwrap();
        initialize_schema(&db).await.unwrap();

        let now = desk_agent_data_store::datetime::utc_now();
        let now_ms = now.timestamp_millis();
        let mut session = desk_diagnose_core::session::PersistedAgentSession::new(
            "wal-conv",
            "1",
            "dev-1",
            1,
            desk_agent_protocol::AgentScope {
                granted: vec![],
                expires_at: None,
                policy_name: None,
            },
            &now.to_rfc3339(),
        );
        session.surface = desk_diagnose_core::session::AgentSessionSurface::AiAgent;
        crate::entity::agent_session::ActiveModel {
            conversation_id: Set("wal-conv".into()),
            actor_id: Set("1".into()),
            device_id: Set("dev-1".into()),
            state_json: Set(session.encode_json_for_storage().unwrap()),
            version: Set(session.version),
            lease_token: Set(0),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(&db)
        .await
        .unwrap();

        let trace_store = crate::approval_trace::Store::new(db.clone());
        let sessions = crate::agent_session_store::SignalAgentSessionStore::new(db.clone());
        // Snapshot reads are pure read-only and return seq=0 before any session write or clock bump.
        let initial = sessions
            .read_agent_snapshot_for_subject("wal-conv", "1", "dev-1")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(initial.session.seq, 0);

        // Hold the sole WAL writer lock open across every read-only check below.
        let write_txn = begin_write(&db, agent_run_event::Entity).await.unwrap();
        let within = Duration::from_secs(2);

        tokio::time::timeout(within, async {
            assert_eq!(
                sessions.recovery_device("wal-conv", "1").await.unwrap(),
                Some("dev-1".into())
            );
            let snap = sessions
                .read_agent_snapshot_for_subject("wal-conv", "1", "dev-1")
                .await
                .unwrap()
                .unwrap();
            assert_eq!(snap.session.seq, initial.session.seq);
            let _ = sessions
                .permission_decision_events_for_snapshot(
                    crate::agent_session_store::PermissionDecisionSubject {
                        conversation_id: "wal-conv",
                        actor_id: "1",
                        device_id: "dev-1",
                    },
                    snap.session.last_event_seq,
                    snap.session.input_revision,
                    &[],
                )
                .await
                .unwrap();
            let _ = crate::controller::model_provider::get_model_provider_on(&db)
                .await
                .unwrap();
            let _ = crate::controller::approval_model_provider::get_approval_model_provider_on(&db)
                .await
                .unwrap();
            let _ = crate::schedule_store::ScheduleStore::new(db.clone())
                .continuation_candidates(0, 8)
                .await
                .unwrap();
            let _ = crate::schedule_store::ScheduleStore::new(db.clone())
                .fresh_task_candidates(0, 8)
                .await
                .unwrap();
            let _ = crate::agent_exec_store::SignalAgentExecStore::new(db.clone())
                .unsettled(0, 8)
                .await
                .unwrap();
            crate::agent_exec_store::SignalAgentExecStore::new(db.clone())
                .publish_once()
                .await
                .unwrap();
            let cleanup_store =
                crate::file_recovery_cleanup_store::FileRecoveryCleanupStore::new(db.clone());
            assert!(
                cleanup_store
                    .pending_for_actor("1", None)
                    .await
                    .unwrap()
                    .is_empty()
            );
            assert!(
                cleanup_store
                    .claim_for_device("dev-1", "1", now_ms)
                    .await
                    .unwrap()
                    .is_none()
            );
            let _ = crate::agent_goal_store::continuation_candidates(&db, now_ms as u64, 8, None)
                .await
                .unwrap();
            let _ = crate::agent_goal_store::waiting_device_candidates(&db, now_ms as u64, 8)
                .await
                .unwrap();
            let subagent_store = crate::agent_subagent_store::SubAgentStore::new(db.clone());
            let _ = subagent_store
                .withdrawn_scheduled_source_candidates(0, 8)
                .await
                .unwrap();
            let _ = subagent_store.mailbox_candidates(0, 8).await.unwrap();
            // Empty approval_trace table must short-circuit without acquiring the writer.
            trace_store.cleanup().await.unwrap();
        })
        .await
        .expect("read-pool paths must not block behind the active WAL write lock");
        write_txn.rollback().await.unwrap();

        // Insert a live collecting trace whose bytes exceed a tiny budget: cleanup must still skip writing.
        crate::entity::agent_approval_trace::ActiveModel {
            id: Set("__approval_trace_quota".into()),
            owner_id: Set("system".into()),
            conversation_id: Set("system".into()),
            device_id: Set(String::new()),
            session_kind: Set("unknown".into()),
            source_kind: Set(String::new()),
            source_id: Set(String::new()),
            lease_epoch: Set(0),
            model_revision: Set(0),
            recording_state: Set("quota".into()),
            captured_bytes: Set(1024 * 1024 * 1024),
            created_at_ms: Set(now_ms),
            expires_at_ms: Set(i64::MAX),
            ..Default::default()
        }
        .insert(&db)
        .await
        .unwrap();
        crate::entity::agent_approval_trace::ActiveModel {
            id: Set("trace-collecting".into()),
            owner_id: Set("1".into()),
            conversation_id: Set("wal-conv".into()),
            device_id: Set("dev-1".into()),
            session_kind: Set("main".into()),
            source_kind: Set("permission_item".into()),
            source_id: Set("p1".into()),
            lease_epoch: Set(1),
            model_revision: Set(1),
            recording_state: Set("collecting".into()),
            captured_bytes: Set(128),
            created_at_ms: Set(now_ms),
            expires_at_ms: Set(now_ms + 86_400_000),
            ..Default::default()
        }
        .insert(&db)
        .await
        .unwrap();

        let write_txn = begin_write(&db, agent_run_event::Entity).await.unwrap();
        tokio::time::timeout(within, trace_store.cleanup())
            .await
            .expect("collecting-only over-budget approval_trace cleanup must not take the writer")
            .unwrap();
        write_txn.rollback().await.unwrap();

        db.close().await.unwrap();
    }

    #[tokio::test]
    async fn current_schema_accepts_the_old_lock_but_rejects_unknown_tables() {
        let db = crate::config::test_support::Database::connect("sqlite::memory:")
            .await
            .unwrap();
        initialize_schema(&db).await.unwrap();
        db.execute_unprepared(&format!(
            "CREATE TABLE {LEGACY_SCHEMA_LOCK_TABLE} (id INTEGER PRIMARY KEY CHECK (id = 1)); \
             INSERT INTO {LEGACY_SCHEMA_LOCK_TABLE}(id) VALUES (1);"
        ))
        .await
        .unwrap();

        initialize_schema(&db).await.unwrap();
        assert_eq!(
            query_user_version(&db).await.unwrap(),
            SIGNAL_SCHEMA_VERSION
        );
        assert!(
            application_tables(&db)
                .await
                .unwrap()
                .contains(LEGACY_SCHEMA_LOCK_TABLE)
        );

        db.execute_unprepared("CREATE TABLE unexpected_table (id INTEGER PRIMARY KEY)")
            .await
            .unwrap();
        let error = initialize_schema(&db).await.unwrap_err().to_string();
        assert!(
            error.contains("signal schema has unexpected tables: {\"unexpected_table\"}"),
            "{error}"
        );
    }

    #[tokio::test]
    async fn oss_approval_schema_has_no_price_or_currency_columns() {
        let db = crate::config::test_support::Database::connect("sqlite::memory:")
            .await
            .unwrap();
        initialize_schema(&db).await.unwrap();
        for table in ["approval_model_probe_observation", "agent_approval_review"] {
            let columns = db
                .query_all_raw(Statement::from_string(
                    db.get_database_backend(),
                    format!("PRAGMA table_info({table})"),
                ))
                .await
                .unwrap();
            for column in columns {
                let name: String = column.try_get("", "name").unwrap();
                assert!(
                    !name.contains("price") && !name.contains("cost"),
                    "{table}.{name}"
                );
            }
        }
        initialize_schema(&db).await.unwrap();
    }

    #[tokio::test]
    async fn latest_missing_required_column_fails_without_silent_repair() {
        for (table, column) in [
            (
                "agent_capability_dispatch_outbox",
                "computer_acceptance_json",
            ),
            ("agent_main_request", "steer_target_json"),
            ("agent_main_request", "steering_head_id"),
            ("agent_main_request", "steering_lease"),
            ("agent_main_request", "deferred_input_review"),
            ("agent_approval_review", "denial_key"),
            ("agent_origin", "safety_pending"),
            ("agent_view_clock", "safety_retraction_revision"),
        ] {
            let db = crate::config::test_support::Database::connect("sqlite::memory:")
                .await
                .unwrap();
            initialize_schema(&db).await.unwrap();
            let indexes = db
                .query_all_raw(Statement::from_string(
                    db.get_database_backend(),
                    format!(
                        "SELECT name FROM sqlite_master WHERE type = 'index' AND tbl_name = '{table}' AND sql IS NOT NULL AND sql LIKE '%{column}%'"
                    ),
                ))
                .await
                .unwrap();
            for index_row in indexes {
                let index_name: String = index_row.try_get("", "name").unwrap();
                db.execute_unprepared(&format!("DROP INDEX IF EXISTS \"{index_name}\""))
                    .await
                    .unwrap();
            }
            db.execute_unprepared(&format!("ALTER TABLE {table} DROP COLUMN {column}"))
                .await
                .unwrap();
            let error = initialize_schema(&db).await.unwrap_err().to_string();
            assert!(error.contains(column), "{error}");
            assert_eq!(
                query_user_version(&db).await.unwrap(),
                SIGNAL_SCHEMA_VERSION
            );
        }
    }

    #[tokio::test]
    async fn schema_without_input_steering_is_rejected_before_use() {
        let db = crate::config::test_support::Database::connect("sqlite::memory:")
            .await
            .unwrap();
        initialize_schema(&db).await.unwrap();
        db.execute_unprepared("PRAGMA user_version = 74")
            .await
            .unwrap();
        let error = initialize_schema(&db).await.unwrap_err().to_string();
        assert!(
            error.contains("unsupported signal database schema version 74"),
            "{error}"
        );
        assert_eq!(query_user_version(&db).await.unwrap(), 74);
    }

    #[tokio::test]
    async fn unknown_future_schema_version_fails_closed() {
        let db = crate::config::test_support::Database::connect("sqlite::memory:")
            .await
            .unwrap();
        create_latest_schema(&db).await.unwrap();
        db.execute_unprepared("PRAGMA user_version = 99")
            .await
            .unwrap();
        let error = initialize_schema(&db).await.unwrap_err().to_string();
        assert!(error.contains("unsupported signal database schema version 99"));
    }

    #[tokio::test]
    async fn schedules_initialize_and_survive_reinitialization() {
        let db = crate::config::test_support::Database::connect("sqlite::memory:")
            .await
            .unwrap();
        initialize_schema(&db).await.unwrap();
        initialize_schema(&db).await.unwrap();
        let tables = application_tables(&db).await.unwrap();
        for table in [
            "agent_schedule",
            "agent_schedule_run",
            "agent_task_budget_reservation",
        ] {
            assert!(tables.contains(table));
        }
        validate_latest_schema(&db, &tables).await.unwrap();
    }

    #[tokio::test]
    async fn concurrent_empty_database_startup_creates_one_complete_schema() {
        let db = crate::config::test_support::Database::connect("sqlite::memory:")
            .await
            .unwrap();
        let (first, second) = tokio::join!(initialize_schema(&db), initialize_schema(&db));
        first.unwrap();
        second.unwrap();
        assert_eq!(
            query_user_version(&db).await.unwrap(),
            SIGNAL_SCHEMA_VERSION
        );
        validate_latest_schema(&db, &application_tables(&db).await.unwrap())
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn obsolete_schema_is_rejected_without_migration_or_data_deletion() {
        for version in 0..SIGNAL_SCHEMA_VERSION {
            let db = crate::config::test_support::Database::connect("sqlite::memory:")
                .await
                .unwrap();
            initialize_schema(&db).await.unwrap();
            db.execute_unprepared("CREATE TABLE development_marker(value TEXT); INSERT INTO development_marker VALUES ('preserve')").await.unwrap();
            db.execute_unprepared(&format!("PRAGMA user_version = {version}"))
                .await
                .unwrap();
            let tables = application_tables(&db).await.unwrap();
            let error = initialize_schema(&db).await.unwrap_err().to_string();
            assert!(
                error.contains("automatic migration is not supported"),
                "{error}"
            );
            assert_eq!(query_user_version(&db).await.unwrap(), version);
            assert_eq!(application_tables(&db).await.unwrap(), tables);
            let value = db
                .query_one_raw(Statement::from_string(
                    db.get_database_backend(),
                    "SELECT value FROM development_marker",
                ))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(value.try_get::<String>("", "value").unwrap(), "preserve");
        }
    }
}

#[cfg(test)]
mod write_tests;

/// Test-only: create, if missing, the tables that conversation deletion,
/// idle reclaim and conversation-timer validation read, so narrow fixtures
/// exercise the full lifecycle.
#[cfg(test)]
pub(crate) async fn ensure_lifecycle_tables(db: &DatabaseConnection) {
    use crate::entity::*;
    use desk_agent_data_store::entity_table::EntityTableExt;
    let schema = Schema::new(db.get_database_backend());
    for mut statement in [
        schema.entity_table(agent_device_roster::Entity),
        schema.entity_table(agent_main_request::Entity),
        schema.entity_table(agent_snapshot_input::Entity),
        schema.entity_table(agent_snapshot_root::Entity),
        schema.entity_table(agent_secret::Entity),
        schema.entity_table(agent_upload::Entity),
        schema.entity_table(agent_issue_reply::Entity),
        schema.entity_table(agent_issue_subscription::Entity),
        schema.entity_table(agent_issue_admission::Entity),
        schema.entity_table(agent_issue_event::Entity),
        schema.entity_table(agent_issue_source::Entity),
        schema.entity_table(agent_goal_run::Entity),
        schema.entity_table(agent_goal_open_request::Entity),
        schema.entity_table(agent_approval_delegation::Entity),
        schema.entity_table(agent_approval_review::Entity),
        schema.entity_table(agent_approval_attempt::Entity),
        schema.entity_table(agent_approval_trace::Entity),
        schema.entity_table(agent_approval_trace_part::Entity),
        schema.entity_table(agent_schedule::Entity),
        schema.entity_table(agent_delegation_group::Entity),
        schema.entity_table(agent_subagent::Entity),
        schema.entity_table(agent_subagent_task::Entity),
        schema.entity_table(agent_subagent_mailbox::Entity),
        schema.entity_table(agent_delegation_reservation::Entity),
        schema.entity_table(agent_file_recovery_cleanup::Entity),
        schema.entity_table(agent_grant_reservation::Entity),
        schema.entity_table(agent_capability_grant::Entity),
        schema.entity_table(agent_run_event::Entity),
        schema.entity_table(agent_permission_resume::Entity),
        schema.entity_table(agent_owner_question::Entity),
        schema.entity_table(agent_action_item::Entity),
        schema.entity_table(agent_capability_dispatch_outbox::Entity),
        schema.entity_table(agent_exec_task::Entity),
        schema.entity_table(agent_view_clock::Entity),
    ] {
        db.execute(statement.if_not_exists()).await.unwrap();
    }
}

async fn create_agent_data_indexes<C: ConnectionTrait>(db: &C) -> Result<(), DbErr> {
    for ddl in [
        "CREATE UNIQUE INDEX IF NOT EXISTS uq_agent_session_history_chunk_conv_seq ON agent_session_history_chunk (conversation_id, chunk_seq)",
        "CREATE INDEX IF NOT EXISTS idx_agent_session_history_chunk_actor_conv ON agent_session_history_chunk (actor_id, conversation_id)",
        "CREATE UNIQUE INDEX IF NOT EXISTS uq_agent_history_native ON agent_history (actor_id, conversation_id, native_id, kind, fragment_index)",
        "CREATE INDEX IF NOT EXISTS idx_agent_history_scope_time ON agent_history (actor_id, device_ref, recorded_at_ms, id)",
        "CREATE INDEX IF NOT EXISTS idx_agent_history_actor_time ON agent_history (actor_id, recorded_at_ms, id)",
        "CREATE INDEX IF NOT EXISTS idx_agent_history_native_time ON agent_history (actor_id, (COALESCE(native_action_at_ms, native_action_from_ms)), id)",
        "CREATE INDEX IF NOT EXISTS idx_agent_history_window ON agent_history (actor_id, conversation_id, admitted_generation, fragment_index, id)",
        "CREATE INDEX IF NOT EXISTS idx_agent_history_origin_fragment ON agent_history (actor_id, origin_id, fragment_index)",
        "CREATE UNIQUE INDEX IF NOT EXISTS idx_agent_origin_native ON agent_origin (actor_id, conversation_id, native_id, kind)",
        "CREATE INDEX IF NOT EXISTS idx_agent_origin_input ON agent_origin (actor_id, accepted_input_seq, id)",
        "CREATE UNIQUE INDEX IF NOT EXISTS uq_agent_coverage_slot ON agent_history_coverage (actor_id, conversation_id, day_bucket, reason)",
        "CREATE UNIQUE INDEX IF NOT EXISTS uq_agent_memory_revision ON agent_memory_revision (memory_id, revision)",
        "CREATE UNIQUE INDEX IF NOT EXISTS uq_agent_memory_write ON agent_memory_revision (actor_id, producer_call_id, tool_call_id)",
        "CREATE INDEX IF NOT EXISTS idx_agent_memory_sources ON agent_memory_source (actor_id, memory_id, memory_revision, id)",
        "CREATE UNIQUE INDEX IF NOT EXISTS uq_agent_memory_use ON agent_memory_use (actor_id, projection_id, memory_id, memory_revision, purpose)",
        "CREATE INDEX IF NOT EXISTS idx_agent_memory_commit_gc ON agent_memory_commit (actor_id, expires_at_ms, id)",
        "CREATE UNIQUE INDEX IF NOT EXISTS uq_agent_memory_forget ON agent_memory_tombstone (actor_id, operation_id, memory_id)",
        "CREATE UNIQUE INDEX IF NOT EXISTS uq_agent_search_source ON agent_search_document (source_kind, source_id, source_revision, fragment_index)",
        "CREATE UNIQUE INDEX IF NOT EXISTS uq_agent_term_document ON agent_search_term (document_id, term)",
        "CREATE INDEX IF NOT EXISTS idx_agent_term_lookup ON agent_search_term (actor_id, term, document_id)",
        "CREATE UNIQUE INDEX IF NOT EXISTS uq_agent_source_use ON agent_source_use (actor_id, projection_id, source_id, source_revision, purpose)",
        "CREATE UNIQUE INDEX IF NOT EXISTS uq_agent_citation ON agent_citation (actor_id, answer_message_id, answer_revision)",
        "CREATE UNIQUE INDEX IF NOT EXISTS uq_agent_control_operation ON agent_control_receipt (actor_id, operation_id)",
        "CREATE INDEX IF NOT EXISTS idx_agent_retrieval_expiry ON agent_retrieval_query (actor_id, expires_at_ms, id)",
        "CREATE UNIQUE INDEX IF NOT EXISTS uq_agent_projection_call ON agent_read_projection (actor_id, root_conversation_id, retrieval_episode_id, logical_call_id)",
        "CREATE INDEX IF NOT EXISTS idx_agent_projection_envelope ON agent_read_projection (actor_id, source_envelope_id)",
        "CREATE INDEX IF NOT EXISTS idx_agent_projection_unused ON agent_read_projection (actor_id, unused_until_ms, id) WHERE first_consumed_at_ms IS NULL",
        "CREATE UNIQUE INDEX IF NOT EXISTS uq_agent_data_authorization ON agent_data_authorization (actor_id, physical_call_id, projection_id, purpose)",
        "CREATE INDEX IF NOT EXISTS idx_agent_authorization_projection ON agent_data_authorization (actor_id, projection_id, id)",
        "CREATE INDEX IF NOT EXISTS idx_agent_authorization_call ON agent_data_authorization (actor_id, physical_call_id, id)",
        "CREATE INDEX IF NOT EXISTS idx_agent_authorization_consumer ON agent_data_authorization (actor_id, consumer_conversation_id, id)",
        "CREATE UNIQUE INDEX IF NOT EXISTS uq_agent_source_suppression_revision ON agent_source_suppression (actor_id, source_id, source_revision, origin_id)",
        "CREATE INDEX IF NOT EXISTS idx_agent_suppression_cutoff ON agent_source_suppression (actor_id, cutoff_input_seq, id)",
        "CREATE INDEX IF NOT EXISTS idx_agent_native_model_output ON model_egress_receipt (context_conversation_id, model_output_envelope_id, model_output_digest_sha256)",
        "CREATE INDEX IF NOT EXISTS idx_agent_archived_output ON agent_model_output (conversation_id, output_envelope_id, output_digest_sha256)",
        "CREATE INDEX IF NOT EXISTS idx_agent_archived_output_actor ON agent_model_output (actor_id, completed_at_ms, id)",
        "CREATE UNIQUE INDEX IF NOT EXISTS uq_agent_model_input_item ON agent_model_input_item (actor_id, conversation_id, kind, item_sha256)",
        "CREATE UNIQUE INDEX IF NOT EXISTS uq_agent_model_input_item_ordinal ON agent_model_input_item (actor_id, conversation_id, kind, ordinal)",
        "CREATE INDEX IF NOT EXISTS idx_agent_archived_output_call ON agent_model_output (actor_id, conversation_id, physical_call_id)",
        "CREATE INDEX IF NOT EXISTS idx_agent_output_gc_due ON agent_quota (output_gc_next_scan_at_ms, id)",
        "CREATE INDEX IF NOT EXISTS idx_agent_memory_producer_pin ON agent_memory_revision (actor_id, producer_call_id, status)",
        "CREATE INDEX IF NOT EXISTS idx_agent_source_use_source ON agent_source_use (actor_id, source_id, source_revision, id)",
        "CREATE INDEX IF NOT EXISTS idx_agent_memory_use_memory ON agent_memory_use (actor_id, memory_id, memory_revision, id)",
        "CREATE INDEX IF NOT EXISTS idx_agent_memory_actor_status_updated ON agent_memory (actor_id, status, updated_at_ms, id)",
        "CREATE INDEX IF NOT EXISTS idx_agent_memory_actor_status_accessed ON agent_memory (actor_id, status, last_accessed_at_ms, memory_id)",
        "CREATE UNIQUE INDEX IF NOT EXISTS uq_agent_memory_active_summary ON agent_memory (actor_id, scope_key, summary) WHERE status = 'active' AND body != ''",
        "CREATE INDEX IF NOT EXISTS idx_agent_memory_revision_expiry ON agent_memory_revision (actor_id, expires_at_ms, id) WHERE expires_at_ms IS NOT NULL",
        "CREATE UNIQUE INDEX IF NOT EXISTS uq_agent_source_audience ON agent_device_binding (instance_id, audience)",
        "CREATE INDEX IF NOT EXISTS idx_agent_session_listing ON agent_session (actor_id, device_id, surface, is_main, is_workbench, updated_at)",
        "CREATE INDEX IF NOT EXISTS idx_agent_session_attention ON agent_session (actor_id) WHERE has_decision_pause = true OR pending_approval_count > 0",
        "CREATE INDEX IF NOT EXISTS idx_agent_session_lease_deadline ON agent_session (lease_deadline) WHERE lease_deadline IS NOT NULL",
        "CREATE INDEX IF NOT EXISTS idx_agent_session_updated_id ON agent_session (updated_at, id)",
        "CREATE INDEX IF NOT EXISTS idx_agent_approval_trace_root ON agent_approval_trace (root_conversation_id)",
        "CREATE INDEX IF NOT EXISTS idx_agent_main_request_steering_head ON agent_main_request (steering_head_id)",
        "CREATE INDEX IF NOT EXISTS idx_agent_decision_resume_state_updated ON agent_decision_resume (state, updated_at_ms)",
        "CREATE INDEX IF NOT EXISTS idx_agent_action_item_delivery ON agent_action_item (kind, completion_delivery_state, id)",
        "CREATE INDEX IF NOT EXISTS idx_agent_action_item_cancel ON agent_action_item (status, cancel_requested_at, id)",
        "CREATE INDEX IF NOT EXISTS idx_agent_action_item_conversation ON agent_action_item (conversation_id)",
        "CREATE INDEX IF NOT EXISTS idx_agent_action_item_updated ON agent_action_item (updated_at)",
        "CREATE INDEX IF NOT EXISTS idx_agent_permission_resume_state_id ON agent_permission_resume (state, id)",
        "CREATE INDEX IF NOT EXISTS idx_agent_permission_resume_run ON agent_permission_resume (run_id)",
        "CREATE INDEX IF NOT EXISTS idx_agent_capability_dispatch_outbox_state ON agent_capability_dispatch_outbox (state)",
        "CREATE INDEX IF NOT EXISTS idx_agent_exec_task_conversation ON agent_exec_task (conversation_id)",
        "CREATE INDEX IF NOT EXISTS idx_agent_exec_task_updated ON agent_exec_task (updated_at)",
        "CREATE INDEX IF NOT EXISTS idx_agent_capability_grant_run ON agent_capability_grant (run_id)",
        "CREATE INDEX IF NOT EXISTS idx_agent_grant_reservation_run ON agent_grant_reservation (run_id)",
        "CREATE INDEX IF NOT EXISTS idx_model_egress_receipt_state_authorized ON model_egress_receipt (state, authorized_at)",
        "CREATE INDEX IF NOT EXISTS idx_model_egress_receipt_state_completed ON model_egress_receipt (state, completed_at)",
    ] {
        db.execute_unprepared(ddl).await?;
    }
    Ok(())
}
