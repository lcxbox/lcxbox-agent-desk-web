//! Deterministic archive resolution and packing for `materialize_skill_bundle`.

use super::{PLATFORM_SCOPE, SkillStoreError, assets, package_of, skill, version, version_on};
use desk_agent_protocol::computer_use::{
    MAX_SKILL_BUNDLE_PREVIEW_PATHS, SkillBundleEntryRef, SkillBundleMaterializeConfirmationDto,
    encode_skill_bundle, skill_bundle_sha256, validate_relative_path,
};
use desk_diagnose_core::{
    skill_materialize::SkillMaterializePreflightInput, skills::bundled_package,
};
use sea_orm::{ColumnTrait, ConnectionTrait, EntityTrait, QueryFilter};
use std::collections::{BTreeMap, BTreeSet};

/// Resolved bundle confirmation metadata and deterministic `LCXSKB01` byte stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedSkillBundle {
    pub skill_id: String,
    pub confirmation: SkillBundleMaterializeConfirmationDto,
    pub bundle_bytes: Vec<u8>,
}

enum LoadedTarget {
    Bundled {
        name: &'static str,
        source: &'static str,
        refs: Vec<(&'static str, &'static str)>,
    },
    Stored {
        skill: Box<skill::Model>,
        version: Box<version::Model>,
    },
}

fn find_bundled(name: &str, disabled_bundled: &[String]) -> Result<LoadedTarget, SkillStoreError> {
    if disabled_bundled.iter().any(|disabled| disabled == name) {
        return Err(SkillStoreError::NotFound);
    }
    let Some((source, refs)) = bundled_package(name) else {
        return Err(SkillStoreError::NotFound);
    };
    Ok(LoadedTarget::Bundled {
        name: desk_diagnose_core::skills::bundled_names()
            .iter()
            .copied()
            .find(|&bundled| bundled == name)
            .ok_or(SkillStoreError::NotFound)?,
        source,
        refs,
    })
}

async fn find_enabled_stored_by_name<C: ConnectionTrait>(
    db: &C,
    scope_keys: &[String],
    personal_only: bool,
    name: &str,
) -> Result<Option<LoadedTarget>, SkillStoreError> {
    let mut query = skill::Entity::find()
        .filter(skill::Column::Name.eq(name))
        .filter(skill::Column::Enabled.eq(true))
        .filter(skill::Column::ScopeKey.is_in(scope_keys.iter().cloned()));
    if personal_only {
        query = query.filter(skill::Column::ScopeKey.ne(PLATFORM_SCOPE));
    } else {
        query = query.filter(skill::Column::ScopeKey.eq(PLATFORM_SCOPE));
    }
    let Some(row) = query.one(db).await? else {
        return Ok(None);
    };
    let ver = version_on(db, &row.skill_id, row.current_version)
        .await?
        .ok_or(SkillStoreError::NotFound)?;
    Ok(Some(LoadedTarget::Stored {
        skill: Box::new(row),
        version: Box::new(ver),
    }))
}

async fn resolve_target<C: ConnectionTrait>(
    db: &C,
    scope_keys: &[String],
    disabled_bundled: &[String],
    request: &SkillMaterializePreflightInput,
) -> Result<LoadedTarget, SkillStoreError> {
    if let (Some(pinned_id), Some(pinned_version)) =
        (&request.pinned_skill_id, request.pinned_version)
    {
        if let Some(name) = pinned_id.strip_prefix("bundled/") {
            if pinned_version != 1 {
                return Err(SkillStoreError::NotFound);
            }
            return find_bundled(name, disabled_bundled);
        }
        let ver_i64 = i64::try_from(pinned_version).map_err(|_| SkillStoreError::NotFound)?;
        let row = skill::Entity::find()
            .filter(skill::Column::SkillId.eq(pinned_id))
            .filter(skill::Column::Enabled.eq(true))
            .filter(skill::Column::ScopeKey.is_in(scope_keys.iter().cloned()))
            .one(db)
            .await?
            .ok_or(SkillStoreError::NotFound)?;
        let ver = version_on(db, &row.skill_id, ver_i64)
            .await?
            .ok_or(SkillStoreError::NotFound)?;
        return Ok(LoadedTarget::Stored {
            skill: Box::new(row),
            version: Box::new(ver),
        });
    }

    let requested = request.skill_ref.trim();
    if let Some(name) = requested.strip_prefix("bundled/") {
        return find_bundled(name, disabled_bundled);
    }
    if let Some(name) = requested.strip_prefix("platform/") {
        return find_enabled_stored_by_name(db, scope_keys, false, name)
            .await?
            .ok_or(SkillStoreError::NotFound);
    }
    if let Some(name) = requested.strip_prefix("personal/") {
        return find_enabled_stored_by_name(db, scope_keys, true, name)
            .await?
            .ok_or(SkillStoreError::NotFound);
    }
    if requested.contains('/') {
        return Err(SkillStoreError::NotFound);
    }

    // Match `SkillCatalog::resolve` precedence: bundled, then platform, then personal.
    if let Ok(bundled) = find_bundled(requested, disabled_bundled) {
        return Ok(bundled);
    }
    if let Some(platform) = find_enabled_stored_by_name(db, scope_keys, false, requested).await? {
        return Ok(platform);
    }
    find_enabled_stored_by_name(db, scope_keys, true, requested)
        .await?
        .ok_or(SkillStoreError::NotFound)
}

/// Resolve a skill (pinned if already loaded, or by enabled `skill_ref`) and pack its
/// deterministic `LCXSKB01` binary stream + owner confirmation summary.
pub async fn resolve_materialize_bundle_on<C: ConnectionTrait + Sync>(
    db: &C,
    scope_keys: &[String],
    disabled_bundled: &[String],
    assets: &dyn assets::SkillAssetStoragePort<C>,
    request: &SkillMaterializePreflightInput,
) -> Result<ResolvedSkillBundle, SkillStoreError> {
    let target = resolve_target(db, scope_keys, disabled_bundled, request).await?;
    let mut entries: BTreeMap<String, (Vec<u8>, bool)> = BTreeMap::new();
    let (skill_id, skill_name, skill_version) = match target {
        LoadedTarget::Bundled { name, source, refs } => {
            entries.insert("SKILL.md".into(), (source.as_bytes().to_vec(), false));
            for (path, text) in refs {
                validate_relative_path(path).map_err(|_| SkillStoreError::InvalidAssetSelection)?;
                if entries
                    .insert(path.to_owned(), (text.as_bytes().to_vec(), false))
                    .is_some()
                {
                    return Err(SkillStoreError::Conflict);
                }
            }
            (format!("bundled/{name}"), name.to_owned(), 1u64)
        }
        LoadedTarget::Stored { skill, version } => {
            let pkg = package_of(&skill.name, &version)?;
            entries.insert(
                "SKILL.md".into(),
                (pkg.render_skill_md().into_bytes(), false),
            );
            for resource in pkg.resources {
                validate_relative_path(&resource.path)
                    .map_err(|_| SkillStoreError::InvalidAssetSelection)?;
                if entries
                    .insert(resource.path, (resource.text.into_bytes(), false))
                    .is_some()
                {
                    return Err(SkillStoreError::Conflict);
                }
            }
            if request.include_assets {
                for blob in assets
                    .load_assets_on(db, &skill.skill_id, version.version)
                    .await?
                {
                    validate_relative_path(&blob.meta.path)
                        .map_err(|_| SkillStoreError::InvalidAssetSelection)?;
                    if entries.insert(blob.meta.path, (blob.bytes, true)).is_some() {
                        return Err(SkillStoreError::Conflict);
                    }
                }
            }
            let ver_u64 = u64::try_from(version.version)
                .map_err(|_| SkillStoreError::InvalidAssetSelection)?;
            (skill.skill_id, skill.name, ver_u64)
        }
    };

    if !request.paths.is_empty() {
        let mut wanted = BTreeSet::new();
        for path in &request.paths {
            validate_relative_path(path).map_err(|_| SkillStoreError::InvalidAssetSelection)?;
            if !entries.contains_key(path) {
                return Err(SkillStoreError::InvalidAssetSelection);
            }
            wanted.insert(path.as_str());
        }
        entries.retain(|path, _| wanted.contains(path.as_str()));
    }
    if entries.is_empty() {
        return Err(SkillStoreError::InvalidAssetSelection);
    }
    if entries.len() > 512 {
        return Err(SkillStoreError::Limit("skill bundle files"));
    }

    let refs: Vec<SkillBundleEntryRef<'_>> = entries
        .iter()
        .map(|(path, (bytes, is_binary))| SkillBundleEntryRef {
            path: path.as_str(),
            is_binary: *is_binary,
            bytes: bytes.as_slice(),
        })
        .collect();
    let bundle_bytes =
        encode_skill_bundle(&refs).map_err(|_| SkillStoreError::Limit("skill bundle bytes"))?;
    let bundle_sha256 = skill_bundle_sha256(&bundle_bytes);
    let file_count =
        u32::try_from(entries.len()).map_err(|_| SkillStoreError::Limit("skill bundle files"))?;
    let asset_count = u32::try_from(entries.values().filter(|(_, bin)| *bin).count())
        .map_err(|_| SkillStoreError::Limit("skill bundle files"))?;
    let sample_paths = entries
        .keys()
        .take(MAX_SKILL_BUNDLE_PREVIEW_PATHS)
        .cloned()
        .collect();

    Ok(ResolvedSkillBundle {
        skill_id,
        confirmation: SkillBundleMaterializeConfirmationDto {
            skill_name,
            skill_version,
            target_directory_label: request.directory_display.clone(),
            include_assets: request.include_assets,
            bundle_sha256,
            file_count,
            asset_count,
            total_bytes: bundle_bytes.len() as u64,
            sample_paths,
        },
        bundle_bytes,
    })
}

/// Re-pack an already approved pinned skill bundle and verify its SHA-256 matches `expected_bundle_sha256`.
#[expect(clippy::too_many_arguments)]
pub async fn pack_approved_bundle_on<C: ConnectionTrait + Sync>(
    db: &C,
    scope_keys: &[String],
    disabled_bundled: &[String],
    assets: &dyn assets::SkillAssetStoragePort<C>,
    skill_id: &str,
    version: u64,
    include_assets: bool,
    paths: &[String],
    expected_bundle_sha256: &str,
) -> Result<Vec<u8>, SkillStoreError> {
    let request = SkillMaterializePreflightInput {
        skill_ref: skill_id.to_owned(),
        pinned_skill_id: Some(skill_id.to_owned()),
        pinned_version: Some(version),
        include_assets,
        paths: paths.to_vec(),
        directory_display: "/approved".into(),
        include_personal: scope_keys.iter().any(|scope| scope != PLATFORM_SCOPE),
    };
    let resolved =
        resolve_materialize_bundle_on(db, scope_keys, disabled_bundled, assets, &request).await?;
    if resolved.confirmation.bundle_sha256 != expected_bundle_sha256 {
        return Err(SkillStoreError::Conflict);
    }
    Ok(resolved.bundle_bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::skill_package::{PackageAsset, PackageResource, SkillPackage};
    use crate::skill_store::{
        PLATFORM_SCOPE, VersionSource, assets::SkillAssetStoragePort, create_on, personal_scope,
        service::visible_scopes,
    };
    use desk_agent_protocol::ai_agent::skill::{
        SkillExecutionContext, SkillOrigin, SkillResourceKind,
    };
    use desk_agent_protocol::computer_use::decode_skill_bundle;
    use sea_orm::{Database, DatabaseConnection, Schema};
    use std::collections::BTreeMap;
    use std::sync::Mutex;

    #[derive(Default)]
    struct MemoryAssetPort {
        blobs: Mutex<BTreeMap<(String, i64), Vec<StoredSkillAssetBlob>>>,
    }

    use super::assets::{
        StoredSkillAssetBlob, StoredSkillAssetMeta, asset_kind, select_retained_assets,
    };

    #[async_trait::async_trait]
    impl<C: ConnectionTrait + Sync> SkillAssetStoragePort<C> for MemoryAssetPort {
        async fn list_asset_metas_on(
            &self,
            _db: &C,
            skill_id: &str,
            version: i64,
        ) -> Result<Vec<StoredSkillAssetMeta>, SkillStoreError> {
            Ok(self
                .blobs
                .lock()
                .unwrap()
                .get(&(skill_id.into(), version))
                .map(|items| items.iter().map(|b| b.meta.clone()).collect())
                .unwrap_or_default())
        }

        async fn load_assets_on(
            &self,
            _db: &C,
            skill_id: &str,
            version: i64,
        ) -> Result<Vec<StoredSkillAssetBlob>, SkillStoreError> {
            Ok(self
                .blobs
                .lock()
                .unwrap()
                .get(&(skill_id.into(), version))
                .cloned()
                .unwrap_or_default())
        }

        async fn store_assets_on(
            &self,
            _db: &C,
            skill_id: &str,
            version: i64,
            items: &[PackageAsset],
            _now_ms: i64,
        ) -> Result<(), SkillStoreError> {
            let stored = items
                .iter()
                .map(|asset| StoredSkillAssetBlob {
                    meta: StoredSkillAssetMeta {
                        path: asset.path.clone(),
                        kind: asset_kind(&asset.path),
                        media_type: asset.media_type.clone(),
                        size_bytes: asset.bytes.len() as u64,
                        sha256: asset.sha256.clone(),
                    },
                    bytes: asset.bytes.clone(),
                })
                .collect();
            self.blobs
                .lock()
                .unwrap()
                .insert((skill_id.into(), version), stored);
            Ok(())
        }

        async fn retain_assets_on(
            &self,
            _db: &C,
            skill_id: &str,
            from_version: i64,
            to_version: i64,
            paths: &[String],
            _now_ms: i64,
        ) -> Result<Vec<StoredSkillAssetMeta>, SkillStoreError> {
            let existing = self
                .blobs
                .lock()
                .unwrap()
                .get(&(skill_id.into(), from_version))
                .cloned()
                .unwrap_or_default();
            let chosen = select_retained_assets(
                existing
                    .iter()
                    .map(|b| (b.meta.path.as_str(), b.bytes.len(), b.clone())),
                paths,
            )?;
            let metas = chosen.iter().map(|b| b.meta.clone()).collect();
            self.blobs
                .lock()
                .unwrap()
                .insert((skill_id.into(), to_version), chosen);
            Ok(metas)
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

    async fn db() -> DatabaseConnection {
        let db = Database::connect("sqlite::memory:").await.unwrap();
        crate::entity::register_schema(sea_orm::SchemaBuilder::new(Schema::new(
            db.get_database_backend(),
        )))
        .sync(&db)
        .await
        .unwrap();
        db
    }

    fn design_pkg(name: &str) -> SkillPackage {
        SkillPackage {
            name: name.into(),
            description: "Design kit".into(),
            compatibility: None,
            license: None,
            metadata: BTreeMap::new(),
            allowed_tools: None,
            disable_model_invocation: false,
            user_invocable: true,
            argument_hint: None,
            when_to_use: None,
            execution_context: SkillExecutionContext::Inline,
            interface: None,
            dependencies: None,
            body: "Use the bundled font and guide.".into(),
            resources: vec![PackageResource {
                path: "references/guide.md".into(),
                kind: SkillResourceKind::Reference,
                language: None,
                text: "typography notes".into(),
            }],
            assets: vec![PackageAsset {
                path: "assets/font.ttf".into(),
                kind: SkillResourceKind::Asset,
                media_type: "font/ttf".into(),
                sha256: "a".repeat(64),
                bytes: vec![0x00, 0x01, 0x00, 0x00, 0x99],
            }],
        }
    }

    #[tokio::test]
    async fn resolve_and_pack_bundle_are_deterministic_and_scope_isolated() {
        let db = db().await;
        let port = MemoryAssetPort::default();
        let src = VersionSource::manual(SkillOrigin::Imported, None);
        let platform_summary = create_on(
            &db,
            PLATFORM_SCOPE,
            &design_pkg("brand-kit"),
            &src,
            &port,
            100,
        )
        .await
        .unwrap();
        let _personal_summary = create_on(
            &db,
            &personal_scope("u1"),
            &design_pkg("secret-kit"),
            &src,
            &port,
            101,
        )
        .await
        .unwrap();

        let scopes = visible_scopes("u1", true);
        let req = SkillMaterializePreflightInput {
            skill_ref: "platform/brand-kit".into(),
            pinned_skill_id: None,
            pinned_version: None,
            include_assets: true,
            paths: Vec::new(),
            directory_display: "/work".into(),
            include_personal: true,
        };
        let first = resolve_materialize_bundle_on(&db, &scopes, &[], &port, &req)
            .await
            .unwrap();
        let second = resolve_materialize_bundle_on(&db, &scopes, &[], &port, &req)
            .await
            .unwrap();
        assert_eq!(first, second);
        assert_eq!(first.skill_id, platform_summary.skill_id);
        assert_eq!(first.confirmation.file_count, 3);
        assert_eq!(first.confirmation.asset_count, 1);
        assert_eq!(
            first.confirmation.sample_paths,
            vec!["SKILL.md", "assets/font.ttf", "references/guide.md"]
        );

        let decoded = decode_skill_bundle(&first.bundle_bytes).unwrap();
        assert_eq!(decoded.len(), 3);
        assert_eq!(decoded[1].path, "assets/font.ttf");
        assert!(decoded[1].is_binary);

        let packed = pack_approved_bundle_on(
            &db,
            &scopes,
            &[],
            &port,
            &first.skill_id,
            1,
            true,
            &[],
            &first.confirmation.bundle_sha256,
        )
        .await
        .unwrap();
        assert_eq!(packed, first.bundle_bytes);

        // Digest drift is rejected.
        assert!(matches!(
            pack_approved_bundle_on(
                &db,
                &scopes,
                &[],
                &port,
                &first.skill_id,
                1,
                true,
                &[],
                &"f".repeat(64),
            )
            .await,
            Err(SkillStoreError::Conflict)
        ));

        // Excluding assets omits binary entries and rejects filtering by excluded asset path.
        let text_only = resolve_materialize_bundle_on(
            &db,
            &scopes,
            &[],
            &port,
            &SkillMaterializePreflightInput {
                include_assets: false,
                ..req.clone()
            },
        )
        .await
        .unwrap();
        assert_eq!(text_only.confirmation.file_count, 2);
        assert_eq!(text_only.confirmation.asset_count, 0);

        let subset = resolve_materialize_bundle_on(
            &db,
            &scopes,
            &[],
            &port,
            &SkillMaterializePreflightInput {
                paths: vec!["assets/font.ttf".into()],
                ..req.clone()
            },
        )
        .await
        .unwrap();
        assert_eq!(subset.confirmation.file_count, 1);
        assert_eq!(subset.confirmation.asset_count, 1);

        assert!(matches!(
            resolve_materialize_bundle_on(
                &db,
                &scopes,
                &[],
                &port,
                &SkillMaterializePreflightInput {
                    paths: vec!["assets/missing.ttf".into()],
                    ..req.clone()
                },
            )
            .await,
            Err(SkillStoreError::InvalidAssetSelection)
        ));

        // External context without personal scope cannot resolve personal skills.
        let platform_only = visible_scopes("u1", false);
        assert!(matches!(
            resolve_materialize_bundle_on(
                &db,
                &platform_only,
                &[],
                &port,
                &SkillMaterializePreflightInput {
                    skill_ref: "personal/secret-kit".into(),
                    pinned_skill_id: None,
                    pinned_version: None,
                    include_assets: true,
                    paths: Vec::new(),
                    directory_display: "/work".into(),
                    include_personal: false,
                },
            )
            .await,
            Err(SkillStoreError::NotFound)
        ));

        crate::skill_store::update_on(
            &db,
            PLATFORM_SCOPE,
            &platform_summary.skill_id,
            platform_summary.revision,
            Some(false),
            None,
            None,
            &port,
            102,
        )
        .await
        .unwrap();
        let pinned = SkillMaterializePreflightInput {
            pinned_skill_id: Some(first.skill_id.clone()),
            pinned_version: Some(1),
            ..req
        };
        assert!(matches!(
            resolve_materialize_bundle_on(&db, &scopes, &[], &port, &pinned).await,
            Err(SkillStoreError::NotFound)
        ));
    }
}
