//! Transactional attachment metadata with immutable, durably written local files.
use crate::config::connection::{DatabaseConnection, DatabaseTransaction};
use crate::entity::{agent_attachment as attachment, agent_goal_run as goal_row, agent_session};
use desk_diagnose_core::{
    conversation_attachment::{
        AttachmentMetadata, Availability,
        batch::{PreparedAttachment, plan_batch, plan_batch_protecting},
    },
    session::PersistedAgentSession,
};
use sea_orm::{
    ActiveModelTrait, ColumnTrait, ConnectionTrait, DbBackend, DbErr, EntityTrait, ExprTrait,
    QueryFilter, QueryOrder, QuerySelect, Set, Statement, sea_query::Expr,
};

fn invalid() -> DbErr {
    DbErr::Custom("Conversation attachment is inaccessible or invalid".into())
}

fn decode(row: &attachment::Model) -> Result<AttachmentMetadata, DbErr> {
    let mut meta: AttachmentMetadata =
        serde_json::from_str(&row.metadata_json).map_err(|_| invalid())?;
    if meta.attachment_id != row.id
        || meta.conversation_id != row.conversation_id
        || meta.actor_id != row.actor_id
        || meta.device_id != row.device_id
        || meta.size_bytes != row.size_bytes as u64
        || (meta.availability == Availability::Available) != row.available
        || row.created_at_unix_ms < 0
        || row.last_accessed_at_unix_ms < 0
    {
        return Err(invalid());
    }
    meta.created_at_unix_ms = row.created_at_unix_ms as u64;
    meta.last_accessed_at_unix_ms = row.last_accessed_at_unix_ms as u64;
    Ok(meta)
}

async fn database_time(txn: &DatabaseTransaction) -> Result<u64, DbErr> {
    let sql = match txn.get_database_backend() {
        DbBackend::Postgres => {
            "SELECT CAST(EXTRACT(EPOCH FROM clock_timestamp()) * 1000 AS BIGINT) AS now_ms"
        }
        DbBackend::Sqlite => {
            "SELECT CAST((julianday('now') - 2440587.5) * 86400000 AS BIGINT) AS now_ms"
        }
        DbBackend::MySql => return Err(invalid()),
        // SeaORM marks this external enum non-exhaustive.
        _ => return Err(invalid()),
    };
    let row = txn
        .query_one_raw(Statement::from_string(txn.get_database_backend(), sql))
        .await?
        .ok_or_else(invalid)?;
    let time: i64 = row.try_get("", "now_ms")?;
    u64::try_from(time).map_err(|_| invalid())
}

async fn lock_parent(
    txn: &DatabaseTransaction,
    run: &str,
    actor: &str,
    device: &str,
    fence: Option<(i64, u64)>,
) -> Result<(), DbErr> {
    let mut update = agent_session::Entity::update_many()
        .col_expr(
            agent_session::Column::Version,
            Expr::col(agent_session::Column::Version),
        )
        .filter(agent_session::Column::ConversationId.eq(run))
        .filter(agent_session::Column::ActorId.eq(actor))
        .filter(agent_session::Column::DeviceId.eq(device));
    if let Some((version, lease)) = fence {
        update = update
            .filter(agent_session::Column::Version.eq(version))
            .filter(agent_session::Column::LeaseToken.eq(lease as i64));
    }
    if update.exec(txn).await?.rows_affected != 1 {
        return Err(invalid());
    }
    Ok(())
}

pub async fn store_batch(
    db: &DatabaseConnection,
    session: &PersistedAgentSession,
    incoming: &[PreparedAttachment],
) -> Result<Vec<AttachmentMetadata>, DbErr> {
    validate_batch(session, incoming)?;
    let txn = crate::db::begin_write(db, agent_session::Entity).await?;
    lock_parent(
        &txn,
        &session.conversation_id,
        &session.actor_id,
        &session.device_id,
        Some((session.version, session.lease_token)),
    )
    .await?;
    let saved = insert_in(&txn, session, incoming).await?;
    txn.commit().await?;
    Ok(saved)
}

fn validate_batch(
    session: &PersistedAgentSession,
    incoming: &[PreparedAttachment],
) -> Result<(), DbErr> {
    for part in incoming {
        if part.metadata.conversation_id != session.conversation_id
            || part.metadata.actor_id != session.actor_id
            || part.metadata.device_id != session.device_id
        {
            return Err(invalid());
        }
    }
    // Validate even an empty-store batch before acquiring a database lock.
    plan_batch(&[], incoming).map_err(|e| DbErr::Custom(e.message))?;
    Ok(())
}

/// Inserts attachments inside an already-locked session transaction without
/// re-acquiring the parent session lock.
pub(crate) async fn insert_in(
    txn: &DatabaseTransaction,
    session: &PersistedAgentSession,
    incoming: &[PreparedAttachment],
) -> Result<Vec<AttachmentMetadata>, DbErr> {
    if incoming.is_empty() {
        return Ok(Vec::new());
    }
    validate_batch(session, incoming)?;
    let root = content_root(txn).await?;
    let rows = attachment::Entity::find()
        .filter(attachment::Column::ConversationId.eq(&session.conversation_id))
        .all(txn)
        .await?;
    let existing = rows.iter().map(decode).collect::<Result<Vec<_>, _>>()?;
    let active_goal = goal_row::Entity::find()
        .filter(goal_row::Column::ConversationId.eq(&session.conversation_id))
        .filter(goal_row::Column::ActorId.eq(&session.actor_id))
        .filter(goal_row::Column::DeviceId.eq(&session.device_id))
        .filter(goal_row::Column::Status.is_not_in(["completed", "failed", "cancelled"]))
        .one(txn)
        .await?;
    let mut protected = Vec::new();
    if let Some(row) = active_goal {
        let goal = crate::agent_goal_store::decode(&row)?;
        protected.extend(session.focus_epoch.selected_attachment_ids.iter().cloned());
        if let Some(checkpoint) = goal.checkpoint {
            protected.extend(checkpoint.protected_attachment_ids);
        }
        if let Some(previous) = goal.previous_completion {
            protected.extend(previous.protected_attachment_ids);
        }
    }
    let plan = plan_batch_protecting(&existing, incoming, &protected)
        .map_err(|e| DbErr::Custom(e.message))?;
    let time = database_time(txn).await?;
    for id in &plan.evict_ids {
        let mut meta = existing
            .iter()
            .find(|meta| &meta.attachment_id == id)
            .ok_or_else(invalid)?
            .clone();
        meta.availability = Availability::Evicted { at_unix_ms: time };
        attachment::Entity::update_many()
            .col_expr(
                attachment::Column::MetadataJson,
                Expr::value(serde_json::to_string(&meta).map_err(|_| invalid())?),
            )
            .col_expr(attachment::Column::Available, Expr::value(false))
            .filter(attachment::Column::Id.eq(id))
            .exec(txn)
            .await?;
    }
    let mut saved = Vec::new();
    for (index, part) in incoming.iter().enumerate() {
        if !plan.insert_indices.contains(&index) {
            let row = rows
                .iter()
                .find(|row| row.id == part.metadata.attachment_id)
                .ok_or_else(invalid)?;
            let meta = decode(row)?;
            let content = read_content(&root, row.content_key.as_deref()).await?;
            // An attachment id is reused only for the same bytes.
            if content != part.content {
                return Err(invalid());
            }
            meta.verify(&content).map_err(|_| invalid())?;
            saved.push(meta);
            continue;
        }
        let mut meta = part.metadata.clone();
        meta.created_at_unix_ms = time;
        meta.last_accessed_at_unix_ms = time;
        let content_key = write_content(&root, &part.content).await?;
        attachment::ActiveModel {
            id: Set(meta.attachment_id.clone()),
            conversation_id: Set(meta.conversation_id.clone()),
            actor_id: Set(meta.actor_id.clone()),
            device_id: Set(meta.device_id.clone()),
            metadata_json: Set(serde_json::to_string(&meta).map_err(|_| invalid())?),
            size_bytes: Set(meta.size_bytes as i64),
            created_at_unix_ms: Set(time as i64),
            last_accessed_at_unix_ms: Set(time as i64),
            available: Set(true),
            content_key: Set(Some(content_key)),
        }
        .insert(txn)
        .await?;
        saved.push(meta);
    }
    Ok(saved)
}

async fn subject(
    db: &DatabaseConnection,
    run: &str,
    actor: &str,
) -> Result<agent_session::Model, DbErr> {
    let row = agent_session::Entity::find()
        .filter(agent_session::Column::ConversationId.eq(run))
        .filter(agent_session::Column::ActorId.eq(actor))
        .one(db)
        .await?
        .ok_or_else(invalid)?;
    let session = PersistedAgentSession::decode_json(&row.state_json).map_err(|_| invalid())?;
    if session.surface != desk_diagnose_core::session::AgentSessionSurface::AiAgent
        || session.conversation_id != run
        || session.actor_id != actor
        || session.device_id != row.device_id
    {
        return Err(invalid());
    }
    Ok(row)
}

/// Metadata-only paging deliberately does not update access times.
pub async fn list(
    db: &DatabaseConnection,
    run: &str,
    actor: &str,
    before: Option<&str>,
) -> Result<Vec<AttachmentMetadata>, DbErr> {
    list_filtered(db, run, actor, before, false).await
}

pub async fn list_images(
    db: &DatabaseConnection,
    run: &str,
    actor: &str,
    before: Option<&str>,
) -> Result<Vec<AttachmentMetadata>, DbErr> {
    list_filtered(db, run, actor, before, true).await
}

fn image_filter(db: &DatabaseConnection) -> Result<sea_orm::sea_query::SimpleExpr, DbErr> {
    Ok(Expr::cust(match db.get_database_backend() {
        DbBackend::Sqlite => {
            "json_extract(metadata_json, '$.kind') = 'image' AND json_extract(metadata_json, '$.source.origin') = 'tool_result'"
        }
        DbBackend::Postgres => {
            "(metadata_json::jsonb ->> 'kind') = 'image' AND (metadata_json::jsonb -> 'source' ->> 'origin') = 'tool_result'"
        }
        _ => return Err(invalid()),
    }))
}

pub async fn image_id_by_call(
    db: &DatabaseConnection,
    run: &str,
    actor: &str,
    call: &str,
) -> Result<String, DbErr> {
    let parent = subject(db, run, actor).await?;
    let field = match db.get_database_backend() {
        DbBackend::Sqlite => "json_extract(metadata_json, '$.source.tool_call_id') = ?",
        DbBackend::Postgres => "(metadata_json::jsonb -> 'source' ->> 'tool_call_id') = ?",
        _ => return Err(invalid()),
    };
    let ids = attachment::Entity::find()
        .select_only()
        .column(attachment::Column::Id)
        .filter(attachment::Column::ConversationId.eq(run))
        .filter(attachment::Column::ActorId.eq(actor))
        .filter(attachment::Column::DeviceId.eq(parent.device_id))
        .filter(image_filter(db)?)
        .filter(Expr::cust_with_values(field, [call.to_string()]))
        .limit(2)
        .into_tuple::<String>()
        .all(db)
        .await?;
    // Reused call IDs must not silently select an arbitrary historical image.
    if ids.len() != 1 {
        return Err(invalid());
    }
    Ok(ids.into_iter().next().unwrap())
}

async fn list_filtered(
    db: &DatabaseConnection,
    run: &str,
    actor: &str,
    before: Option<&str>,
    images_only: bool,
) -> Result<Vec<AttachmentMetadata>, DbErr> {
    let parent = subject(db, run, actor).await?;
    let mut query = attachment::Entity::find()
        .filter(attachment::Column::ConversationId.eq(run))
        .filter(attachment::Column::ActorId.eq(actor))
        .filter(attachment::Column::DeviceId.eq(&parent.device_id));
    if images_only {
        query = query.filter(image_filter(db)?);
    }
    if let Some(id) = before {
        let cursor = query
            .clone()
            .select_only()
            .column(attachment::Column::CreatedAtUnixMs)
            .filter(attachment::Column::Id.eq(id))
            .into_tuple::<i64>()
            .one(db)
            .await?
            .ok_or_else(invalid)?;
        query = query.filter(
            sea_orm::Condition::any()
                .add(attachment::Column::CreatedAtUnixMs.lt(cursor))
                .add(
                    sea_orm::Condition::all()
                        .add(attachment::Column::CreatedAtUnixMs.eq(cursor))
                        .add(attachment::Column::Id.lt(id)),
                ),
        );
    }
    if images_only {
        query = query.filter(attachment::Column::Available.eq(true));
    }
    // Explicit projection prevents loading all attachment blobs for the list.
    let rows = query
        .select_only()
        .column(attachment::Column::Id)
        .column(attachment::Column::ConversationId)
        .column(attachment::Column::ActorId)
        .column(attachment::Column::DeviceId)
        .column(attachment::Column::MetadataJson)
        .column(attachment::Column::SizeBytes)
        .column(attachment::Column::CreatedAtUnixMs)
        .column(attachment::Column::LastAccessedAtUnixMs)
        .column(attachment::Column::Available)
        .expr_as(Expr::value(Option::<String>::None), "content_key")
        .order_by_desc(attachment::Column::CreatedAtUnixMs)
        .order_by_desc(attachment::Column::Id)
        .limit(32)
        .all(db)
        .await?;
    rows.iter().map(decode).collect()
}

/// A successful content snapshot may finish even if a later transaction evicts it.
pub async fn read(
    db: &DatabaseConnection,
    run: &str,
    actor: &str,
    id: &str,
    consume: bool,
) -> Result<PreparedAttachment, DbErr> {
    let parent = subject(db, run, actor).await?;
    let read_db = db.read();
    let root = content_root(&read_db).await?;
    let row = attachment::Entity::find_by_id(id)
        .filter(attachment::Column::ConversationId.eq(run))
        .filter(attachment::Column::ActorId.eq(actor))
        .filter(attachment::Column::DeviceId.eq(&parent.device_id))
        .one(&read_db)
        .await?
        .ok_or_else(invalid)?;
    let mut metadata = decode(&row)?;
    let content = if row.available {
        read_content(&root, row.content_key.as_deref()).await?
    } else {
        vec![]
    };
    metadata
        .verify(&content)
        .map_err(|e| DbErr::Custom(e.message))?;
    if consume {
        metadata.last_accessed_at_unix_ms =
            touch_accessed_with_device(db, run, actor, &parent.device_id, id).await?;
    }
    Ok(PreparedAttachment { metadata, content })
}

/// Records a successful attachment read without re-reading or re-hashing file bytes.
pub async fn touch_accessed(
    db: &DatabaseConnection,
    run: &str,
    actor: &str,
    id: &str,
) -> Result<(), DbErr> {
    let parent = subject(db, run, actor).await?;
    touch_accessed_with_device(db, run, actor, &parent.device_id, id)
        .await
        .map(|_| ())
}

async fn touch_accessed_with_device(
    db: &DatabaseConnection,
    run: &str,
    actor: &str,
    device_id: &str,
    id: &str,
) -> Result<u64, DbErr> {
    let txn = crate::db::begin_write(db, agent_session::Entity).await?;
    lock_parent(&txn, run, actor, device_id, None).await?;
    let current = attachment::Entity::find_by_id(id)
        .select_only()
        .column(attachment::Column::LastAccessedAtUnixMs)
        .filter(attachment::Column::ConversationId.eq(run))
        .filter(attachment::Column::ActorId.eq(actor))
        .filter(attachment::Column::DeviceId.eq(device_id))
        .into_tuple::<i64>()
        .one(&txn)
        .await?
        .ok_or_else(invalid)?;
    let previous = u64::try_from(current).map_err(|_| invalid())?;
    let updated = std::cmp::max(database_time(&txn).await?, previous);
    attachment::Entity::update_many()
        .col_expr(
            attachment::Column::LastAccessedAtUnixMs,
            Expr::value(updated as i64),
        )
        .filter(attachment::Column::Id.eq(id))
        .exec(&txn)
        .await?;
    txn.commit().await?;
    Ok(updated)
}

async fn content_root(db: &impl ConnectionTrait) -> Result<std::path::PathBuf, DbErr> {
    let row = db
        .query_one_raw(Statement::from_string(
            DbBackend::Sqlite,
            "PRAGMA database_list",
        ))
        .await?
        .ok_or_else(invalid)?;
    let path: String = row.try_get("", "file")?;
    if path.is_empty() {
        return Err(DbErr::Custom(
            "Attachment storage requires a file-backed database".into(),
        ));
    }
    Ok(std::path::Path::new(&path)
        .parent()
        .ok_or_else(invalid)?
        .join("agent-attachments"))
}

fn content_path(root: &std::path::Path, key: &str) -> Result<std::path::PathBuf, DbErr> {
    if key.len() != 32 || !key.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(invalid());
    }
    Ok(root.join(key))
}

async fn read_content(root: &std::path::Path, key: Option<&str>) -> Result<Vec<u8>, DbErr> {
    use tokio::io::AsyncReadExt;
    let path = content_path(root, key.ok_or_else(invalid)?)?;
    let file = tokio::fs::File::open(path).await.map_err(|_| invalid())?;
    let limit = desk_diagnose_core::conversation_attachment::MAX_UPLOAD_BYTES
        .max(desk_diagnose_core::conversation_attachment::MAX_TEXT_BYTES);
    let mut content = Vec::new();
    file.take(limit as u64 + 1)
        .read_to_end(&mut content)
        .await
        .map_err(|_| invalid())?;
    if content.len() > limit {
        return Err(invalid());
    }
    Ok(content)
}

async fn write_content(root: &std::path::Path, content: &[u8]) -> Result<String, DbErr> {
    let key = uuid::Uuid::new_v4().simple().to_string();
    let path = content_path(root, &key)?;
    let bytes = content.to_vec();
    tokio::task::spawn_blocking(move || {
        desk_utils::durable_file::durable_atomic_write(
            &path,
            &bytes,
            desk_utils::durable_file::FileMode::OwnerOnly,
        )
    })
    .await
    .map_err(|e| DbErr::Custom(e.to_string()))?
    .map_err(|e| DbErr::Custom(e.to_string()))?;
    Ok(key)
}

/// Deletion is atomic for one bounded selection; a cross-subject ID aborts it.
pub async fn delete(
    db: &DatabaseConnection,
    run: &str,
    actor: &str,
    ids: &[String],
) -> Result<(), DbErr> {
    if ids.is_empty() || ids.len() > 32 {
        return Err(invalid());
    }
    let parent = subject(db, run, actor).await?;
    let txn = crate::db::begin_write(db, agent_session::Entity).await?;
    lock_parent(&txn, run, actor, &parent.device_id, None).await?;
    let time = database_time(&txn).await?;
    for id in ids {
        let row = attachment::Entity::find_by_id(id)
            .filter(attachment::Column::ConversationId.eq(run))
            .filter(attachment::Column::ActorId.eq(actor))
            .filter(attachment::Column::DeviceId.eq(&parent.device_id))
            .one(&txn)
            .await?
            .ok_or_else(invalid)?;
        let mut meta = decode(&row)?;
        if meta.availability != Availability::Available {
            continue;
        }
        meta.availability = Availability::Deleted { at_unix_ms: time };
        attachment::Entity::update_many()
            .col_expr(attachment::Column::Available, Expr::value(false))
            .col_expr(
                attachment::Column::MetadataJson,
                Expr::value(serde_json::to_string(&meta).map_err(|_| invalid())?),
            )
            .filter(attachment::Column::Id.eq(id))
            .exec(&txn)
            .await?;
    }
    txn.commit().await?;
    Ok(())
}

pub async fn usage(db: &DatabaseConnection, run: &str, actor: &str) -> Result<u64, DbErr> {
    let parent = subject(db, run, actor).await?;
    let used = attachment::Entity::find()
        .select_only()
        .column_as(attachment::Column::SizeBytes.sum(), "used")
        .filter(attachment::Column::ConversationId.eq(run))
        .filter(attachment::Column::ActorId.eq(actor))
        .filter(attachment::Column::DeviceId.eq(parent.device_id))
        .filter(attachment::Column::Available.eq(true))
        .into_tuple::<Option<i64>>()
        .one(db)
        .await?
        .flatten()
        .unwrap_or(0);
    u64::try_from(used).map_err(|_| invalid())
}

/// The SQLite writer reservation excludes concurrent file staging. Content
/// removal follows committed tombstones; a rollback never deletes live bytes.
/// Returns the subset of `ids` currently unavailable (evicted, deleted, or missing)
/// without reading attachment bodies.
pub async fn unavailable_attachment_ids(
    db: &DatabaseConnection,
    session: &PersistedAgentSession,
    ids: &[String],
) -> Result<std::collections::BTreeSet<String>, DbErr> {
    if ids.is_empty() {
        return Ok(std::collections::BTreeSet::new());
    }
    let rows: Vec<(String, bool)> = attachment::Entity::find()
        .select_only()
        .column(attachment::Column::Id)
        .column(attachment::Column::Available)
        .filter(attachment::Column::ConversationId.eq(&session.conversation_id))
        .filter(attachment::Column::ActorId.eq(&session.actor_id))
        .filter(attachment::Column::DeviceId.eq(&session.device_id))
        .filter(attachment::Column::Id.is_in(ids.iter().cloned()))
        .into_tuple()
        .all(db)
        .await?;
    let available: std::collections::HashSet<&str> = rows
        .iter()
        .filter_map(|(id, ok)| ok.then_some(id.as_str()))
        .collect();
    Ok(ids
        .iter()
        .filter(|id| !available.contains(id.as_str()))
        .cloned()
        .collect())
}

pub async fn cleanup(db: &DatabaseConnection) -> Result<(), DbErr> {
    let root = content_root(db).await?;
    cleanup_db_driven_phase(db, &root).await?;
    cleanup_disk_orphan_phase(db, &root).await?;
    Ok(())
}

async fn cleanup_db_driven_phase(
    db: &DatabaseConnection,
    root: &std::path::Path,
) -> Result<(), DbErr> {
    // Phase 1: Under a short write txn, mark orphan rows unavailable and gather
    // keys + empty-key orphan rows to delete without performing disk I/O inside SQLite locks.
    let (unlink_targets, delete_empty_ids) = {
        let txn = crate::db::begin_write(db, attachment::Entity).await?;
        let orphan = Expr::col(attachment::Column::ConversationId).not_in_subquery(
            sea_orm::sea_query::Query::select()
                .column(agent_session::Column::ConversationId)
                .from(agent_session::Entity)
                .to_owned(),
        );
        let rows = attachment::Entity::find()
            .filter(
                sea_orm::Condition::any().add(orphan).add(
                    sea_orm::Condition::all()
                        .add(attachment::Column::Available.eq(false))
                        .add(attachment::Column::ContentKey.is_not_null()),
                ),
            )
            .order_by_asc(attachment::Column::CreatedAtUnixMs)
            .limit(128)
            .all(&txn)
            .await?;
        if rows.is_empty() {
            txn.commit().await?;
            return Ok(());
        }
        let conv_ids: Vec<String> = rows
            .iter()
            .map(|r| r.conversation_id.clone())
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect();
        let live_sessions: std::collections::HashSet<String> = agent_session::Entity::find()
            .select_only()
            .column(agent_session::Column::ConversationId)
            .filter(agent_session::Column::ConversationId.is_in(conv_ids))
            .into_tuple::<String>()
            .all(&txn)
            .await?
            .into_iter()
            .collect();

        let mut unlink_targets = Vec::new();
        let mut mark_unavailable_ids = Vec::new();
        let mut delete_empty_ids = Vec::new();
        for row in rows {
            if let Some(key) = row.content_key {
                if row.available {
                    mark_unavailable_ids.push(row.id.clone());
                }
                unlink_targets.push((row.id, row.conversation_id, key));
            } else if !live_sessions.contains(&row.conversation_id) {
                delete_empty_ids.push(row.id);
            }
        }
        if !mark_unavailable_ids.is_empty() {
            attachment::Entity::update_many()
                .col_expr(attachment::Column::Available, Expr::value(false))
                .filter(attachment::Column::Id.is_in(mark_unavailable_ids))
                .filter(attachment::Column::Available.eq(true))
                .exec(&txn)
                .await?;
        }
        if !delete_empty_ids.is_empty() {
            attachment::Entity::delete_many()
                .filter(attachment::Column::Id.is_in(delete_empty_ids.clone()))
                .filter(attachment::Column::Available.eq(false))
                .filter(attachment::Column::ContentKey.is_null())
                .exec(&txn)
                .await?;
        }
        txn.commit().await?;
        (unlink_targets, delete_empty_ids)
    };
    let _ = delete_empty_ids;

    if unlink_targets.is_empty() {
        return Ok(());
    }

    // Phase 2: Unlink content files outside any DB transaction.
    let mut unlinked = Vec::with_capacity(unlink_targets.len());
    for (id, conversation_id, key) in unlink_targets {
        let path = content_path(root, &key)?;
        match tokio::fs::remove_file(path).await {
            Ok(()) => unlinked.push((id, conversation_id, key)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                unlinked.push((id, conversation_id, key));
            }
            Err(error) => return Err(DbErr::Custom(error.to_string())),
        }
    }

    // Phase 3: Conditionally clear content_key and delete rows whose session is absent.
    let txn = crate::db::begin_write(db, attachment::Entity).await?;
    let conv_ids: Vec<String> = unlinked
        .iter()
        .map(|(_, conv, _)| conv.clone())
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect();
    let live_sessions: std::collections::HashSet<String> = agent_session::Entity::find()
        .select_only()
        .column(agent_session::Column::ConversationId)
        .filter(agent_session::Column::ConversationId.is_in(conv_ids))
        .into_tuple::<String>()
        .all(&txn)
        .await?
        .into_iter()
        .collect();
    let mut delete_ids = Vec::new();
    for (id, conversation_id, key) in unlinked {
        let cleared = attachment::Entity::update_many()
            .col_expr(
                attachment::Column::ContentKey,
                Expr::value(Option::<String>::None),
            )
            .filter(attachment::Column::Id.eq(&id))
            .filter(attachment::Column::Available.eq(false))
            .filter(attachment::Column::ContentKey.eq(&key))
            .exec(&txn)
            .await?;
        if cleared.rows_affected == 1 && !live_sessions.contains(&conversation_id) {
            delete_ids.push(id);
        }
    }
    if !delete_ids.is_empty() {
        attachment::Entity::delete_many()
            .filter(attachment::Column::Id.is_in(delete_ids))
            .filter(attachment::Column::ContentKey.is_null())
            .exec(&txn)
            .await?;
    }
    txn.commit().await?;
    Ok(())
}

async fn cleanup_disk_orphan_phase(
    db: &DatabaseConnection,
    root: &std::path::Path,
) -> Result<(), DbErr> {
    const PENDING_DELETE_DIR: &str = ".pending-delete";
    let pending_dir = root.join(PENDING_DELETE_DIR);

    // Finish any staged `.pending-delete` unlinks left by an earlier crash, outside DB locks.
    if let Ok(mut pending_entries) = tokio::fs::read_dir(&pending_dir).await {
        while let Some(entry) = pending_entries
            .next_entry()
            .await
            .map_err(|error| DbErr::Custom(error.to_string()))?
        {
            if entry
                .file_type()
                .await
                .map_err(|error| DbErr::Custom(error.to_string()))?
                .is_file()
            {
                match tokio::fs::remove_file(entry.path()).await {
                    Ok(()) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => return Err(DbErr::Custom(error.to_string())),
                }
            }
        }
    }

    // Keep enumeration progress between bounded sweeps outside any write transaction.
    static SCAN: tokio::sync::Mutex<Option<(std::path::PathBuf, tokio::fs::ReadDir)>> =
        tokio::sync::Mutex::const_new(None);
    let candidates = {
        let mut scan = SCAN.lock().await;
        if scan.as_ref().is_none_or(|(path, _)| path != root) {
            *scan = None;
            match tokio::fs::read_dir(root).await {
                Ok(files) => *scan = Some((root.to_path_buf(), files)),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
                Err(error) => return Err(DbErr::Custom(error.to_string())),
            }
        }
        let mut found = Vec::new();
        for _ in 0..1024 {
            let Some(file) = scan
                .as_mut()
                .ok_or_else(invalid)?
                .1
                .next_entry()
                .await
                .map_err(|error| DbErr::Custom(error.to_string()))?
            else {
                *scan = None;
                break;
            };
            let key = file.file_name().to_string_lossy().into_owned();
            if key == PENDING_DELETE_DIR {
                continue;
            }
            let temporary = key
                .strip_prefix('.')
                .and_then(|value| value.strip_suffix(".tmp"))
                .and_then(|value| value.split_once('.'))
                .is_some_and(|(id, nonce)| {
                    content_path(root, id).is_ok() && nonce.parse::<u128>().is_ok()
                });
            if !temporary && content_path(root, &key).is_err() {
                continue;
            }
            if !file
                .file_type()
                .await
                .map_err(|error| DbErr::Custom(error.to_string()))?
                .is_file()
            {
                continue;
            }
            found.push((key, file.path(), temporary));
        }
        found
    };

    if candidates.is_empty() {
        return Ok(());
    }

    // Hold a short SQLite writer reservation per bounded batch to exclude concurrent
    // `insert_in` staging while checking live DB references and moving orphans into
    // `.pending-delete/`, limiting how long the single writer connection stays blocked.
    const ORPHAN_RENAME_BATCH_SIZE: usize = 32;
    let mut pending_dir_ready = false;
    for batch in candidates.chunks(ORPHAN_RENAME_BATCH_SIZE) {
        let moved_paths = {
            let txn = crate::db::begin_write(db, attachment::Entity).await?;
            let non_temp_keys: Vec<String> = batch
                .iter()
                .filter_map(|(key, _, temp)| (!temp).then_some(key.clone()))
                .collect();
            let referenced: std::collections::HashSet<String> = if non_temp_keys.is_empty() {
                std::collections::HashSet::new()
            } else {
                attachment::Entity::find()
                    .select_only()
                    .column(attachment::Column::ContentKey)
                    .filter(attachment::Column::ContentKey.is_in(non_temp_keys))
                    .into_tuple::<Option<String>>()
                    .all(&txn)
                    .await?
                    .into_iter()
                    .flatten()
                    .collect()
            };

            let mut moved = Vec::new();
            for (key, path, temporary) in batch {
                if !temporary && referenced.contains(key) {
                    continue;
                }
                if !pending_dir_ready {
                    tokio::fs::create_dir_all(&pending_dir)
                        .await
                        .map_err(|error| DbErr::Custom(error.to_string()))?;
                    pending_dir_ready = true;
                }
                let dest = pending_dir.join(format!("{}.{}", key, uuid::Uuid::new_v4().simple()));
                match tokio::fs::rename(path, &dest).await {
                    Ok(()) => moved.push(dest),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => return Err(DbErr::Custom(error.to_string())),
                }
            }
            txn.commit().await?;
            moved
        };

        // Unlink moved files completely outside the write transaction before the next batch.
        for path in moved_paths {
            match tokio::fs::remove_file(path).await {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(DbErr::Custom(error.to_string())),
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;

/// Internal original-result resolution under the caller's existing subject fence.
/// This path never renews LRU or acquires a nested transaction.
pub(crate) async fn restore_results(
    db: &impl ConnectionTrait,
    session: &mut PersistedAgentSession,
) -> Result<(), desk_agent_protocol::AgentError> {
    if !session.conversation.iter().any(|m| m.raw_result.is_some()) {
        return Ok(());
    }
    let run = session.conversation_id.clone();
    let actor = session.actor_id.clone();
    let device = session.device_id.clone();
    let root = content_root(db).await.map_err(|_| {
        desk_diagnose_core::conversation_attachment::invalid("Attachment storage is unavailable")
    })?;
    desk_diagnose_core::conversation_attachment::delivery::resolve_with(session, |id| {
        let run = &run;
        let actor = &actor;
        let device = &device;
        let root = &root;
        async move {
            let read = async {
                let row = attachment::Entity::find_by_id(id)
                    .filter(attachment::Column::ConversationId.eq(run))
                    .filter(attachment::Column::ActorId.eq(actor))
                    .filter(attachment::Column::DeviceId.eq(device))
                    .one(db)
                    .await?
                    .ok_or_else(invalid)?;
                let metadata = decode(&row)?;
                let content = if row.available {
                    read_content(root, row.content_key.as_deref()).await?
                } else {
                    vec![]
                };
                metadata
                    .verify(&content)
                    .map_err(|error| DbErr::Custom(error.message))?;
                Ok::<_, DbErr>(PreparedAttachment { metadata, content })
            }
            .await;
            read.map_err(|_| {
                desk_diagnose_core::conversation_attachment::invalid(
                    "Original attachment is unavailable",
                )
            })
        }
    })
    .await
}
