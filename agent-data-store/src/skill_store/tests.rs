use super::*;
use crate::skill_package::parse_input;
use desk_agent_protocol::ai_agent::skill::{SkillFileInput, SkillPackageInput};
use sea_orm::{Database, DatabaseConnection, Schema, TransactionTrait};
use std::collections::BTreeSet;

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

fn noop() -> &'static dyn assets::SkillAssetStoragePort<DatabaseConnection> {
    &assets::NoopSkillAssetStoragePort
}

fn parsed(name: &str, body: &str) -> ParsedPackage {
    parse_input(
        &SkillPackageInput {
            zip_base64: None,
            skill_md: Some(format!(
                "---\nname: {name}\ndescription: about {name}\n---\n{body}"
            )),
            files: vec![SkillFileInput {
                path: "references/a.md".into(),
                text: format!("ref of {name}"),
            }],
            archive_member: None,
            retained_asset_paths: None,
            fetch_id: None,
        },
        None,
    )
    .unwrap()
}

fn package(name: &str, body: &str) -> SkillPackage {
    parsed(name, body).package
}

fn manual() -> VersionSource {
    VersionSource::manual(SkillOrigin::Imported, None)
}

#[tokio::test]
async fn create_update_and_delete_keep_versions_and_counters_consistent() {
    let db = db().await;
    let scope = personal_scope("7");
    let created = create_on(&db, &scope, &package("notes", "v1"), &manual(), noop(), 1)
        .await
        .unwrap();
    assert_eq!(
        (created.current_version, created.revision, created.enabled),
        (1, 1, true)
    );
    assert!(matches!(
        create_on(
            &db,
            &scope,
            &package("notes", "again"),
            &manual(),
            noop(),
            2
        )
        .await,
        Err(SkillStoreError::NameTaken)
    ));
    let (edited, _) = update_on(
        &db,
        &scope,
        &created.skill_id,
        1,
        None,
        Some((
            &package("notes", "v2"),
            &VersionSource::manual(SkillOrigin::Edited, None),
        )),
        None,
        noop(),
        3,
    )
    .await
    .unwrap();
    assert_eq!(
        (edited.current_version, edited.origin),
        (2, SkillOrigin::Edited)
    );
    assert!(matches!(
        update_on(
            &db,
            &scope,
            &created.skill_id,
            1,
            Some(false),
            None,
            None,
            noop(),
            4
        )
        .await,
        Err(SkillStoreError::Conflict)
    ));
    let detail = detail_on(&db, &scope, &created.skill_id).await.unwrap();
    assert!(detail.skill_md.ends_with("v2"));
    assert_eq!(detail.versions.len(), 2);
    assert_eq!(detail.files[0].text, "ref of notes");
    // Another scope cannot read or change it.
    assert!(matches!(
        detail_on(&db, PLATFORM_SCOPE, &created.skill_id).await,
        Err(SkillStoreError::NotFound)
    ));
    let (disabled, _) = update_on(
        &db,
        &scope,
        &created.skill_id,
        2,
        Some(false),
        None,
        None,
        noop(),
        5,
    )
    .await
    .unwrap();
    assert!(
        catalog_on(&db, std::slice::from_ref(&scope))
            .await
            .unwrap()
            .is_empty()
    );
    delete_on(&db, &scope, &created.skill_id, disabled.revision, noop())
        .await
        .unwrap();
    let counter = scope::Entity::find()
        .filter(scope::Column::ScopeKey.eq(&scope))
        .one(&db)
        .await
        .unwrap()
        .unwrap();
    assert_eq!((counter.skill_count, counter.enabled_count), (0, 0));
}

#[tokio::test]
async fn new_versions_cannot_rename_and_old_versions_are_pruned() {
    let db = db().await;
    let created = create_on(
        &db,
        PLATFORM_SCOPE,
        &package("guide", "v1"),
        &manual(),
        noop(),
        1,
    )
    .await
    .unwrap();
    assert!(matches!(
        update_on(
            &db,
            PLATFORM_SCOPE,
            &created.skill_id,
            1,
            None,
            Some((&package("renamed", "x"), &manual())),
            None,
            noop(),
            2
        )
        .await,
        Err(SkillStoreError::Conflict)
    ));
    let mut revision = 1;
    for i in 2..=13 {
        revision = update_on(
            &db,
            PLATFORM_SCOPE,
            &created.skill_id,
            revision,
            None,
            Some((&package("guide", &format!("v{i}")), &manual())),
            None,
            noop(),
            i,
        )
        .await
        .unwrap()
        .0
        .revision;
    }
    let detail = detail_on(&db, PLATFORM_SCOPE, &created.skill_id)
        .await
        .unwrap();
    assert_eq!(detail.versions.len() as i64, RETAINED_VERSIONS);
    assert_eq!(detail.versions[0].version, 13);
    assert!(
        version_on(&db, &created.skill_id, 3)
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn scope_limits_are_enforced() {
    let db = db().await;
    let scope = personal_scope("1");
    for i in 0..MAX_ENABLED_PER_SCOPE {
        create_on(
            &db,
            &scope,
            &package(&format!("s{i}"), "x"),
            &manual(),
            noop(),
            1,
        )
        .await
        .unwrap();
    }
    assert!(matches!(
        create_on(&db, &scope, &package("over", "x"), &manual(), noop(), 1).await,
        Err(SkillStoreError::Limit(_))
    ));
}

#[tokio::test]
async fn catalog_lists_enabled_skills_of_requested_scopes_without_contents() {
    let db = db().await;
    create_on(
        &db,
        PLATFORM_SCOPE,
        &package("shared", "p"),
        &manual(),
        noop(),
        1,
    )
    .await
    .unwrap();
    create_on(
        &db,
        &personal_scope("1"),
        &package("mine", "a"),
        &manual(),
        noop(),
        1,
    )
    .await
    .unwrap();
    create_on(
        &db,
        &personal_scope("2"),
        &package("theirs", "b"),
        &manual(),
        noop(),
        1,
    )
    .await
    .unwrap();
    let rows = catalog_on(&db, &[PLATFORM_SCOPE.into(), personal_scope("1")])
        .await
        .unwrap();
    let names: Vec<_> = rows.iter().map(|r| (r.name.as_str(), r.scope)).collect();
    assert_eq!(
        names,
        [
            ("mine", SkillScope::Personal),
            ("shared", SkillScope::Platform)
        ]
    );
    assert_eq!(rows[0].resources[0].path, "references/a.md");

    // Disabled / non-user-invocable skills are filtered out of invocable_skills_on.
    let mut non_invocable = package("hidden", "c");
    non_invocable.user_invocable = false;
    create_on(
        &db,
        &personal_scope("1"),
        &non_invocable,
        &manual(),
        noop(),
        1,
    )
    .await
    .unwrap();
    let invocable = service::invocable_skills_on(
        &db,
        &[PLATFORM_SCOPE.into(), personal_scope("1")],
        &["gmail-web".into()],
    )
    .await
    .unwrap();
    let invocable_refs: Vec<_> = invocable
        .skills
        .iter()
        .map(|item| item.skill_ref.as_str())
        .collect();
    assert!(invocable_refs.contains(&"bundled/issue-analysis"));
    assert!(!invocable_refs.contains(&"bundled/gmail-web"));
    assert!(invocable_refs.contains(&"platform/shared"));
    assert!(invocable_refs.contains(&"personal/mine"));
    assert!(!invocable_refs.contains(&"personal/hidden"));
}

#[tokio::test]
async fn account_cleanup_removes_only_that_accounts_personal_skills() {
    let db = db().await;
    let txn = db.begin().await.unwrap();
    create_on(
        &txn,
        &personal_scope("1"),
        &package("mine", "a"),
        &manual(),
        &assets::NoopSkillAssetStoragePort,
        1,
    )
    .await
    .unwrap();
    create_on(
        &txn,
        PLATFORM_SCOPE,
        &package("shared", "p"),
        &manual(),
        &assets::NoopSkillAssetStoragePort,
        1,
    )
    .await
    .unwrap();
    txn.commit().await.unwrap();
    delete_personal_skills_on(&db, "1", noop()).await.unwrap();
    assert!(list_on(&db, &personal_scope("1")).await.unwrap().is_empty());
    assert_eq!(list_on(&db, PLATFORM_SCOPE).await.unwrap().len(), 1);
    assert_eq!(version::Entity::find().all(&db).await.unwrap().len(), 1);
}

#[tokio::test]
async fn saves_attach_a_live_scan_of_the_same_scope_only() {
    let db = db().await;
    let scope = personal_scope("1");
    let scan_id = save_scan_on(&db, &scope, "{\"verdict\":\"clean\"}", 100)
        .await
        .unwrap();
    assert!(
        scan_summary_on(&db, PLATFORM_SCOPE, &scan_id, 100)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        scan_summary_on(&db, &scope, &scan_id, 100 + SCAN_TTL_MS + 1)
            .await
            .unwrap()
            .is_none()
    );
    let (saved, _) = save_manual_on(
        &db,
        &scope,
        &parsed("scanned", "x"),
        None,
        SkillOrigin::Imported,
        Some(&scan_id),
        None,
        noop(),
        200,
    )
    .await
    .unwrap();
    let row = version_on(&db, &saved.skill_id, 1).await.unwrap().unwrap();
    assert_eq!(
        row.scan_summary_json.as_deref(),
        Some("{\"verdict\":\"clean\"}")
    );
}

mod service_tests {
    use super::*;
    use crate::skill_store::service::*;
    use desk_agent_protocol::ai_agent::skill::{
        SkillCreate, SkillFileChange, SkillManualOrigin, SkillUpdate,
    };

    fn input(body: &str) -> SkillPackageInput {
        SkillPackageInput {
            zip_base64: None,
            skill_md: Some(format!("---\nname: notes\ndescription: d\n---\n{body}")),
            files: vec![],
            archive_member: None,
            retained_asset_paths: None,
            fetch_id: None,
        }
    }

    #[tokio::test]
    async fn uploads_preview_save_and_feed_the_request_catalog() {
        let db = db().await;
        let scope = personal_scope("5");
        let (_, preview) = preview_on(&db, &scope, None, &input("one\n"), noop())
            .await
            .unwrap();
        assert_eq!(preview.diff[0].change, SkillFileChange::Added);
        let created = create_from_input_on(
            &db,
            &scope,
            &SkillCreate {
                package: input("one\n"),
                scan_id: None,
            },
            noop(),
            1,
        )
        .await
        .unwrap();
        let id = created.skill.skill_id.clone();
        let (_, preview) = preview_on(&db, &scope, Some(&id), &input("two\n"), noop())
            .await
            .unwrap();
        assert_eq!(preview.diff[0].change, SkillFileChange::Modified);
        let renamed = SkillPackageInput {
            skill_md: Some("---\nname: other\ndescription: d\n---\nx".into()),
            ..input("")
        };
        let error = preview_on(&db, &scope, Some(&id), &renamed, noop())
            .await
            .unwrap_err();
        assert_eq!(error.kind(), SkillErrorKind::Invalid);
        let (edited, _) = update_from_input_on(
            &db,
            &scope,
            &id,
            &SkillUpdate {
                expected_revision: 1,
                enabled: None,
                package: Some(input("two\n")),
                origin: Some(SkillManualOrigin::Edited),
                scan_id: None,
            },
            noop(),
            2,
        )
        .await
        .unwrap();
        assert_eq!(edited.skill.origin, SkillOrigin::Edited);
        let stale = update_from_input_on(
            &db,
            &scope,
            &id,
            &SkillUpdate {
                expected_revision: 1,
                enabled: Some(false),
                package: None,
                origin: None,
                scan_id: None,
            },
            noop(),
            3,
        )
        .await
        .unwrap_err();
        assert_eq!(stale.kind(), SkillErrorKind::Conflict);

        // The catalog shows the current version and returns pinned content.
        let catalog = host_catalog_on(
            &db,
            &visible_scopes("5", true),
            &[(id.clone(), 1)],
            vec!["x".into()],
        )
        .await
        .unwrap();
        assert_eq!(catalog.stored[0].version, 2);
        assert_eq!(catalog.loaded[0].body, "one\n");
        assert_eq!(catalog.disabled_bundled, ["x"]);
        // Without personal visibility neither the entry nor its content is returned.
        let external = host_catalog_on(&db, &visible_scopes("5", false), &[(id, 1)], vec![])
            .await
            .unwrap();
        assert!(external.stored.is_empty() && external.loaded.is_empty());
    }
}

#[tokio::test]
async fn a_retained_version_shows_its_content_scan_and_changes_to_current() {
    let db = db().await;
    let scope = personal_scope("9");
    let scan_id = save_scan_on(&db, &scope, r#"{"verdict":"clean","findings":[]}"#, 1)
        .await
        .unwrap();
    let (created, _) = save_manual_on(
        &db,
        &scope,
        &parsed("notes", "old\n"),
        None,
        SkillOrigin::Imported,
        Some(&scan_id),
        None,
        noop(),
        2,
    )
    .await
    .unwrap();
    update_on(
        &db,
        &scope,
        &created.skill_id,
        1,
        None,
        Some((&package("notes", "new\n"), &manual())),
        None,
        noop(),
        3,
    )
    .await
    .unwrap();
    let view = version_view_on(&db, &scope, &created.skill_id, 1, noop())
        .await
        .unwrap();
    assert!(view.skill_md.ends_with("old\n"));
    assert_eq!(
        view.info.scan.as_ref().unwrap().verdict,
        desk_agent_protocol::ai_agent::skill::SkillScanVerdict::Clean
    );
    assert_eq!(view.diff_to_current[0].path, "SKILL.md");
    let detail = detail_on(&db, &scope, &created.skill_id).await.unwrap();
    assert!(detail.versions.iter().any(|v| v.scan.is_some()));
    assert!(matches!(
        version_view_on(&db, &scope, &created.skill_id, 7, noop()).await,
        Err(SkillStoreError::NotFound)
    ));
}

#[derive(Default)]
struct InMemoryAssetPort {
    rows: std::sync::Mutex<Vec<(String, i64, String, assets::StoredSkillAssetBlob)>>,
}

impl InMemoryAssetPort {
    fn key(skill_id: &str, sha256: &str) -> String {
        format!("{skill_id}/{sha256}")
    }

    fn unreferenced_keys(
        rows: &[(String, i64, String, assets::StoredSkillAssetBlob)],
        candidate_keys: BTreeSet<String>,
    ) -> Vec<String> {
        let live: BTreeSet<String> = rows
            .iter()
            .map(|(sid, _, _, blob)| Self::key(sid, &blob.meta.sha256))
            .collect();
        candidate_keys.difference(&live).cloned().collect()
    }
}

#[async_trait::async_trait]
impl assets::SkillAssetStoragePort<DatabaseConnection> for InMemoryAssetPort {
    async fn list_asset_metas_on(
        &self,
        _db: &DatabaseConnection,
        skill_id: &str,
        version: i64,
    ) -> Result<Vec<assets::StoredSkillAssetMeta>, SkillStoreError> {
        let guard = self.rows.lock().unwrap();
        Ok(guard
            .iter()
            .filter(|(sid, ver, _, _)| sid == skill_id && *ver == version)
            .map(|(_, _, _, blob)| blob.meta.clone())
            .collect())
    }

    async fn load_assets_on(
        &self,
        _db: &DatabaseConnection,
        skill_id: &str,
        version: i64,
    ) -> Result<Vec<assets::StoredSkillAssetBlob>, SkillStoreError> {
        let guard = self.rows.lock().unwrap();
        Ok(guard
            .iter()
            .filter(|(sid, ver, _, _)| sid == skill_id && *ver == version)
            .map(|(_, _, _, blob)| blob.clone())
            .collect())
    }

    async fn store_assets_on(
        &self,
        _db: &DatabaseConnection,
        skill_id: &str,
        version: i64,
        assets_in: &[crate::skill_package::PackageAsset],
        _now_ms: i64,
    ) -> Result<(), SkillStoreError> {
        let mut guard = self.rows.lock().unwrap();
        for asset in assets_in {
            guard.push((
                skill_id.to_owned(),
                version,
                asset.path.clone(),
                assets::StoredSkillAssetBlob {
                    meta: assets::StoredSkillAssetMeta {
                        path: asset.path.clone(),
                        kind: asset.kind,
                        media_type: asset.media_type.clone(),
                        size_bytes: asset.bytes.len() as u64,
                        sha256: asset.sha256.clone(),
                    },
                    bytes: asset.bytes.clone(),
                },
            ));
        }
        Ok(())
    }

    async fn retain_assets_on(
        &self,
        _db: &DatabaseConnection,
        skill_id: &str,
        from_version: i64,
        to_version: i64,
        paths: &[String],
        _now_ms: i64,
    ) -> Result<Vec<assets::StoredSkillAssetMeta>, SkillStoreError> {
        let mut guard = self.rows.lock().unwrap();
        let source: Vec<_> = guard
            .iter()
            .filter(|(sid, ver, _, _)| sid == skill_id && *ver == from_version)
            .map(|(_, _, path, blob)| (path.clone(), blob.clone()))
            .collect();
        let chosen = assets::select_retained_assets(
            source
                .iter()
                .map(|(p, blob)| (p.as_str(), blob.bytes.len(), blob.clone())),
            paths,
        )?;
        let metas: Vec<_> = chosen.iter().map(|b| b.meta.clone()).collect();
        for blob in chosen {
            guard.push((
                skill_id.to_owned(),
                to_version,
                blob.meta.path.clone(),
                blob,
            ));
        }
        Ok(metas)
    }

    async fn delete_versions_lte_on(
        &self,
        _db: &DatabaseConnection,
        skill_id: &str,
        max_version: i64,
    ) -> Result<Vec<String>, SkillStoreError> {
        let mut guard = self.rows.lock().unwrap();
        let mut removed = BTreeSet::new();
        guard.retain(|(sid, ver, _, blob)| {
            if sid == skill_id && *ver <= max_version {
                removed.insert(Self::key(sid, &blob.meta.sha256));
                false
            } else {
                true
            }
        });
        Ok(Self::unreferenced_keys(&guard, removed))
    }

    async fn delete_skill_assets_on(
        &self,
        _db: &DatabaseConnection,
        skill_ids: &[String],
    ) -> Result<Vec<String>, SkillStoreError> {
        let mut guard = self.rows.lock().unwrap();
        let mut removed = BTreeSet::new();
        guard.retain(|(sid, _, _, blob)| {
            if skill_ids.iter().any(|target| target == sid) {
                removed.insert(Self::key(sid, &blob.meta.sha256));
                false
            } else {
                true
            }
        });
        Ok(Self::unreferenced_keys(&guard, removed))
    }
}

#[tokio::test]
async fn binary_assets_retain_prune_and_report_unreferenced_cleanup_keys() {
    use base64::Engine as _;
    use std::io::Write as _;

    let db = db().await;
    let port = InMemoryAssetPort::default();
    let scope = personal_scope("11");

    let mut raw_zip = std::io::Cursor::new(Vec::new());
    {
        let mut w = zip::ZipWriter::new(&mut raw_zip);
        let opts = zip::write::SimpleFileOptions::default();
        w.start_file("canvas-design/SKILL.md", opts).unwrap();
        w.write_all(b"---\nname: canvas-design\ndescription: Design\n---\nUse font and pdf.")
            .unwrap();
        w.start_file("canvas-design/assets/Inter.ttf", opts)
            .unwrap();
        w.write_all(b"\x00\x01\x00\x00FONT").unwrap();
        w.start_file("canvas-design/templates/theme.pdf", opts)
            .unwrap();
        w.write_all(b"%PDF-1.4\nbody").unwrap();
        w.finish().unwrap();
    }
    let created = service::create_from_input_on(
        &db,
        &scope,
        &desk_agent_protocol::ai_agent::skill::SkillCreate {
            package: SkillPackageInput {
                zip_base64: Some(
                    base64::engine::general_purpose::STANDARD.encode(raw_zip.into_inner()),
                ),
                ..Default::default()
            },
            scan_id: None,
        },
        &port,
        1,
    )
    .await
    .unwrap();
    let id = created.skill.skill_id.clone();
    let detail = detail_on(&db, &scope, &id).await.unwrap();
    assert_eq!(detail.assets.len(), 2);

    // Online edit dropping theme.pdf and keeping assets/Inter.ttf updates diff & index cleanly.
    let edit_input = SkillPackageInput {
        skill_md: Some("---\nname: canvas-design\ndescription: Design\n---\nKeep font.".into()),
        retained_asset_paths: Some(vec!["assets/Inter.ttf".into()]),
        ..Default::default()
    };
    let (_, preview) = service::preview_on(&db, &scope, Some(&id), &edit_input, &port)
        .await
        .unwrap();
    assert!(preview.diff.iter().any(|d| d.path == "templates/theme.pdf"));
    assert!(!preview.diff.iter().any(|d| d.path == "assets/Inter.ttf"));

    let (saved_v2, keys_v2) = service::update_from_input_on(
        &db,
        &scope,
        &id,
        &desk_agent_protocol::ai_agent::skill::SkillUpdate {
            expected_revision: 1,
            enabled: None,
            package: Some(edit_input.clone()),
            origin: Some(desk_agent_protocol::ai_agent::skill::SkillManualOrigin::Edited),
            scan_id: None,
        },
        &port,
        2,
    )
    .await
    .unwrap();
    assert!(keys_v2.is_empty());
    assert_eq!(saved_v2.files.iter().filter(|f| f.is_binary).count(), 1);

    // Push past RETAINED_VERSIONS = 10 to evict v1; only unreferenced theme.pdf key is returned.
    let mut rev = saved_v2.skill.revision;
    let mut evicted_keys = Vec::new();
    for ts in 3..=12 {
        let (s, k) = service::update_from_input_on(
            &db,
            &scope,
            &id,
            &desk_agent_protocol::ai_agent::skill::SkillUpdate {
                expected_revision: rev,
                enabled: None,
                package: Some(edit_input.clone()),
                origin: Some(desk_agent_protocol::ai_agent::skill::SkillManualOrigin::Edited),
                scan_id: None,
            },
            &port,
            ts,
        )
        .await
        .unwrap();
        rev = s.skill.revision;
        evicted_keys.extend(k);
    }
    assert_eq!(evicted_keys.len(), 1);
    let pdf_key = InMemoryAssetPort::key(&id, &crate::skill_package::sha256_hex(b"%PDF-1.4\nbody"));
    assert_eq!(evicted_keys[0], pdf_key);

    let deleted_keys = delete_on(&db, &scope, &id, rev, &port).await.unwrap();
    let font_key = InMemoryAssetPort::key(
        &id,
        &crate::skill_package::sha256_hex(b"\x00\x01\x00\x00FONT"),
    );
    assert_eq!(deleted_keys, vec![font_key]);
}

#[tokio::test]
async fn export_version_and_icon_asset_preserve_openai_manifest_and_assets_deterministically() {
    use base64::Engine as _;
    use std::io::Write;

    let db = db().await;
    let port = InMemoryAssetPort::default();
    let scope = personal_scope("11");
    let png_bytes = b"\x89PNG\r\n\x1a\nICON_DATA".to_vec();
    let openai_yaml = "interface:\n  display_name: Brand Design\n  brand_color: \"#10B981\"\n  icon_small: assets/icon.png\ndependencies:\n  tools:\n    - type: mcp\n      value: figma\npolicy:\n  allow_implicit_invocation: false\n";
    let mut raw_zip = std::io::Cursor::new(Vec::new());
    {
        let mut w = zip::ZipWriter::new(&mut raw_zip);
        let opts = zip::write::SimpleFileOptions::default();
        w.start_file("brand-kit/SKILL.md", opts).unwrap();
        w.write_all(b"---\nname: brand-kit\ndescription: Brand rules\n---\nApply brand colors.\n")
            .unwrap();
        w.start_file("brand-kit/agents/openai.yaml", opts).unwrap();
        w.write_all(openai_yaml.as_bytes()).unwrap();
        w.start_file("brand-kit/assets/icon.png", opts).unwrap();
        w.write_all(&png_bytes).unwrap();
        w.finish().unwrap();
    }
    let created = service::create_from_input_on(
        &db,
        &scope,
        &desk_agent_protocol::ai_agent::skill::SkillCreate {
            package: SkillPackageInput {
                zip_base64: Some(
                    base64::engine::general_purpose::STANDARD.encode(raw_zip.into_inner()),
                ),
                ..Default::default()
            },
            scan_id: None,
        },
        &port,
        10,
    )
    .await
    .unwrap();
    let id = created.skill.skill_id.clone();

    let detail = detail_on(&db, &scope, &id).await.unwrap();
    assert!(detail.disable_model_invocation);
    assert_eq!(
        detail
            .interface
            .as_ref()
            .and_then(|i| i.icon_small.as_deref()),
        Some("assets/icon.png")
    );
    assert_eq!(
        detail
            .dependencies
            .as_ref()
            .map(|d| d.mcp_servers[0].name.as_str()),
        Some("figma")
    );

    // Deterministic export twice yields identical bytes and clean re-import.
    let (export_name_1, bytes_1) = service::export_version_on(&db, &scope, &id, None, &port)
        .await
        .unwrap();
    let (_, bytes_2) = service::export_version_on(&db, &scope, &id, Some(1), &port)
        .await
        .unwrap();
    assert_eq!(export_name_1, "brand-kit");
    assert_eq!(bytes_1, bytes_2);

    let (media_type, icon_bytes) = service::load_icon_asset_on(&db, &scope, &id, &port)
        .await
        .unwrap();
    assert_eq!(media_type, "image/png");
    assert_eq!(icon_bytes, png_bytes);

    // Re-importing exported ZIP into another scope preserves interface & dependencies without internal fields.
    let (_, preview_reimport) = service::preview_on(
        &db,
        &personal_scope("12"),
        None,
        &SkillPackageInput {
            zip_base64: Some(base64::engine::general_purpose::STANDARD.encode(&bytes_1)),
            ..Default::default()
        },
        &port,
    )
    .await
    .unwrap();
    assert_eq!(preview_reimport.interface, detail.interface);
    assert_eq!(preview_reimport.dependencies, detail.dependencies);

    // Online edit retaining assets/icon.png keeps icon_small and emits explicit disable-model-invocation: false.
    let edit_pkg = SkillPackageInput {
        skill_md: Some(
            "---\nname: brand-kit\ndescription: Brand rules\n---\nUpdated copy.\n".into(),
        ),
        files: vec![SkillFileInput {
            path: "agents/openai.yaml".into(),
            text: openai_yaml.into(),
        }],
        retained_asset_paths: Some(vec!["assets/icon.png".into()]),
        ..Default::default()
    };
    let (_, edit_preview) = service::preview_on(&db, &scope, Some(&id), &edit_pkg, &port)
        .await
        .unwrap();
    assert_eq!(
        edit_preview
            .interface
            .as_ref()
            .and_then(|i| i.icon_small.as_deref()),
        Some("assets/icon.png")
    );
    service::update_from_input_on(
        &db,
        &scope,
        &id,
        &desk_agent_protocol::ai_agent::skill::SkillUpdate {
            expected_revision: 1,
            enabled: None,
            package: Some(edit_pkg),
            origin: Some(desk_agent_protocol::ai_agent::skill::SkillManualOrigin::Edited),
            scan_id: None,
        },
        &port,
        11,
    )
    .await
    .unwrap();
    let updated_detail = detail_on(&db, &scope, &id).await.unwrap();
    assert_eq!(
        updated_detail
            .interface
            .as_ref()
            .and_then(|i| i.icon_small.as_deref()),
        Some("assets/icon.png")
    );
}

#[tokio::test]
async fn staged_archives_are_actor_scope_and_time_bound_and_reusable_for_scans() {
    let db = db().await;
    let bytes = crate::skill_package::export::export_zip(&package("notes", "hello"), &[]).unwrap();
    let staged = fetch::inspect(&bytes, "test/notes@HEAD".into(), None, 100).unwrap();
    fetch::stage_on(&db, PLATFORM_SCOPE, "alice", &staged, Some(bytes))
        .await
        .unwrap();
    let input = SkillPackageInput {
        fetch_id: Some(staged.fetch_id.clone()),
        ..Default::default()
    };
    let read = async |_| unreachable!();
    for (scope, actor, now) in [
        (PLATFORM_SCOPE, "bob", 101),
        ("personal", "alice", 101),
        (PLATFORM_SCOPE, "alice", staged.expires_at_ms),
    ] {
        assert!(
            fetch::resolve_on(&db, scope, actor, &mut input.clone(), now, read)
                .await
                .is_err()
        );
    }
    let mut mixed = input.clone();
    mixed.skill_md = Some("x".into());
    assert!(
        fetch::resolve_on(&db, PLATFORM_SCOPE, "alice", &mut mixed, 101, read)
            .await
            .is_err()
    );
    for _ in 0..2 {
        let mut resolved = input.clone();
        fetch::resolve_on(&db, PLATFORM_SCOPE, "alice", &mut resolved, 101, read)
            .await
            .unwrap();
        assert_eq!(parse_input(&resolved, None).unwrap().package.name, "notes");
    }
    fetch::purge_on(&db, staged.expires_at_ms).await.unwrap();
    assert!(
        fetch::resolve_on(&db, PLATFORM_SCOPE, "alice", &mut input.clone(), 101, read)
            .await
            .is_err()
    );
}
