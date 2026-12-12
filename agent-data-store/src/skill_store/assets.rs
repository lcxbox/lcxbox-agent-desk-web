//! Transactional host port for binary skill assets.

use super::SkillStoreError;
use crate::skill_package::{MAX_ASSETS, MAX_ASSETS_TOTAL_BYTES, PackageAsset};
use desk_agent_protocol::ai_agent::skill::{SkillFileMeta, SkillResourceKind};
use sea_orm::ConnectionTrait;
use std::collections::{BTreeMap, BTreeSet};

/// Lightweight metadata of one persisted static binary asset.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredSkillAssetMeta {
    pub path: String,
    pub kind: SkillResourceKind,
    pub media_type: String,
    pub size_bytes: u64,
    pub sha256: String,
}

impl StoredSkillAssetMeta {
    pub fn file_meta(&self) -> SkillFileMeta {
        SkillFileMeta {
            path: self.path.clone(),
            kind: self.kind,
            language: None,
            size_bytes: self.size_bytes,
            is_binary: true,
            media_type: Some(self.media_type.clone()),
        }
    }

    pub fn diff_stub(&self) -> PackageAsset {
        PackageAsset {
            path: self.path.clone(),
            kind: self.kind,
            media_type: self.media_type.clone(),
            sha256: self.sha256.clone(),
            bytes: Vec::new(),
        }
    }
}

/// Complete binary asset blob read from host storage for bundling and
/// device-side materialization.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredSkillAssetBlob {
    pub meta: StoredSkillAssetMeta,
    pub bytes: Vec<u8>,
}

/// Host-injected storage port inside the skill transaction. Manager stores
/// `content_bytes` in PostgreSQL; OSS stores `content_key` in SQLite plus
/// files under `agent-skill-assets/` and unlinks returned keys after `commit()`.
#[async_trait::async_trait]
pub trait SkillAssetStoragePort<C: ConnectionTrait + Sync>: Send + Sync {
    async fn list_asset_metas_on(
        &self,
        db: &C,
        skill_id: &str,
        version: i64,
    ) -> Result<Vec<StoredSkillAssetMeta>, SkillStoreError>;

    async fn load_assets_on(
        &self,
        db: &C,
        skill_id: &str,
        version: i64,
    ) -> Result<Vec<StoredSkillAssetBlob>, SkillStoreError>;

    async fn store_assets_on(
        &self,
        db: &C,
        skill_id: &str,
        version: i64,
        assets: &[PackageAsset],
        now_ms: i64,
    ) -> Result<(), SkillStoreError>;

    async fn retain_assets_on(
        &self,
        db: &C,
        skill_id: &str,
        from_version: i64,
        to_version: i64,
        paths: &[String],
        now_ms: i64,
    ) -> Result<Vec<StoredSkillAssetMeta>, SkillStoreError>;

    async fn delete_versions_lte_on(
        &self,
        db: &C,
        skill_id: &str,
        max_version: i64,
    ) -> Result<Vec<String>, SkillStoreError>;

    async fn delete_skill_assets_on(
        &self,
        db: &C,
        skill_ids: &[String],
    ) -> Result<Vec<String>, SkillStoreError>;
}

pub fn asset_kind(path: &str) -> SkillResourceKind {
    match path.split('/').next() {
        Some("references" | "rules") => SkillResourceKind::Reference,
        _ => SkillResourceKind::Asset,
    }
}

/// Validates and orders `requested_paths` against `existing` assets of the base version.
pub fn select_retained_assets<'a, T>(
    existing: impl IntoIterator<Item = (&'a str, usize, T)>,
    requested_paths: &[String],
) -> Result<Vec<T>, SkillStoreError> {
    let by_path: BTreeMap<&str, (usize, T)> = existing
        .into_iter()
        .map(|(path, size, item)| (path, (size, item)))
        .collect();
    let mut seen = BTreeSet::new();
    let mut selected = Vec::with_capacity(requested_paths.len());
    let mut total_bytes = 0usize;
    let mut normalized: Vec<&str> = requested_paths.iter().map(String::as_str).collect();
    normalized.sort_unstable();
    for path in normalized {
        if !seen.insert(path) {
            return Err(SkillStoreError::InvalidAssetSelection);
        }
        let Some((size, item)) = by_path.get(path) else {
            return Err(SkillStoreError::InvalidAssetSelection);
        };
        if selected.len() >= MAX_ASSETS {
            return Err(SkillStoreError::Limit("binary skill assets"));
        }
        total_bytes = total_bytes
            .checked_add(*size)
            .ok_or(SkillStoreError::Limit("binary skill asset bytes"))?;
        if total_bytes > MAX_ASSETS_TOTAL_BYTES {
            return Err(SkillStoreError::Limit("binary skill asset bytes"));
        }
        selected.push(path);
        let _ = item;
    }
    let mut map = by_path;
    let mut out = Vec::with_capacity(selected.len());
    for path in selected {
        if let Some((_, item)) = map.remove(path) {
            out.push(item);
        }
    }
    Ok(out)
}

/// Null-object asset port for text-only tests.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopSkillAssetStoragePort;

#[async_trait::async_trait]
impl<C: ConnectionTrait + Sync> SkillAssetStoragePort<C> for NoopSkillAssetStoragePort {
    async fn list_asset_metas_on(
        &self,
        _db: &C,
        _skill_id: &str,
        _version: i64,
    ) -> Result<Vec<StoredSkillAssetMeta>, SkillStoreError> {
        Ok(Vec::new())
    }

    async fn load_assets_on(
        &self,
        _db: &C,
        _skill_id: &str,
        _version: i64,
    ) -> Result<Vec<StoredSkillAssetBlob>, SkillStoreError> {
        Ok(Vec::new())
    }

    async fn store_assets_on(
        &self,
        _db: &C,
        _skill_id: &str,
        _version: i64,
        assets: &[PackageAsset],
        _now_ms: i64,
    ) -> Result<(), SkillStoreError> {
        if assets.is_empty() {
            Ok(())
        } else {
            Err(SkillStoreError::Backend(sea_orm::DbErr::Custom(
                "binary skill asset storage is not configured".into(),
            )))
        }
    }

    async fn retain_assets_on(
        &self,
        _db: &C,
        _skill_id: &str,
        _from_version: i64,
        _to_version: i64,
        paths: &[String],
        _now_ms: i64,
    ) -> Result<Vec<StoredSkillAssetMeta>, SkillStoreError> {
        if paths.is_empty() {
            Ok(Vec::new())
        } else {
            Err(SkillStoreError::InvalidAssetSelection)
        }
    }

    async fn delete_versions_lte_on(
        &self,
        _db: &C,
        _skill_id: &str,
        _max_version: i64,
    ) -> Result<Vec<String>, SkillStoreError> {
        Ok(Vec::new())
    }

    async fn delete_skill_assets_on(
        &self,
        _db: &C,
        _skill_ids: &[String],
    ) -> Result<Vec<String>, SkillStoreError> {
        Ok(Vec::new())
    }
}
