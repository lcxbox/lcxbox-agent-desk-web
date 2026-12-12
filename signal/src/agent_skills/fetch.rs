//! Only server-generated archive ids are used as file names.
use crate::entity::agent_skill_fetch as entity;
use desk_agent_data_store::skill_store::{SkillStoreError, fetch};
use sea_orm::{ColumnTrait, ConnectionTrait, DbErr, EntityTrait, QueryFilter, QuerySelect};
use std::path::PathBuf;

async fn root<C: ConnectionTrait>(db: &C) -> Result<PathBuf, SkillStoreError> {
    super::assets::resolve_root(db, None)
        .await?
        .map(|path| path.with_file_name("agent-skill-fetches"))
        .ok_or_else(|| DbErr::Custom("Skill archive directory unavailable".into()).into())
}

fn io(error: std::io::Error) -> SkillStoreError {
    DbErr::Custom(format!("Skill archive storage: {error}")).into()
}

pub async fn stage<C: ConnectionTrait>(
    db: &C,
    scope: &str,
    actor: &str,
    result: &desk_agent_protocol::ai_agent::skill::GitHubSkillFetchResult,
    bytes: Vec<u8>,
) -> Result<(), SkillStoreError> {
    let dir = root(db).await?;
    tokio::fs::create_dir_all(&dir).await.map_err(io)?;
    fetch::stage_on(db, scope, actor, result, None).await?;
    tokio::fs::write(dir.join(&result.fetch_id), bytes)
        .await
        .map_err(io)
}

pub async fn read<C: ConnectionTrait>(db: &C, id: String) -> Result<Vec<u8>, SkillStoreError> {
    tokio::fs::read(root(db).await?.join(id)).await.map_err(io)
}

pub async fn purge<C: ConnectionTrait>(db: &C, now: i64) -> Result<(), SkillStoreError> {
    let ids: Vec<String> = entity::Entity::find()
        .select_only()
        .column(entity::Column::FetchId)
        .filter(entity::Column::ExpiresAtMs.lte(now))
        .into_tuple()
        .all(db)
        .await?;
    if ids.is_empty() {
        return Ok(());
    }
    let dir = root(db).await?;
    for id in ids {
        if let Err(error) = tokio::fs::remove_file(dir.join(id)).await
            && error.kind() != std::io::ErrorKind::NotFound
        {
            return Err(io(error));
        }
    }
    fetch::purge_on(db, now).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use desk_agent_protocol::ai_agent::skill::{GitHubSkillFetchResult, SkillArchiveInspection};
    use sea_orm::{Database, Schema};

    #[tokio::test]
    async fn staged_archive_lives_beside_sqlite_until_expiry() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::connect(format!(
            "sqlite://{}?mode=rwc",
            dir.path().join("signal.db").display()
        ))
        .await
        .unwrap();
        let backend = db.get_database_backend();
        db.execute(&Schema::new(backend).create_table_from_entity(entity::Entity))
            .await
            .unwrap();
        let result = GitHubSkillFetchResult {
            fetch_id: "staged".into(),
            repo_ref: "test/example@HEAD".into(),
            suggested_member: None,
            inspection: SkillArchiveInspection { entries: vec![] },
            expires_at_ms: 50,
        };
        stage(&db, "personal", "1", &result, vec![4, 5])
            .await
            .unwrap();
        purge(&db, 49).await.unwrap();
        assert_eq!(
            read(&db, result.fetch_id.clone()).await.unwrap(),
            vec![4, 5]
        );
        let row = entity::Entity::find_by_id(&result.fetch_id)
            .one(&db)
            .await
            .unwrap()
            .unwrap();
        assert!(row.archive.is_none());
        purge(&db, 50).await.unwrap();
        assert!(
            entity::Entity::find_by_id(&result.fetch_id)
                .one(&db)
                .await
                .unwrap()
                .is_none()
        );
        assert!(!dir.path().join("agent-skill-fetches/staged").exists());
    }
}
