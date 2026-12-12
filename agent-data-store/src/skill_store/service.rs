//! Upload, preview and catalog rules shared by both hosts. Hosts own the
//! transaction, authorization, audit and the AI security scan.

use super::*;
use crate::skill_package::{PackageError, diff::diff_packages, inspect_zip_base64, parse_input};
use desk_agent_protocol::ai_agent::skill::{
    SkillArchiveInspectRequest, SkillArchiveInspection, SkillCreate, SkillPackageInput,
    SkillPreview, SkillSaved, SkillUpdate,
};
use desk_diagnose_core::skills::{
    AuthoredNote, SkillCatalog, SkillResource, StoredSkillContent, StoredSkillEntry,
};

/// The decision behind an AI-authored version, read through its proposal.
async fn authored_note_on<C: ConnectionTrait>(
    db: &C,
    row: &version::Model,
) -> Result<Option<AuthoredNote>, SkillStoreError> {
    if parse_origin(&row.origin) != SkillOrigin::AiAuthored {
        return Ok(None);
    }
    let Some(proposal_id) = &row.proposal_id else {
        return Ok(None);
    };
    Ok(proposal::Entity::find()
        .filter(proposal::Column::ProposalId.eq(proposal_id))
        .one(db)
        .await?
        .and_then(|p| {
            Some(AuthoredNote {
                decision_source: p.decision_source.as_deref().and_then(parse_decision)?,
                decided_at_unix_ms: p.decided_at_ms?,
            })
        }))
}

/// Lines of changed text returned by one preview.
pub const MAX_PREVIEW_DIFF_BYTES: usize = 128 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkillErrorKind {
    Invalid,
    Conflict,
    NotFound,
    Limit,
    Backend,
}

#[derive(Debug)]
pub enum SkillServiceError {
    Package(PackageError),
    Store(SkillStoreError),
}

impl From<PackageError> for SkillServiceError {
    fn from(error: PackageError) -> Self {
        Self::Package(error)
    }
}

impl From<SkillStoreError> for SkillServiceError {
    fn from(error: SkillStoreError) -> Self {
        Self::Store(error)
    }
}

impl From<DbErr> for SkillServiceError {
    fn from(error: DbErr) -> Self {
        Self::Store(error.into())
    }
}

impl SkillServiceError {
    pub fn kind(&self) -> SkillErrorKind {
        match self {
            Self::Package(_) => SkillErrorKind::Invalid,
            Self::Store(SkillStoreError::NotFound) => SkillErrorKind::NotFound,
            Self::Store(SkillStoreError::Conflict) => SkillErrorKind::Conflict,
            Self::Store(SkillStoreError::NameTaken | SkillStoreError::InvalidAssetSelection) => {
                SkillErrorKind::Invalid
            }
            Self::Store(SkillStoreError::Limit(_)) => SkillErrorKind::Limit,
            Self::Store(SkillStoreError::Backend(_)) => SkillErrorKind::Backend,
        }
    }

    pub fn message(&self) -> String {
        match self {
            Self::Package(error) => error.message(),
            Self::Store(SkillStoreError::NotFound) => "skill not found".into(),
            Self::Store(SkillStoreError::Conflict) => {
                "the skill changed; reload and try again".into()
            }
            Self::Store(SkillStoreError::NameTaken) => {
                "a skill with this name already exists".into()
            }
            Self::Store(SkillStoreError::InvalidAssetSelection) => {
                "invalid retained_asset_paths selection for the current skill version".into()
            }
            Self::Store(SkillStoreError::Limit(what)) => format!("too many {what}"),
            Self::Store(SkillStoreError::Backend(_)) => "skill storage is unavailable".into(),
        }
    }
}

/// Inspects all valid skills inside an uploaded archive without persisting anything.
pub fn inspect_archive_on(
    request: &SkillArchiveInspectRequest,
) -> Result<SkillArchiveInspection, SkillServiceError> {
    inspect_zip_base64(&request.zip_base64).map_err(SkillServiceError::Package)
}

/// Validates an upload against the current version without saving it.
pub async fn preview_on<C: ConnectionTrait + Sync>(
    db: &C,
    scope_key: &str,
    skill_id: Option<&str>,
    input: &SkillPackageInput,
    assets: &dyn super::assets::SkillAssetStoragePort<C>,
) -> Result<(ParsedPackage, SkillPreview), SkillServiceError> {
    let mut current_metas = Vec::new();
    let mut current = match skill_id {
        Some(id) => {
            let (row, mut package) = current_package_on(db, scope_key, id).await?;
            current_metas = assets
                .list_asset_metas_on(db, id, row.current_version)
                .await?;
            package.assets = current_metas.iter().map(|a| a.diff_stub()).collect();
            Some(package)
        }
        None => None,
    };
    let parsed = parse_input(input, current.as_ref().map(|p| p.name.as_str()))?;
    let mut preview_target = parsed.package.clone();
    let mut preview_files = preview_target.file_metas();
    let mut preview_interface = parsed.package.interface.clone();
    if current.is_some()
        && let Some(paths) = &input.retained_asset_paths
    {
        let retained = super::assets::select_retained_assets(
            current_metas
                .iter()
                .map(|m| (m.path.as_str(), m.size_bytes as usize, m.clone())),
            paths,
        )?;
        for meta in &retained {
            preview_files.push(meta.file_meta());
            preview_target.assets.push(meta.diff_stub());
        }
        preview_files.sort_by(|a, b| a.path.cmp(&b.path));
        preview_interface = crate::skill_package::openai_manifest::resolve_interface_for_resources(
            &parsed.package.resources,
            preview_target
                .assets
                .iter()
                .map(|a| (a.path.as_str(), a.media_type.as_str())),
        )?;
    } else if current.is_some()
        && input.zip_base64.is_none()
        && input.retained_asset_paths.is_none()
    {
        let _ = &mut current;
    }
    let preview = SkillPreview {
        name: parsed.package.name.clone(),
        files: preview_files,
        skipped: parsed.skipped.clone(),
        warnings: parsed.warnings.clone(),
        diff: diff_packages(current.as_ref(), &preview_target, MAX_PREVIEW_DIFF_BYTES),
        interface: preview_interface,
        dependencies: parsed.package.dependencies.clone(),
        scan: None,
        scan_id: None,
    };
    Ok((parsed, preview))
}

pub async fn create_from_input_on<C: ConnectionTrait + Sync>(
    db: &C,
    scope_key: &str,
    request: &SkillCreate,
    assets: &dyn super::assets::SkillAssetStoragePort<C>,
    now_ms: i64,
) -> Result<SkillSaved, SkillServiceError> {
    let parsed = parse_input(&request.package, None)?;
    let (skill, _) = save_manual_on(
        db,
        scope_key,
        &parsed,
        None,
        SkillOrigin::Imported,
        request.scan_id.as_deref(),
        None,
        assets,
        now_ms,
    )
    .await?;
    Ok(saved(skill, parsed, &[]))
}

/// A new version, an `enabled` change, or both.
/// Returns the saved summary plus any unreferenced OSS asset keys to unlink post-commit.
pub async fn update_from_input_on<C: ConnectionTrait + Sync>(
    db: &C,
    scope_key: &str,
    skill_id: &str,
    request: &SkillUpdate,
    assets: &dyn super::assets::SkillAssetStoragePort<C>,
    now_ms: i64,
) -> Result<(SkillSaved, Vec<String>), SkillServiceError> {
    let Some(package) = &request.package else {
        let (skill, unlink_keys) = update_on(
            db,
            scope_key,
            skill_id,
            request.expected_revision,
            request.enabled,
            None,
            None,
            assets,
            now_ms,
        )
        .await?;
        return Ok((
            SkillSaved {
                skill,
                files: Vec::new(),
                skipped: Vec::new(),
                warnings: Vec::new(),
            },
            unlink_keys,
        ));
    };
    let (row, _) = current_package_on(db, scope_key, skill_id).await?;
    let parsed = parse_input(package, Some(&row.name))?;
    let origin = match request.origin {
        Some(desk_agent_protocol::ai_agent::skill::SkillManualOrigin::Edited) => {
            SkillOrigin::Edited
        }
        _ => SkillOrigin::Imported,
    };
    let scan = match &request.scan_id {
        Some(id) => scan_summary_on(db, scope_key, id, now_ms).await?,
        None => None,
    };
    let (skill, unlink_keys) = update_on(
        db,
        scope_key,
        skill_id,
        request.expected_revision,
        request.enabled,
        Some((&parsed.package, &VersionSource::manual(origin, scan))),
        package.retained_asset_paths.as_deref(),
        assets,
        now_ms,
    )
    .await?;
    let current = current_of(db, &skill_on(db, scope_key, skill_id).await?).await?;
    let indexed = resource_index_of(&current)?;
    Ok((saved(skill, parsed, &indexed), unlink_keys))
}

fn saved(
    skill: SkillSummary,
    parsed: ParsedPackage,
    indexed: &[desk_agent_protocol::ai_agent::skill::SkillFileMeta],
) -> SkillSaved {
    let files = if indexed.is_empty() {
        parsed.package.file_metas()
    } else {
        indexed.to_vec()
    };
    SkillSaved {
        skill,
        files,
        skipped: parsed.skipped,
        warnings: parsed.warnings,
    }
}

/// The catalog of one request: enabled skills of `scope_keys` and the pinned
/// content of versions already loaded in its input. A loaded skill outside
/// those scopes or since deleted is left out and projects as unavailable.
pub async fn host_catalog_on<C: ConnectionTrait>(
    db: &C,
    scope_keys: &[String],
    loaded: &[(String, u64)],
    disabled_bundled: Vec<String>,
) -> Result<SkillCatalog, SkillStoreError> {
    let stored = catalog_on(db, scope_keys)
        .await?
        .into_iter()
        .map(|row| StoredSkillEntry {
            skill_id: row.skill_id,
            scope: row.scope,
            name: row.name,
            description: row.description,
            version: row.version,
            origin: row.origin,
            size_bytes: row.size_bytes,
            resources: row.resources,
            disable_model_invocation: row.disable_model_invocation,
            user_invocable: row.user_invocable,
            argument_hint: row.argument_hint,
            when_to_use: row.when_to_use,
            execution_context: row.execution_context,
        })
        .collect();
    let mut contents = Vec::with_capacity(loaded.len());
    for (skill_id, number) in loaded {
        let Some(row) = skill::Entity::find()
            .filter(skill::Column::SkillId.eq(skill_id))
            .filter(skill::Column::ScopeKey.is_in(scope_keys.iter().cloned()))
            .one(db)
            .await?
        else {
            continue;
        };
        let Some(stored_version) = version_on(db, skill_id, *number as i64).await? else {
            continue;
        };
        let package = package_of(&row.name, &stored_version)?;
        let assets = resource_index_of(&stored_version)?
            .into_iter()
            .filter(|meta| meta.is_binary)
            .collect();
        let authored = authored_note_on(db, &stored_version).await?;
        contents.push(StoredSkillContent {
            skill_id: skill_id.clone(),
            version: *number,
            body: package.body,
            allowed_tools: package.allowed_tools,
            resources: package
                .resources
                .into_iter()
                .map(|r| SkillResource {
                    path: r.path,
                    kind: r.kind,
                    language: r.language,
                    text: r.text,
                })
                .collect(),
            assets,
            authored,
        });
    }
    Ok(SkillCatalog {
        stored,
        loaded: contents,
        disabled_bundled,
    })
}

/// Scope keys visible to a request of `actor_id`.
pub fn visible_scopes(actor_id: &str, include_personal: bool) -> Vec<String> {
    let mut scopes = vec![PLATFORM_SCOPE.to_owned()];
    if include_personal {
        scopes.push(personal_scope(actor_id));
    }
    scopes
}

/// Enabled, user-invocable skills visible to the caller, formatted for `/` completion.
pub async fn invocable_skills_on<C: ConnectionTrait>(
    db: &C,
    scope_keys: &[String],
    disabled_bundled: &[String],
) -> Result<desk_agent_protocol::ai_agent::skill::InvocableSkillList, SkillStoreError> {
    use desk_agent_protocol::ai_agent::skill::{
        InvocableSkillDto, InvocableSkillList, InvocableSkillScope,
    };
    let mut skills = desk_diagnose_core::skills::bundled_invocable_skills(disabled_bundled);
    for row in catalog_on(db, scope_keys).await? {
        if !row.user_invocable {
            continue;
        }
        let (scope, prefix) = match row.scope {
            SkillScope::Platform => (InvocableSkillScope::Platform, "platform"),
            SkillScope::Personal => (InvocableSkillScope::Personal, "personal"),
        };
        skills.push(InvocableSkillDto {
            skill_ref: format!("{prefix}/{}", row.name),
            name: row.name,
            scope,
            description: row.description,
            argument_hint: row.argument_hint,
        });
    }
    Ok(InvocableSkillList { skills })
}

/// Bundled skills with their content and whether this deployment enabled them.
pub fn bundled_view(
    settings: &desk_agent_protocol::ai_agent::skill::BundledSkillSettings,
) -> desk_agent_protocol::ai_agent::skill::BundledSkillList {
    use desk_agent_protocol::ai_agent::skill::{
        BundledSkillList, BundledSkillView, SkillFileMeta, SkillFileView, SkillResourceKind,
    };
    let skills = desk_diagnose_core::skills::bundled_names()
        .iter()
        .filter_map(|name| {
            let (source, files) = desk_diagnose_core::skills::bundled_package(name)?;
            Some(BundledSkillView {
                name: (*name).into(),
                description: desk_diagnose_core::skills::bundled_description(name)?.into(),
                enabled: !settings.disabled.iter().any(|d| d == name),
                skill_md: source.into(),
                files: files
                    .into_iter()
                    .map(|(path, text)| SkillFileView {
                        meta: SkillFileMeta {
                            path: path.into(),
                            kind: SkillResourceKind::Reference,
                            language: None,
                            size_bytes: text.len() as u64,
                            is_binary: false,
                            media_type: None,
                        },
                        text: text.into(),
                    })
                    .collect(),
            })
        })
        .collect();
    BundledSkillList {
        revision: settings.revision,
        skills,
    }
}

/// The disabled list after enabling or disabling one bundled skill.
pub fn toggle_bundled(
    settings: &desk_agent_protocol::ai_agent::skill::BundledSkillSettings,
    name: &str,
    enabled: bool,
) -> Option<desk_agent_protocol::ai_agent::skill::BundledSkillSettings> {
    if !desk_diagnose_core::skills::bundled_names().contains(&name) {
        return None;
    }
    let mut next = settings.clone();
    next.disabled.retain(|d| d != name);
    if !enabled {
        next.disabled.push(name.into());
        next.disabled.sort();
    }
    next.revision = settings.revision + 1;
    Some(next)
}

/// Builds a deterministic `.zip` / `.skill` package bytes for a stored skill version.
pub async fn export_version_on<C: ConnectionTrait + Sync>(
    db: &C,
    scope_key: &str,
    skill_id: &str,
    version_number: Option<u64>,
    assets: &dyn super::assets::SkillAssetStoragePort<C>,
) -> Result<(String, Vec<u8>), SkillServiceError> {
    let row = skill_on(db, scope_key, skill_id).await?;
    let target_version = match version_number {
        Some(v) => i64::try_from(v).map_err(|_| SkillStoreError::NotFound)?,
        None => row.current_version,
    };
    let stored = version_on(db, skill_id, target_version)
        .await?
        .ok_or(SkillStoreError::NotFound)?;
    let package = package_of(&row.name, &stored)?;
    let blobs = assets.load_assets_on(db, skill_id, target_version).await?;
    let zip_bytes = tokio::task::spawn_blocking(move || {
        crate::skill_package::export::export_zip(&package, &blobs)
    })
    .await
    .map_err(|_| DbErr::Custom("Skill export failed".into()))??;
    Ok((row.name, zip_bytes))
}

/// Loads the raster image asset referenced by `interface.iconSmall` for read-only delivery.
pub async fn load_icon_asset_on<C: ConnectionTrait + Sync>(
    db: &C,
    scope_key: &str,
    skill_id: &str,
    assets: &dyn super::assets::SkillAssetStoragePort<C>,
) -> Result<(String, Vec<u8>), SkillServiceError> {
    let row = skill_on(db, scope_key, skill_id).await?;
    let current = current_of(db, &row).await?;
    let package = package_of(&row.name, &current)?;
    let Some(icon_path) = package
        .interface
        .as_ref()
        .and_then(|info| info.icon_small.as_deref())
    else {
        return Err(SkillStoreError::NotFound.into());
    };
    let blobs = assets
        .load_assets_on(db, skill_id, row.current_version)
        .await?;
    let Some(blob) = blobs.into_iter().find(|blob| {
        blob.meta.path == icon_path
            && crate::skill_package::openai_manifest::is_allowed_icon_media_type(
                &blob.meta.media_type,
            )
    }) else {
        return Err(SkillStoreError::NotFound.into());
    };
    Ok((blob.meta.media_type, blob.bytes))
}
