//! OSS SQLite + sibling `agent-skill-assets/` storage for static binary skill assets.

use crate::entity::agent_skill_asset as entity;
use desk_agent_data_store::{
    skill_package::PackageAsset,
    skill_store::{
        SkillStoreError,
        assets::{
            SkillAssetStoragePort, StoredSkillAssetBlob, StoredSkillAssetMeta, asset_kind,
            select_retained_assets,
        },
    },
};
use sea_orm::{
    ColumnTrait, ConnectionTrait, DbBackend, DbErr, EntityTrait, QueryFilter, QueryOrder,
    QuerySelect, Set, Statement,
};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

/// Host-local asset port for OSS signal. Production instances use `Default`
/// (resolving `<db_dir>/agent-skill-assets`); tests on `sqlite::memory:` may
/// inject an explicit tempdir root via [`SignalSkillAssetPort::with_root`].
#[derive(Debug, Default, Clone)]
pub struct SignalSkillAssetPort {
    root_override: Option<PathBuf>,
}

impl SignalSkillAssetPort {
    pub fn with_root(root: PathBuf) -> Self {
        Self {
            root_override: Some(root),
        }
    }
}

fn backend_err(msg: impl Into<String>) -> SkillStoreError {
    SkillStoreError::Backend(DbErr::Custom(msg.into()))
}

fn asset_key(skill_id: &str, sha256: &str) -> String {
    format!("{skill_id}/{sha256}")
}

fn validate_key(key: &str) -> Result<(&str, &str), SkillStoreError> {
    let Some((skill_id, sha256)) = key.split_once('/') else {
        return Err(backend_err("invalid skill asset key"));
    };
    let valid_skill = !skill_id.is_empty()
        && skill_id.len() <= 64
        && skill_id.bytes().all(|b| b.is_ascii_alphanumeric());
    let valid_sha = sha256.len() == 64
        && sha256
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
    if !valid_skill || !valid_sha {
        return Err(backend_err("invalid skill asset key components"));
    }
    Ok((skill_id, sha256))
}

pub(super) async fn resolve_root<C: ConnectionTrait>(
    db: &C,
    root_override: Option<&Path>,
) -> Result<Option<PathBuf>, SkillStoreError> {
    if let Some(root) = root_override {
        return Ok(Some(root.to_path_buf()));
    }
    let row = db
        .query_one_raw(Statement::from_string(
            DbBackend::Sqlite,
            "PRAGMA database_list",
        ))
        .await?
        .ok_or_else(|| backend_err("missing SQLite database path"))?;
    let file: String = row.try_get("", "file")?;
    if file.is_empty() {
        return Ok(None);
    }
    let parent = Path::new(&file)
        .parent()
        .ok_or_else(|| backend_err("invalid SQLite database directory"))?;
    Ok(Some(parent.join("agent-skill-assets")))
}

async fn unreferenced_after_delete<C: ConnectionTrait>(
    db: &C,
    candidate_keys: BTreeSet<String>,
) -> Result<Vec<String>, SkillStoreError> {
    if candidate_keys.is_empty() {
        return Ok(Vec::new());
    }
    let remaining: Vec<String> = entity::Entity::find()
        .filter(entity::Column::ContentKey.is_in(candidate_keys.iter().cloned()))
        .select_only()
        .column(entity::Column::ContentKey)
        .into_tuple()
        .all(db)
        .await?;
    let live: BTreeSet<String> = remaining.into_iter().collect();
    Ok(candidate_keys.difference(&live).cloned().collect())
}

#[async_trait::async_trait]
impl<C: ConnectionTrait + Sync> SkillAssetStoragePort<C> for SignalSkillAssetPort {
    async fn list_asset_metas_on(
        &self,
        db: &C,
        skill_id: &str,
        version: i64,
    ) -> Result<Vec<StoredSkillAssetMeta>, SkillStoreError> {
        let rows = entity::Entity::find()
            .filter(entity::Column::SkillId.eq(skill_id))
            .filter(entity::Column::Version.eq(version))
            .order_by_asc(entity::Column::Path)
            .select_only()
            .columns([
                entity::Column::Path,
                entity::Column::MediaType,
                entity::Column::SizeBytes,
                entity::Column::Sha256,
            ])
            .into_tuple::<(String, String, i64, String)>()
            .all(db)
            .await?;
        Ok(rows
            .into_iter()
            .map(|(path, media_type, size_bytes, sha256)| {
                let kind = asset_kind(&path);
                StoredSkillAssetMeta {
                    path,
                    kind,
                    media_type,
                    size_bytes: size_bytes.max(0) as u64,
                    sha256,
                }
            })
            .collect())
    }

    async fn load_assets_on(
        &self,
        db: &C,
        skill_id: &str,
        version: i64,
    ) -> Result<Vec<StoredSkillAssetBlob>, SkillStoreError> {
        let rows = entity::Entity::find()
            .filter(entity::Column::SkillId.eq(skill_id))
            .filter(entity::Column::Version.eq(version))
            .order_by_asc(entity::Column::Path)
            .all(db)
            .await?;
        if rows.is_empty() {
            return Ok(Vec::new());
        }
        let root = resolve_root(db, self.root_override.as_deref())
            .await?
            .ok_or_else(|| backend_err("skill asset storage requires a file-backed database"))?;
        let mut blobs = Vec::with_capacity(rows.len());
        for row in rows {
            let (dir, leaf) = validate_key(&row.content_key)?;
            let path_on_disk = root.join(dir).join(leaf);
            let bytes = tokio::fs::read(&path_on_disk)
                .await
                .map_err(|error| backend_err(format!("read skill asset failed: {error}")))?;
            let kind = asset_kind(&row.path);
            blobs.push(StoredSkillAssetBlob {
                meta: StoredSkillAssetMeta {
                    path: row.path,
                    kind,
                    media_type: row.media_type,
                    size_bytes: row.size_bytes.max(0) as u64,
                    sha256: row.sha256,
                },
                bytes,
            });
        }
        Ok(blobs)
    }

    async fn store_assets_on(
        &self,
        db: &C,
        skill_id: &str,
        version: i64,
        assets: &[PackageAsset],
        now_ms: i64,
    ) -> Result<(), SkillStoreError> {
        if assets.is_empty() {
            return Ok(());
        }
        let root = resolve_root(db, self.root_override.as_deref())
            .await?
            .ok_or_else(|| backend_err("skill asset storage requires a file-backed database"))?;
        for asset in assets {
            let key = asset_key(skill_id, &asset.sha256);
            let (dir, leaf) = validate_key(&key)?;
            let target = root.join(dir).join(leaf);
            let bytes = asset.bytes.clone();
            tokio::task::spawn_blocking(move || {
                if let Some(parent) = target.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                desk_utils::durable_file::durable_atomic_write(
                    &target,
                    &bytes,
                    desk_utils::durable_file::FileMode::OwnerOnly,
                )
            })
            .await
            .map_err(|error| backend_err(error.to_string()))?
            .map_err(|error| backend_err(error.to_string()))?;

            entity::Entity::insert(entity::ActiveModel {
                skill_id: Set(skill_id.to_owned()),
                version: Set(version),
                path: Set(asset.path.clone()),
                media_type: Set(asset.media_type.clone()),
                size_bytes: Set(asset.bytes.len() as i64),
                sha256: Set(asset.sha256.clone()),
                content_key: Set(key),
                created_at_ms: Set(now_ms),
                ..Default::default()
            })
            .exec_without_returning(db)
            .await?;
        }
        Ok(())
    }

    async fn retain_assets_on(
        &self,
        db: &C,
        skill_id: &str,
        from_version: i64,
        to_version: i64,
        paths: &[String],
        now_ms: i64,
    ) -> Result<Vec<StoredSkillAssetMeta>, SkillStoreError> {
        if paths.is_empty() {
            return Ok(Vec::new());
        }
        let existing = entity::Entity::find()
            .filter(entity::Column::SkillId.eq(skill_id))
            .filter(entity::Column::Version.eq(from_version))
            .order_by_asc(entity::Column::Path)
            .all(db)
            .await?;
        let chosen = select_retained_assets(
            existing.iter().map(|row| {
                (
                    row.path.as_str(),
                    row.size_bytes.max(0) as usize,
                    row.clone(),
                )
            }),
            paths,
        )?;
        let mut metas = Vec::with_capacity(chosen.len());
        for row in chosen {
            entity::Entity::insert(entity::ActiveModel {
                skill_id: Set(skill_id.to_owned()),
                version: Set(to_version),
                path: Set(row.path.clone()),
                media_type: Set(row.media_type.clone()),
                size_bytes: Set(row.size_bytes),
                sha256: Set(row.sha256.clone()),
                content_key: Set(row.content_key),
                created_at_ms: Set(now_ms),
                ..Default::default()
            })
            .exec_without_returning(db)
            .await?;
            let kind = asset_kind(&row.path);
            metas.push(StoredSkillAssetMeta {
                path: row.path,
                kind,
                media_type: row.media_type,
                size_bytes: row.size_bytes.max(0) as u64,
                sha256: row.sha256,
            });
        }
        Ok(metas)
    }

    async fn delete_versions_lte_on(
        &self,
        db: &C,
        skill_id: &str,
        max_version: i64,
    ) -> Result<Vec<String>, SkillStoreError> {
        let keys: BTreeSet<String> = entity::Entity::find()
            .filter(entity::Column::SkillId.eq(skill_id))
            .filter(entity::Column::Version.lte(max_version))
            .select_only()
            .column(entity::Column::ContentKey)
            .into_tuple::<String>()
            .all(db)
            .await?
            .into_iter()
            .collect();
        if keys.is_empty() {
            return Ok(Vec::new());
        }
        entity::Entity::delete_many()
            .filter(entity::Column::SkillId.eq(skill_id))
            .filter(entity::Column::Version.lte(max_version))
            .exec(db)
            .await?;
        unreferenced_after_delete(db, keys).await
    }

    async fn delete_skill_assets_on(
        &self,
        db: &C,
        skill_ids: &[String],
    ) -> Result<Vec<String>, SkillStoreError> {
        if skill_ids.is_empty() {
            return Ok(Vec::new());
        }
        let keys: BTreeSet<String> = entity::Entity::find()
            .filter(entity::Column::SkillId.is_in(skill_ids.iter().cloned()))
            .select_only()
            .column(entity::Column::ContentKey)
            .into_tuple::<String>()
            .all(db)
            .await?
            .into_iter()
            .collect();
        if keys.is_empty() {
            return Ok(Vec::new());
        }
        entity::Entity::delete_many()
            .filter(entity::Column::SkillId.is_in(skill_ids.iter().cloned()))
            .exec(db)
            .await?;
        unreferenced_after_delete(db, keys).await
    }
}

/// Unlinks unreferenced asset files strictly after the caller's DB commit.
/// Re-checks `agent_skill_asset` per key so a concurrent upload sharing the same
/// content-addressed key is never deleted.
pub async fn unlink_asset_keys<C: ConnectionTrait>(
    db: &C,
    root_override: Option<&Path>,
    keys: &[String],
) {
    if keys.is_empty() {
        return;
    }
    let Ok(Some(root)) = resolve_root(db, root_override).await else {
        return;
    };
    for key in keys {
        let still_referenced = entity::Entity::find()
            .filter(entity::Column::ContentKey.eq(key.as_str()))
            .one(db)
            .await;
        match still_referenced {
            Ok(Some(_)) => continue,
            Err(error) => {
                log::warn!("Skipping skill asset unlink for {key} after DB check error: {error}");
                continue;
            }
            Ok(None) => {}
        }
        let Ok((dir, leaf)) = validate_key(key) else {
            continue;
        };
        let skill_dir = root.join(dir);
        let file = skill_dir.join(leaf);
        match tokio::fs::remove_file(&file).await {
            Ok(()) => {
                let _ = tokio::fs::remove_dir(&skill_dir).await;
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                log::warn!("Failed to unlink skill asset {}: {error}", file.display());
            }
        }
    }
}

const ORPHAN_MTIME_GRACE: std::time::Duration = std::time::Duration::from_secs(300);

/// Sweeps any asset file in `<db_dir>/agent-skill-assets/` that has no live
/// row in `agent_skill_asset` and is older than the in-flight upload grace window.
pub async fn cleanup_orphan_assets(
    db: &crate::config::connection::DatabaseConnection,
) -> Result<u64, DbErr> {
    let root = match resolve_root(db, None).await {
        Ok(Some(root)) => root,
        Ok(None) => return Ok(0),
        Err(SkillStoreError::Backend(err)) => return Err(err),
        Err(_) => return Ok(0),
    };
    cleanup_orphan_assets_in(db, &root).await
}

async fn cleanup_orphan_assets_in<C: ConnectionTrait>(db: &C, root: &Path) -> Result<u64, DbErr> {
    cleanup_orphan_assets_in_with_grace(db, root, ORPHAN_MTIME_GRACE).await
}

async fn cleanup_orphan_assets_in_with_grace<C: ConnectionTrait>(
    db: &C,
    root: &Path,
    grace: std::time::Duration,
) -> Result<u64, DbErr> {
    let root_path = root.to_path_buf();
    let candidates = tokio::task::spawn_blocking(move || {
        let now = std::time::SystemTime::now();
        let mut candidates: Vec<(String, PathBuf, PathBuf)> = Vec::new();
        let Ok(skill_dirs) = std::fs::read_dir(&root_path) else {
            return candidates;
        };
        for entry in skill_dirs.flatten() {
            let dir_path = entry.path();
            if !dir_path.is_dir() {
                continue;
            }
            let Some(skill_id) = dir_path.file_name().and_then(|s| s.to_str()) else {
                continue;
            };
            let Ok(files) = std::fs::read_dir(&dir_path) else {
                continue;
            };
            for file_entry in files.flatten() {
                let file_path = file_entry.path();
                if !file_path.is_file() {
                    continue;
                }
                let Ok(meta) = std::fs::metadata(&file_path) else {
                    continue;
                };
                let Ok(modified) = meta.modified() else {
                    continue;
                };
                let age = now.duration_since(modified).unwrap_or_default();
                if age < grace {
                    continue;
                }
                let Some(sha) = file_path.file_name().and_then(|s| s.to_str()) else {
                    continue;
                };
                candidates.push((asset_key(skill_id, sha), dir_path.clone(), file_path));
            }
        }
        candidates
    })
    .await
    .map_err(|error| DbErr::Custom(error.to_string()))?;

    if candidates.is_empty() {
        return Ok(0);
    }
    let mut live: BTreeSet<String> = BTreeSet::new();
    for chunk in candidates.chunks(256) {
        let found: Vec<String> = entity::Entity::find()
            .select_only()
            .column(entity::Column::ContentKey)
            .filter(entity::Column::ContentKey.is_in(chunk.iter().map(|(k, _, _)| k.clone())))
            .into_tuple::<String>()
            .all(db)
            .await?;
        live.extend(found);
    }
    let to_remove: Vec<(PathBuf, PathBuf)> = candidates
        .into_iter()
        .filter(|(key, _, _)| !live.contains(key))
        .map(|(_, dir_path, file_path)| (dir_path, file_path))
        .collect();
    if to_remove.is_empty() {
        return Ok(0);
    }
    tokio::task::spawn_blocking(move || {
        let now = std::time::SystemTime::now();
        let mut removed = 0u64;
        for (dir_path, file_path) in to_remove {
            let Ok(meta) = std::fs::metadata(&file_path) else {
                continue;
            };
            let Ok(modified) = meta.modified() else {
                continue;
            };
            if now.duration_since(modified).unwrap_or_default() < grace {
                continue;
            }
            if std::fs::remove_file(&file_path).is_ok() {
                removed += 1;
                let _ = std::fs::remove_dir(&dir_path);
            }
        }
        Ok(removed)
    })
    .await
    .map_err(|error| DbErr::Custom(error.to_string()))?
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine as _;
    use desk_agent_data_store::skill_store::{self, RETAINED_VERSIONS, service};
    use desk_agent_protocol::ai_agent::skill::{
        SkillCreate, SkillManualOrigin, SkillPackageInput, SkillUpdate,
    };
    use sea_orm::TransactionTrait;

    fn crc32_ieee(data: &[u8]) -> u32 {
        let mut crc = 0xffff_ffff_u32;
        for &b in data {
            crc ^= u32::from(b);
            for _ in 0..8 {
                crc = if (crc & 1) != 0 {
                    (crc >> 1) ^ 0xedb8_8320
                } else {
                    crc >> 1
                };
            }
        }
        !crc
    }

    fn stored_zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut central = Vec::new();
        for (name, data) in entries {
            let name_bytes = name.as_bytes();
            let crc = crc32_ieee(data);
            let len = data.len() as u32;
            let name_len = name_bytes.len() as u16;
            let offset = out.len() as u32;
            out.extend_from_slice(&0x0403_4b50_u32.to_le_bytes());
            out.extend_from_slice(&20_u16.to_le_bytes());
            out.extend_from_slice(&0_u16.to_le_bytes());
            out.extend_from_slice(&0_u16.to_le_bytes());
            out.extend_from_slice(&0_u16.to_le_bytes());
            out.extend_from_slice(&0_u16.to_le_bytes());
            out.extend_from_slice(&crc.to_le_bytes());
            out.extend_from_slice(&len.to_le_bytes());
            out.extend_from_slice(&len.to_le_bytes());
            out.extend_from_slice(&name_len.to_le_bytes());
            out.extend_from_slice(&0_u16.to_le_bytes());
            out.extend_from_slice(name_bytes);
            out.extend_from_slice(data);

            central.extend_from_slice(&0x0201_4b50_u32.to_le_bytes());
            central.extend_from_slice(&20_u16.to_le_bytes());
            central.extend_from_slice(&20_u16.to_le_bytes());
            central.extend_from_slice(&0_u16.to_le_bytes());
            central.extend_from_slice(&0_u16.to_le_bytes());
            central.extend_from_slice(&0_u16.to_le_bytes());
            central.extend_from_slice(&0_u16.to_le_bytes());
            central.extend_from_slice(&crc.to_le_bytes());
            central.extend_from_slice(&len.to_le_bytes());
            central.extend_from_slice(&len.to_le_bytes());
            central.extend_from_slice(&name_len.to_le_bytes());
            central.extend_from_slice(&0_u16.to_le_bytes());
            central.extend_from_slice(&0_u16.to_le_bytes());
            central.extend_from_slice(&0_u16.to_le_bytes());
            central.extend_from_slice(&0_u16.to_le_bytes());
            central.extend_from_slice(&0_u32.to_le_bytes());
            central.extend_from_slice(&offset.to_le_bytes());
            central.extend_from_slice(name_bytes);
        }
        let cd_offset = out.len() as u32;
        let cd_size = central.len() as u32;
        let count = entries.len() as u16;
        out.extend_from_slice(&central);
        out.extend_from_slice(&0x0605_4b50_u32.to_le_bytes());
        out.extend_from_slice(&0_u16.to_le_bytes());
        out.extend_from_slice(&0_u16.to_le_bytes());
        out.extend_from_slice(&count.to_le_bytes());
        out.extend_from_slice(&count.to_le_bytes());
        out.extend_from_slice(&cd_size.to_le_bytes());
        out.extend_from_slice(&cd_offset.to_le_bytes());
        out.extend_from_slice(&0_u16.to_le_bytes());
        out
    }

    #[tokio::test]
    async fn signal_asset_port_shares_keys_unlinks_post_commit_and_sweeps_orphans() {
        let db = crate::config::test_support::Database::connect("sqlite::memory:")
            .await
            .unwrap();
        crate::db::initialize_schema(&db).await.unwrap();
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("agent-skill-assets");
        let port = SignalSkillAssetPort::with_root(root.clone());

        let zip_bytes = stored_zip(&[
            (
                "design/SKILL.md",
                b"---\nname: design\ndescription: D\n---\nUse font.",
            ),
            ("design/assets/Inter.ttf", b"\x00\x01\x00\x00FONT"),
            ("design/templates/guide.pdf", b"%PDF-1.4\nhello"),
        ]);
        let scope = skill_store::personal_scope("1");
        let created = service::create_from_input_on(
            &db,
            &scope,
            &SkillCreate {
                package: SkillPackageInput {
                    zip_base64: Some(base64::engine::general_purpose::STANDARD.encode(zip_bytes)),
                    ..Default::default()
                },
                scan_id: None,
            },
            &port,
            1,
        )
        .await
        .unwrap();
        let skill_id = created.skill.skill_id.clone();

        let blobs = port.load_assets_on(&db, &skill_id, 1).await.unwrap();
        assert_eq!(blobs.len(), 2);
        let font_sha = &blobs[0].meta.sha256;
        let pdf_sha = &blobs[1].meta.sha256;
        assert!(root.join(&skill_id).join(font_sha).exists());
        assert!(root.join(&skill_id).join(pdf_sha).exists());

        // Rolled back delete preserves DB rows; file was not unlinked because unlink runs post-commit.
        let rolled = db.begin().await.unwrap();
        let candidate_keys = skill_store::delete_on(&rolled, &scope, &skill_id, 1, &port)
            .await
            .unwrap();
        assert_eq!(candidate_keys.len(), 2);
        rolled.rollback().await.unwrap();
        assert!(root.join(&skill_id).join(font_sha).exists());

        // Retain only Inter.ttf through eviction of v1: pdf is unreferenced & unlinked, font stays.
        let mut rev = 1;
        let mut unlinked = Vec::new();
        for ts in 2..=(RETAINED_VERSIONS + 2) {
            let (updated, keys) = service::update_from_input_on(
                &db,
                &scope,
                &skill_id,
                &SkillUpdate {
                    expected_revision: rev,
                    enabled: None,
                    package: Some(SkillPackageInput {
                        skill_md: Some(format!("---\nname: design\ndescription: D\n---\nv{ts}")),
                        retained_asset_paths: Some(vec!["assets/Inter.ttf".into()]),
                        ..Default::default()
                    }),
                    origin: Some(SkillManualOrigin::Edited),
                    scan_id: None,
                },
                &port,
                ts,
            )
            .await
            .unwrap();
            rev = updated.skill.revision;
            unlink_asset_keys(&db, Some(&root), &keys).await;
            unlinked.extend(keys);
        }
        assert_eq!(unlinked, vec![asset_key(&skill_id, pdf_sha)]);
        assert!(!root.join(&skill_id).join(pdf_sha).exists());
        assert!(root.join(&skill_id).join(font_sha).exists());

        // Unlinking a key that is still referenced in DB must leave the file intact.
        unlink_asset_keys(&db, Some(&root), &[asset_key(&skill_id, font_sha)]).await;
        assert!(root.join(&skill_id).join(font_sha).exists());

        // Orphan sweep preserves files inside the grace window and removes aged orphans.
        let orphan_file = root.join(&skill_id).join("f".repeat(64));
        std::fs::write(&orphan_file, b"orphan").unwrap();
        assert_eq!(cleanup_orphan_assets_in(&db, &root).await.unwrap(), 0);
        assert!(orphan_file.exists());
        assert_eq!(
            cleanup_orphan_assets_in_with_grace(&db, &root, std::time::Duration::ZERO)
                .await
                .unwrap(),
            1
        );
        assert!(!orphan_file.exists());
        assert!(root.join(&skill_id).join(font_sha).exists());

        let del_keys = skill_store::delete_on(&db, &scope, &skill_id, rev, &port)
            .await
            .unwrap();
        unlink_asset_keys(&db, Some(&root), &del_keys).await;
        assert!(!root.join(&skill_id).exists());
    }
}
