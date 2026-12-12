//! Staging never creates a skill. Resolved input follows the normal scan and save path.
use super::{SkillStoreError, service::SkillServiceError};
use crate::{
    entity::agent_skill_fetch as fetch,
    skill_package::{PackageError, archive},
};
use base64::Engine;
use desk_agent_protocol::ai_agent::skill::{GitHubSkillFetchResult, SkillPackageInput};
use sea_orm::{ColumnTrait, ConnectionTrait, DbErr, EntityTrait, QueryFilter, Set};

pub fn inspect(
    bytes: &[u8],
    repo_ref: String,
    subdir: Option<&str>,
    now: i64,
) -> Result<GitHubSkillFetchResult, PackageError> {
    let inspection = archive::inspect_archive(bytes)?;
    let suggested_member = subdir.and_then(|dir| {
        inspection
            .entries
            .iter()
            .find(|e| {
                e.member_root
                    .split_once('/')
                    .is_some_and(|(_, path)| path == dir)
            })
            .map(|e| e.member_root.clone())
    });
    Ok(GitHubSkillFetchResult {
        fetch_id: uuid::Uuid::new_v4().to_string(),
        repo_ref,
        suggested_member,
        expires_at_ms: now + 86_400_000,
        inspection,
    })
}

pub async fn stage_on<C: ConnectionTrait>(
    db: &C,
    scope: &str,
    actor: &str,
    result: &GitHubSkillFetchResult,
    archive: Option<Vec<u8>>,
) -> Result<(), DbErr> {
    fetch::Entity::insert(fetch::ActiveModel {
        fetch_id: Set(result.fetch_id.clone()),
        scope_key: Set(scope.to_owned()),
        actor_id: Set(actor.to_owned()),
        repo_ref: Set(result.repo_ref.clone()),
        expires_at_ms: Set(result.expires_at_ms),
        archive: Set(archive),
    })
    .exec_without_returning(db)
    .await?;
    Ok(())
}

pub async fn resolve_on<C: ConnectionTrait>(
    db: &C,
    scope: &str,
    actor: &str,
    input: &mut SkillPackageInput,
    now: i64,
    read_file: impl AsyncFnOnce(String) -> Result<Vec<u8>, SkillStoreError>,
) -> Result<(), SkillServiceError> {
    let Some(id) = input.fetch_id.take() else {
        return Ok(());
    };
    if input.zip_base64.is_some()
        || input.skill_md.is_some()
        || !input.files.is_empty()
        || input.retained_asset_paths.is_some()
    {
        return Err(PackageError::InvalidField("fetchId").into());
    }
    let row = fetch::Entity::find_by_id(id)
        .filter(fetch::Column::ScopeKey.eq(scope))
        .filter(fetch::Column::ActorId.eq(actor))
        .filter(fetch::Column::ExpiresAtMs.gt(now))
        .one(db)
        .await?
        .ok_or(SkillStoreError::NotFound)?;
    let bytes = match row.archive {
        Some(bytes) => bytes,
        None => read_file(row.fetch_id).await?,
    };
    input.zip_base64 = Some(base64::engine::general_purpose::STANDARD.encode(bytes));
    Ok(())
}

pub async fn purge_on<C: ConnectionTrait>(db: &C, now: i64) -> Result<(), DbErr> {
    fetch::Entity::delete_many()
        .filter(fetch::Column::ExpiresAtMs.lte(now))
        .exec(db)
        .await?;
    Ok(())
}
