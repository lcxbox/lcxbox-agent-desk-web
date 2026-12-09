//! Shared staging lifecycle for owner-uploaded conversation text files.
//!
//! Hosts call these helpers inside their own database transactions and pass
//! server timestamps; this module manages `agent_upload` rows only.

use std::collections::{BTreeMap, HashSet};

use desk_agent_protocol::{AgentError, AgentErrorKind};
use desk_diagnose_core::chat::ChatMessage;
use desk_diagnose_core::conversation_attachment::batch::PreparedAttachment;
use desk_diagnose_core::conversation_attachment::upload::{
    MAX_STAGED_UPLOADS_PER_OWNER, MAX_UPLOADS_PER_MESSAGE, PreparedUpload, attachment_record,
};
use desk_diagnose_core::session::{OwnerUploadRef, PersistedAgentSession};
use desk_utils::error::DeskErrorCode;
use sea_orm::sea_query::Query;
use sea_orm::{
    ColumnTrait, Condition, ConnectionTrait, DbErr, EntityTrait, PaginatorTrait, QueryFilter, Set,
};

use crate::entity::agent_main_request as request;
use crate::entity::agent_upload as upload;
use crate::secret_store::UNBOUND_RETENTION_MS;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StagedUpload {
    pub id: String,
    pub file_name: String,
    pub media_type: String,
    pub size_bytes: u64,
    pub line_count: u64,
    pub content: Vec<u8>,
}

impl TryFrom<upload::Model> for StagedUpload {
    type Error = UploadStoreError;

    fn try_from(model: upload::Model) -> Result<Self, Self::Error> {
        let size_bytes = u64::try_from(model.size_bytes).map_err(|_| UploadStoreError::Invalid)?;
        let line_count = u64::try_from(model.line_count).map_err(|_| UploadStoreError::Invalid)?;
        Ok(Self {
            id: model.id,
            file_name: model.file_name,
            media_type: model.media_type,
            size_bytes,
            line_count,
            content: model.content,
        })
    }
}

#[derive(Debug)]
pub enum UploadStoreError {
    LimitReached,
    Unavailable,
    Invalid,
    Database(DbErr),
}

impl From<DbErr> for UploadStoreError {
    fn from(error: DbErr) -> Self {
        Self::Database(error)
    }
}

/// Inserts a newly validated text upload for `owner_user_id` if under the
/// per-owner 16 staged-file soft cap.
pub async fn stage(
    db: &impl ConnectionTrait,
    owner_user_id: &str,
    prepared: &PreparedUpload,
    now_ms: i64,
) -> Result<StagedUpload, UploadStoreError> {
    if owner_user_id.is_empty() {
        return Err(UploadStoreError::Invalid);
    }
    let count = upload::Entity::find()
        .filter(upload::Column::OwnerUserId.eq(owner_user_id))
        .filter(upload::Column::RequestId.is_null())
        .count(db)
        .await?;
    if count >= MAX_STAGED_UPLOADS_PER_OWNER as u64 {
        return Err(UploadStoreError::LimitReached);
    }

    let id = uuid::Uuid::new_v4().simple().to_string();
    let size_i64 = i64::try_from(prepared.size_bytes).map_err(|_| UploadStoreError::Invalid)?;
    let line_i64 = i64::try_from(prepared.line_count).map_err(|_| UploadStoreError::Invalid)?;
    let active = upload::ActiveModel {
        id: Set(id.clone()),
        owner_user_id: Set(owner_user_id.to_owned()),
        request_id: Set(None),
        file_name: Set(prepared.file_name.clone()),
        media_type: Set(prepared.media_type.clone()),
        size_bytes: Set(size_i64),
        line_count: Set(line_i64),
        content: Set(prepared.content.clone()),
        created_at: Set(now_ms),
    };
    upload::Entity::insert(active).exec(db).await?;
    Ok(StagedUpload {
        id,
        file_name: prepared.file_name.clone(),
        media_type: prepared.media_type.clone(),
        size_bytes: prepared.size_bytes,
        line_count: prepared.line_count,
        content: prepared.content.clone(),
    })
}

/// Deletes unlinked staged uploads owned by `owner_user_id`.
pub async fn delete_staged(
    db: &impl ConnectionTrait,
    owner_user_id: &str,
    ids: &[String],
) -> Result<u64, UploadStoreError> {
    if owner_user_id.is_empty() || ids.is_empty() {
        return Ok(0);
    }
    Ok(upload::Entity::delete_many()
        .filter(upload::Column::OwnerUserId.eq(owner_user_id))
        .filter(upload::Column::RequestId.is_null())
        .filter(upload::Column::Id.is_in(ids.iter().cloned()))
        .exec(db)
        .await?
        .rows_affected)
}

fn ensure_unique_ids(ids: &[String]) -> Result<(), UploadStoreError> {
    let mut seen = HashSet::with_capacity(ids.len());
    for id in ids {
        if id.is_empty() || !seen.insert(id.as_str()) {
            return Err(UploadStoreError::Unavailable);
        }
    }
    Ok(())
}

/// Links staged unlinked uploads belonging to `owner_user_id` to a newly
/// created queued request. Fails with [`UploadStoreError::Unavailable`] unless
/// every requested ID exists unlinked under `owner_user_id`.
pub async fn link_request(
    txn: &impl ConnectionTrait,
    owner_user_id: &str,
    ids: &[String],
    request_id: &str,
) -> Result<(), UploadStoreError> {
    if ids.is_empty() {
        return Ok(());
    }
    if owner_user_id.is_empty() || request_id.is_empty() {
        return Err(UploadStoreError::Invalid);
    }
    ensure_unique_ids(ids)?;
    let updated = upload::Entity::update_many()
        .set(upload::ActiveModel {
            request_id: Set(Some(request_id.to_owned())),
            ..Default::default()
        })
        .filter(upload::Column::OwnerUserId.eq(owner_user_id))
        .filter(upload::Column::RequestId.is_null())
        .filter(upload::Column::Id.is_in(ids.iter().cloned()))
        .exec(txn)
        .await?;
    if updated.rows_affected != ids.len() as u64 {
        return Err(UploadStoreError::Unavailable);
    }
    Ok(())
}

/// Consumes unlinked staged uploads for a native owner admission in exact
/// `ids` order.
pub async fn take_entered(
    txn: &impl ConnectionTrait,
    owner_user_id: &str,
    ids: &[String],
) -> Result<Vec<StagedUpload>, UploadStoreError> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    if owner_user_id.is_empty() {
        return Err(UploadStoreError::Invalid);
    }
    ensure_unique_ids(ids)?;
    let rows = upload::Entity::find()
        .filter(upload::Column::OwnerUserId.eq(owner_user_id))
        .filter(upload::Column::RequestId.is_null())
        .filter(upload::Column::Id.is_in(ids.iter().cloned()))
        .all(txn)
        .await?;
    if rows.len() != ids.len() {
        return Err(UploadStoreError::Unavailable);
    }
    let deleted = upload::Entity::delete_many()
        .filter(upload::Column::OwnerUserId.eq(owner_user_id))
        .filter(upload::Column::RequestId.is_null())
        .filter(upload::Column::Id.is_in(ids.iter().cloned()))
        .exec(txn)
        .await?;
    if deleted.rows_affected != ids.len() as u64 {
        return Err(UploadStoreError::Unavailable);
    }
    order_staged(rows, ids)
}

/// Consumes staged uploads linked to a queued request on activation in exact
/// `expected_ids` order.
pub async fn take_request(
    txn: &impl ConnectionTrait,
    owner_user_id: &str,
    request_id: &str,
    expected_ids: &[String],
) -> Result<Vec<StagedUpload>, UploadStoreError> {
    if expected_ids.is_empty() {
        return Ok(Vec::new());
    }
    if owner_user_id.is_empty() || request_id.is_empty() {
        return Err(UploadStoreError::Invalid);
    }
    ensure_unique_ids(expected_ids)?;
    let rows = upload::Entity::find()
        .filter(upload::Column::OwnerUserId.eq(owner_user_id))
        .filter(upload::Column::RequestId.eq(request_id))
        .all(txn)
        .await?;
    if rows.len() != expected_ids.len() {
        return Err(UploadStoreError::Unavailable);
    }
    let deleted = upload::Entity::delete_many()
        .filter(upload::Column::OwnerUserId.eq(owner_user_id))
        .filter(upload::Column::RequestId.eq(request_id))
        .exec(txn)
        .await?;
    if deleted.rows_affected != expected_ids.len() as u64 {
        return Err(UploadStoreError::Unavailable);
    }
    order_staged(rows, expected_ids)
}

fn order_staged(
    rows: Vec<upload::Model>,
    expected_ids: &[String],
) -> Result<Vec<StagedUpload>, UploadStoreError> {
    let mut by_id: BTreeMap<String, StagedUpload> = BTreeMap::new();
    for row in rows {
        let staged = StagedUpload::try_from(row)?;
        by_id.insert(staged.id.clone(), staged);
    }
    let mut ordered = Vec::with_capacity(expected_ids.len());
    for id in expected_ids {
        let staged = by_id.remove(id).ok_or(UploadStoreError::Unavailable)?;
        ordered.push(staged);
    }
    Ok(ordered)
}

impl UploadStoreError {
    pub fn into_agent_error(self) -> AgentError {
        match self {
            Self::LimitReached => AgentError {
                kind: AgentErrorKind::InvalidInput,
                message: "Too many pending uploaded files; send or remove existing files first"
                    .into(),
                retryable: false,
                safe_for_model: true,
                error_code: Some(DeskErrorCode::AI_UPLOAD_LIMIT_REACHED.code()),
            },
            Self::Unavailable => AgentError {
                kind: AgentErrorKind::InvalidInput,
                message: "One or more attached files are no longer available; please remove and re-upload them"
                    .into(),
                retryable: false,
                safe_for_model: true,
                error_code: Some(DeskErrorCode::AI_UPLOAD_UNAVAILABLE.code()),
            },
            Self::Invalid => AgentError {
                kind: AgentErrorKind::InvalidInput,
                message: "Invalid upload reference".into(),
                retryable: false,
                safe_for_model: false,
                error_code: Some(DeskErrorCode::INVALID_PARAMS.code()),
            },
            Self::Database(error) => AgentError {
                kind: AgentErrorKind::Internal,
                message: format!("upload storage failed: {error}"),
                retryable: false,
                safe_for_model: false,
                error_code: None,
            },
        }
    }
}

/// Enforces the per-message upload count ceiling (`<= 8`).
pub fn validate_upload_count(upload_ids: &[String]) -> Result<(), AgentError> {
    if upload_ids.len() > MAX_UPLOADS_PER_MESSAGE {
        return Err(AgentError {
            kind: AgentErrorKind::InvalidInput,
            message: format!(
                "At most {MAX_UPLOADS_PER_MESSAGE} files can be attached to one message"
            ),
            retryable: false,
            safe_for_model: true,
            error_code: Some(DeskErrorCode::AI_UPLOAD_TOO_LARGE.code()),
        });
    }
    Ok(())
}

/// Consumes staged uploads for an admitted input inside the admission
/// transaction, builds verified attachment records bound to `message`, and
/// registers their `attN` / `owner_uploads` session links before session save.
pub async fn admit_input_uploads(
    txn: &impl ConnectionTrait,
    session: &mut PersistedAgentSession,
    actor_id: &str,
    request_id: Option<&str>,
    message: &ChatMessage,
    upload_ids: &[String],
    now_unix_ms: u64,
) -> Result<Vec<PreparedAttachment>, AgentError> {
    validate_upload_count(upload_ids)?;
    if upload_ids.is_empty() {
        return Ok(Vec::new());
    }
    let staged = match request_id {
        Some(request_id) => take_request(txn, actor_id, request_id, upload_ids).await,
        None => take_entered(txn, actor_id, upload_ids).await,
    }
    .map_err(UploadStoreError::into_agent_error)?;

    let mut refs = Vec::with_capacity(staged.len());
    let mut attachments = Vec::with_capacity(staged.len());
    for item in staged {
        let prepared = PreparedUpload {
            file_name: item.file_name,
            media_type: item.media_type,
            content: item.content,
            size_bytes: item.size_bytes,
            line_count: item.line_count,
        };
        let attachment = attachment_record(
            &item.id,
            &session.conversation_id,
            &session.actor_id,
            &session.device_id,
            &message.message_id,
            message.data_envelope.as_ref(),
            &prepared,
            now_unix_ms,
        )?;
        refs.push(OwnerUploadRef {
            attachment_id: item.id,
            message_id: message.message_id.clone(),
            file_name: prepared.file_name,
            media_type: prepared.media_type,
            size_bytes: prepared.size_bytes,
            line_count: prepared.line_count,
        });
        attachments.push(attachment);
    }
    session.admit_owner_uploads(&message.message_id, refs)?;
    Ok(attachments)
}

/// Removes staged uploads linked to unactivated requests that are cancelled or removed.
pub async fn delete_for_requests(
    txn: &impl ConnectionTrait,
    request_ids: &[String],
) -> Result<u64, DbErr> {
    if request_ids.is_empty() {
        return Ok(0);
    }
    Ok(upload::Entity::delete_many()
        .filter(upload::Column::RequestId.is_in(request_ids.iter().cloned()))
        .exec(txn)
        .await?
        .rows_affected)
}

/// Removes all staged uploads owned by `owner_user_id` on account deletion.
pub async fn delete_for_owner(
    txn: &impl ConnectionTrait,
    owner_user_id: &str,
) -> Result<u64, DbErr> {
    if owner_user_id.is_empty() {
        return Ok(0);
    }
    Ok(upload::Entity::delete_many()
        .filter(upload::Column::OwnerUserId.eq(owner_user_id))
        .exec(txn)
        .await?
        .rows_affected)
}

/// Removes staged uploads older than [`UNBOUND_RETENTION_MS`] (24h) except rows
/// still linked to an active queued request.
pub async fn purge_unbound_expired(db: &impl ConnectionTrait, now_ms: i64) -> Result<u64, DbErr> {
    let queued = Query::select()
        .column(request::Column::RequestId)
        .from(request::Entity)
        .and_where(request::Column::State.eq(crate::main_request::QUEUED))
        .to_owned();
    Ok(upload::Entity::delete_many()
        .filter(upload::Column::CreatedAt.lt(now_ms.saturating_sub(UNBOUND_RETENTION_MS)))
        .filter(
            Condition::any()
                .add(upload::Column::RequestId.is_null())
                .add(upload::Column::RequestId.not_in_subquery(queued)),
        )
        .exec(db)
        .await?
        .rows_affected)
}

#[cfg(test)]
mod tests {
    use super::*;
    use desk_diagnose_core::conversation_attachment::upload::prepare_upload;
    use sea_orm::{Database, TransactionTrait};

    async fn setup_db() -> sea_orm::DatabaseConnection {
        let db = Database::connect("sqlite::memory:").await.unwrap();
        let builder = crate::entity::register_schema(db.get_schema_builder());
        builder.sync(&db).await.unwrap();
        db
    }

    #[tokio::test]
    async fn stage_limit_delete_link_take_order_and_purge() {
        let db = setup_db().await;
        let p = prepare_upload("app.log", b"line1\nline2").unwrap();

        let mut ids = Vec::new();
        for i in 0..16 {
            let staged = stage(&db, "owner-1", &p, 1000 + i).await.unwrap();
            assert_eq!(staged.id.len(), 32);
            ids.push(staged.id);
        }
        assert!(matches!(
            stage(&db, "owner-1", &p, 2000).await,
            Err(UploadStoreError::LimitReached)
        ));

        // Linking frees unlinked stage slots and protects against owner delete_staged.
        let linked_pair = vec![ids[0].clone(), ids[1].clone()];
        let txn = db.begin().await.unwrap();
        link_request(&txn, "owner-1", &linked_pair, "req-1")
            .await
            .unwrap();
        request::Entity::insert(request::ActiveModel {
            request_id: Set("req-1".into()),
            actor_id: Set("owner-1".into()),
            conversation_id: Set("conv-1".into()),
            client_message_id: Set("m-1".into()),
            submission_sha256: Set("h".repeat(64)),
            state: Set(crate::main_request::QUEUED.into()),
            failure: Set(None),
            coordinated: Set(false),
            coordination_attempts: Set(0),
            retry_at_ms: Set(None),
            activation_attempts: Set(0),
            activation_retry_at_ms: Set(None),
            activation_claim: Set(0),
            failure_error_code: Set(None),
            pending_input_json: Set(None),
            reply_connection_id: Set(None),
            input_revision: Set(None),
            accepted_at_ms: Set(1000),
            updated_at_ms: Set(1000),
            ..Default::default()
        })
        .exec(&txn)
        .await
        .unwrap();
        txn.commit().await.unwrap();

        // Wrong owner cannot delete; owner cannot delete linked rows via delete_staged.
        assert_eq!(delete_staged(&db, "other", &ids[2..4]).await.unwrap(), 0);
        assert_eq!(
            delete_staged(&db, "owner-1", &linked_pair).await.unwrap(),
            0
        );
        assert_eq!(delete_staged(&db, "owner-1", &ids[2..4]).await.unwrap(), 2);

        // take_entered preserves requested order and deletes rows atomically.
        let take_ids = vec![ids[5].clone(), ids[4].clone()];
        let txn = db.begin().await.unwrap();
        let taken = take_entered(&txn, "owner-1", &take_ids).await.unwrap();
        assert_eq!(taken[0].id, ids[5]);
        assert_eq!(taken[1].id, ids[4]);
        assert!(matches!(
            take_entered(&txn, "owner-1", &take_ids).await,
            Err(UploadStoreError::Unavailable)
        ));
        txn.commit().await.unwrap();

        // Purge after 24h keeps req-1's linked uploads while removing expired unlinked ones.
        let expired = purge_unbound_expired(&db, 1000 + UNBOUND_RETENTION_MS + 10_000)
            .await
            .unwrap();
        assert_eq!(expired, 10);

        // Wrong owner or mismatched list cannot take_request.
        let txn = db.begin().await.unwrap();
        assert!(matches!(
            take_request(&txn, "other", "req-1", &linked_pair).await,
            Err(UploadStoreError::Unavailable)
        ));
        let taken_req = take_request(&txn, "owner-1", "req-1", &[ids[1].clone(), ids[0].clone()])
            .await
            .unwrap();
        assert_eq!(taken_req[0].id, ids[1]);
        assert_eq!(taken_req[1].id, ids[0]);
        txn.commit().await.unwrap();

        // delete_for_owner & delete_for_requests clean remaining rows.
        let extra = stage(&db, "owner-2", &p, 5000).await.unwrap();
        let txn = db.begin().await.unwrap();
        link_request(&txn, "owner-2", std::slice::from_ref(&extra.id), "req-2")
            .await
            .unwrap();
        assert_eq!(
            delete_for_requests(&txn, &["req-2".into()]).await.unwrap(),
            1
        );
        stage(&txn, "owner-2", &p, 5001).await.unwrap();
        assert_eq!(delete_for_owner(&txn, "owner-2").await.unwrap(), 1);
        txn.commit().await.unwrap();
    }
}
