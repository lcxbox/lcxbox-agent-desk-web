//! Validation of Agent Skills packages (`SKILL.md` plus text files) before storage.
//! Every upload, online edit and model proposal goes through this one parser.

pub(crate) mod archive;
pub mod diff;
pub mod export;
mod frontmatter;
pub mod openai_manifest;

use desk_agent_protocol::ai_agent::skill::{
    SkillArchiveInspection, SkillDependenciesSummary, SkillExecutionContext, SkillFileMeta,
    SkillInterfaceInfo, SkillPackageInput, SkillResourceKind, SkillSkipReason, SkillSkippedFile,
    SkillWarning,
};
use desk_diagnose_core::redaction::{CredentialSeverity, classify_credentials};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};

pub const MAX_FRONTMATTER_BYTES: usize = 8 * 1024;
pub const MAX_NAME_CHARS: usize = 64;
pub const MAX_DESCRIPTION_CHARS: usize = 1024;
pub const MAX_COMPATIBILITY_CHARS: usize = 500;
pub const MAX_LICENSE_CHARS: usize = 1024;
pub const MAX_ARGUMENT_HINT_CHARS: usize = 256;
pub const MAX_WHEN_TO_USE_CHARS: usize = 512;
pub const MAX_METADATA_ENTRIES: usize = 32;
pub const MAX_METADATA_KEY_CHARS: usize = 64;
pub const MAX_METADATA_DEPTH: usize = 8;
pub const MAX_METADATA_JSON_BYTES: usize = 8 * 1024;
pub const MAX_BODY_BYTES: usize = 64 * 1024;
pub const MAX_RESOURCE_BYTES: usize = 256 * 1024;
pub const MAX_RESOURCES: usize = 256;
pub const MAX_ZIP_BYTES: usize = 10 * 1024 * 1024;
pub const MAX_UNPACKED_BYTES: usize = 4 * 1024 * 1024;
pub const MAX_ASSET_BYTES: usize = 4 * 1024 * 1024;
pub const MAX_ASSETS: usize = 128;
pub const MAX_ASSETS_TOTAL_BYTES: usize = 12 * 1024 * 1024;
const LONG_BODY_LINES: usize = 500;
const SKILL_FILE: &str = "SKILL.md";

/// One stored text file of a package.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PackageResource {
    pub path: String,
    pub kind: SkillResourceKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
    pub text: String,
}

impl PackageResource {
    pub fn meta(&self) -> SkillFileMeta {
        SkillFileMeta {
            path: self.path.clone(),
            kind: self.kind,
            language: self.language.clone(),
            size_bytes: self.text.len() as u64,
            is_binary: false,
            media_type: None,
        }
    }
}

/// One validated static binary asset of a package.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackageAsset {
    pub path: String,
    pub kind: SkillResourceKind,
    pub media_type: String,
    pub sha256: String,
    pub bytes: Vec<u8>,
}

impl PackageAsset {
    pub fn meta(&self) -> SkillFileMeta {
        SkillFileMeta {
            path: self.path.clone(),
            kind: self.kind,
            language: None,
            size_bytes: self.bytes.len() as u64,
            is_binary: true,
            media_type: Some(self.media_type.clone()),
        }
    }
}

/// A validated package, ready to be stored as one version.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillPackage {
    pub name: String,
    pub description: String,
    pub compatibility: Option<String>,
    pub license: Option<String>,
    pub metadata: BTreeMap<String, serde_json::Value>,
    pub allowed_tools: Option<String>,
    pub disable_model_invocation: bool,
    pub user_invocable: bool,
    pub argument_hint: Option<String>,
    pub when_to_use: Option<String>,
    pub execution_context: SkillExecutionContext,
    pub interface: Option<SkillInterfaceInfo>,
    pub dependencies: Option<SkillDependenciesSummary>,
    pub body: String,
    pub resources: Vec<PackageResource>,
    pub assets: Vec<PackageAsset>,
}

impl SkillPackage {
    pub fn size_bytes(&self) -> u64 {
        (self.body.len()
            + self.resources.iter().map(|r| r.text.len()).sum::<usize>()
            + self.assets.iter().map(|a| a.bytes.len()).sum::<usize>()) as u64
    }

    pub fn file_metas(&self) -> Vec<SkillFileMeta> {
        let mut metas: Vec<SkillFileMeta> = self
            .resources
            .iter()
            .map(PackageResource::meta)
            .chain(self.assets.iter().map(PackageAsset::meta))
            .collect();
        metas.sort_by(|a, b| a.path.cmp(&b.path));
        metas
    }

    /// The canonical `SKILL.md` used for display, online editing and diffs.
    pub fn render_skill_md(&self) -> String {
        frontmatter::render(self)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedPackage {
    pub package: SkillPackage,
    pub skipped: Vec<SkillSkippedFile>,
    pub warnings: Vec<SkillWarning>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PackageError {
    /// Exactly one of a zip archive or a `SKILL.md` text is required.
    MissingInput,
    InvalidZip,
    ZipTooLarge,
    UnpackedTooLarge,
    MissingSkillFile,
    MultipleSkillsInArchive,
    NestedSkillFile,
    InvalidFrontmatter(&'static str),
    InvalidName,
    ReservedName,
    NameMismatch,
    InvalidField(&'static str),
    BodyEmpty,
    BodyTooLarge,
    /// The package contains an executable binary, which is rejected outright.
    ExecutableBinary(String),
    /// The file (or `SKILL.md`) contains a credential.
    Credentials(String),
}

impl PackageError {
    pub fn message(&self) -> String {
        match self {
            Self::MissingInput => "provide either a zip archive or SKILL.md text".into(),
            Self::InvalidZip => "the zip archive could not be read".into(),
            Self::ZipTooLarge => format!("the zip archive exceeds {MAX_ZIP_BYTES} bytes"),
            Self::UnpackedTooLarge => {
                format!("the unpacked package exceeds {MAX_UNPACKED_BYTES} bytes")
            }
            Self::MissingSkillFile => "SKILL.md must be present in the archive".into(),
            Self::MultipleSkillsInArchive => {
                "archive contains multiple skills; inspect the archive and choose archiveMember"
                    .into()
            }
            Self::NestedSkillFile => {
                "nested SKILL.md files inside a skill directory are not allowed".into()
            }
            Self::InvalidFrontmatter(reason) => format!("invalid SKILL.md frontmatter: {reason}"),
            Self::InvalidName => format!(
                "name must be 1-{MAX_NAME_CHARS} lowercase letters, digits or single hyphens"
            ),
            Self::ReservedName => "the name is reserved for a bundled skill".into(),
            Self::NameMismatch => "name must match the skill's existing name".into(),
            Self::InvalidField(field) => format!("invalid {field}"),
            Self::BodyEmpty => "SKILL.md has no instructions".into(),
            Self::BodyTooLarge => format!("SKILL.md exceeds {MAX_BODY_BYTES} bytes"),
            Self::ExecutableBinary(path) => {
                format!("{path} is an executable binary and cannot be imported")
            }
            Self::Credentials(path) => format!("{path} contains a credential"),
        }
    }
}

/// Inspects a base64 `.zip` / `.skill` archive and returns its valid skill entries.
pub fn inspect_zip_base64(zip_base64: &str) -> Result<SkillArchiveInspection, PackageError> {
    use base64::Engine as _;
    if zip_base64.len() > MAX_ZIP_BYTES.div_ceil(3) * 4 {
        return Err(PackageError::ZipTooLarge);
    }
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(zip_base64.as_bytes())
        .map_err(|_| PackageError::InvalidZip)?;
    archive::inspect_archive(&bytes)
}

/// Parses an upload. `expected_name` pins the name of an existing skill.
pub fn parse_input(
    input: &SkillPackageInput,
    expected_name: Option<&str>,
) -> Result<ParsedPackage, PackageError> {
    if input.fetch_id.is_some() {
        return Err(PackageError::MissingInput);
    }
    match (&input.zip_base64, &input.skill_md) {
        (Some(zip), None) if input.files.is_empty() => {
            if input
                .retained_asset_paths
                .as_ref()
                .is_some_and(|paths| !paths.is_empty())
            {
                return Err(PackageError::InvalidField("retained_asset_paths"));
            }
            use base64::Engine as _;
            if zip.len() > MAX_ZIP_BYTES.div_ceil(3) * 4 {
                return Err(PackageError::ZipTooLarge);
            }
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(zip.as_bytes())
                .map_err(|_| PackageError::InvalidZip)?;
            parse_zip(&bytes, input.archive_member.as_deref(), expected_name)
        }
        (None, Some(skill_md)) => parse_files(
            skill_md,
            input
                .files
                .iter()
                .map(|file| (file.path.clone(), file.text.clone().into_bytes()))
                .collect(),
            expected_name,
        ),
        _ => Err(PackageError::MissingInput),
    }
}

pub fn parse_zip(
    bytes: &[u8],
    archive_member: Option<&str>,
    expected_name: Option<&str>,
) -> Result<ParsedPackage, PackageError> {
    let unpacked = archive::unpack(bytes, archive_member)?;
    parse_files(&unpacked.skill_md, unpacked.files, expected_name).map(|mut parsed| {
        if !unpacked.skipped.is_empty() {
            let mut merged = unpacked.skipped;
            merged.extend(parsed.skipped);
            parsed.skipped = merged;
        }
        parsed
    })
}

fn parse_files(
    skill_md: &str,
    files: Vec<(String, Vec<u8>)>,
    expected_name: Option<&str>,
) -> Result<ParsedPackage, PackageError> {
    let (mut fields, body) = frontmatter::parse(skill_md)?;
    validate_name(&fields.name)?;
    if desk_diagnose_core::skills::bundled_names().contains(&fields.name.as_str()) {
        return Err(PackageError::ReservedName);
    }
    if expected_name.is_some_and(|name| name != fields.name) {
        return Err(PackageError::NameMismatch);
    }
    if body.trim().is_empty() {
        return Err(PackageError::BodyEmpty);
    }
    if body.len() > MAX_BODY_BYTES {
        return Err(PackageError::BodyTooLarge);
    }
    let mut warnings = Vec::new();
    if body.lines().count() > LONG_BODY_LINES {
        warnings.push(SkillWarning::LongBody);
    }
    let mut placeholder_paths = BTreeSet::new();
    match classify_credentials(skill_md) {
        CredentialSeverity::Confirmed => return Err(PackageError::Credentials(SKILL_FILE.into())),
        CredentialSeverity::PlaceholderOnly => {
            placeholder_paths.insert(SKILL_FILE.to_owned());
        }
        CredentialSeverity::Clean => {}
    }
    let mut skipped = Vec::new();
    let mut resources: Vec<PackageResource> = Vec::new();
    let mut assets: Vec<PackageAsset> = Vec::new();
    let mut total = skill_md.len();
    let mut assets_total = 0usize;
    for (path, bytes) in files {
        if archive::ignored(&path) {
            continue;
        }
        if !valid_path(&path)
            || path == SKILL_FILE
            || resources.iter().any(|r| r.path == path)
            || assets.iter().any(|a| a.path == path)
        {
            skipped.push(skip(path, SkillSkipReason::InvalidPath));
            continue;
        }
        match classify_binary(&path, &bytes)? {
            BinaryDisposition::StaticAsset(media_type) => {
                if bytes.len() > MAX_ASSET_BYTES {
                    skipped.push(skip(path, SkillSkipReason::TooLarge));
                    continue;
                }
                if assets.len() == MAX_ASSETS {
                    skipped.push(skip(path, SkillSkipReason::TooManyFiles));
                    continue;
                }
                assets_total += bytes.len();
                if assets_total > MAX_ASSETS_TOTAL_BYTES {
                    return Err(PackageError::UnpackedTooLarge);
                }
                let kind = classify_asset_kind(&path);
                let sha256 = sha256_hex(&bytes);
                assets.push(PackageAsset {
                    path,
                    kind,
                    media_type: media_type.to_owned(),
                    sha256,
                    bytes,
                });
                continue;
            }
            BinaryDisposition::Unsupported => {
                skipped.push(skip(path, SkillSkipReason::UnsupportedBinary));
                continue;
            }
            BinaryDisposition::TextOrOther => {}
        }
        let Some(text) = text_file(bytes) else {
            skipped.push(skip(path, SkillSkipReason::UnsupportedBinary));
            continue;
        };
        if path == openai_manifest::OPENAI_MANIFEST_PATH
            && text.len() > openai_manifest::MAX_OPENAI_MANIFEST_BYTES
        {
            return Err(PackageError::InvalidField(
                openai_manifest::OPENAI_MANIFEST_PATH,
            ));
        }
        if text.len() > MAX_RESOURCE_BYTES {
            skipped.push(skip(path, SkillSkipReason::TooLarge));
            continue;
        }
        if resources.len() == MAX_RESOURCES {
            skipped.push(skip(path, SkillSkipReason::TooManyFiles));
            continue;
        }
        total += text.len();
        if total > MAX_UNPACKED_BYTES {
            return Err(PackageError::UnpackedTooLarge);
        }
        match classify_credentials(&text) {
            CredentialSeverity::Confirmed => return Err(PackageError::Credentials(path)),
            CredentialSeverity::PlaceholderOnly => {
                placeholder_paths.insert(path.clone());
            }
            CredentialSeverity::Clean => {}
        }
        let (kind, language) = classify(&path);
        resources.push(PackageResource {
            path,
            kind,
            language,
            text,
        });
    }
    if !placeholder_paths.is_empty() {
        warnings.push(SkillWarning::PossibleCredentialExample {
            paths: placeholder_paths.into_iter().collect(),
        });
    }
    resources.sort_by(|a, b| a.path.cmp(&b.path));
    assets.sort_by(|a, b| a.path.cmp(&b.path));
    let manifest = resources
        .iter()
        .find(|r| r.path == openai_manifest::OPENAI_MANIFEST_PATH)
        .map(|r| openai_manifest::parse(&r.text))
        .transpose()?;
    if let Some(ref parsed_manifest) = manifest
        && parsed_manifest.policy_explicit
        && !fields.disable_model_invocation_explicit
    {
        fields.disable_model_invocation = true;
    }
    let interface = manifest.as_ref().and_then(|m| {
        openai_manifest::finalize_interface(
            m,
            assets
                .iter()
                .map(|a| (a.path.as_str(), a.media_type.as_str())),
        )
    });
    let dependencies = openai_manifest::normalize_dependencies(
        manifest.as_ref(),
        &fields.metadata,
        fields.compatibility.as_deref(),
    );
    Ok(ParsedPackage {
        package: SkillPackage {
            name: fields.name,
            description: fields.description,
            compatibility: fields.compatibility,
            license: fields.license,
            metadata: fields.metadata,
            allowed_tools: fields.allowed_tools,
            disable_model_invocation: fields.disable_model_invocation,
            user_invocable: fields.user_invocable,
            argument_hint: fields.argument_hint,
            when_to_use: fields.when_to_use,
            execution_context: fields.execution_context,
            interface,
            dependencies,
            body,
            resources,
            assets,
        },
        skipped,
        warnings,
    })
}

pub(crate) enum BinaryDisposition {
    StaticAsset(&'static str),
    Unsupported,
    TextOrOther,
}

pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

pub(crate) fn has_executable_extension(path: &str) -> bool {
    let base = path.rsplit('/').next().unwrap_or(path);
    let lower = base.to_ascii_lowercase();
    if lower.contains(".so.") {
        let suffix = lower.split_once(".so.").map(|(_, tail)| tail).unwrap_or("");
        if !suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_digit() || b == b'.') {
            return true;
        }
    }
    let Some((_, ext)) = lower.rsplit_once('.') else {
        return false;
    };
    matches!(
        ext,
        "exe"
            | "dll"
            | "so"
            | "dylib"
            | "sys"
            | "drv"
            | "msi"
            | "dmg"
            | "pkg"
            | "app"
            | "bin"
            | "com"
            | "scr"
            | "elf"
            | "o"
            | "a"
            | "out"
            | "wasm"
            | "class"
            | "jar"
    )
}

pub(crate) fn is_executable_magic(bytes: &[u8]) -> bool {
    if bytes.starts_with(b"\x7fELF") || bytes.starts_with(b"MZ") {
        return true;
    }
    if bytes.len() >= 4
        && matches!(
            &bytes[..4],
            [0xfe, 0xed, 0xfa, 0xce]
                | [0xfe, 0xed, 0xfa, 0xcf]
                | [0xce, 0xfa, 0xed, 0xfe]
                | [0xcf, 0xfa, 0xed, 0xfe]
                | [0xca, 0xfe, 0xba, 0xbe]
        )
    {
        return true;
    }
    // Reject non-UTF8 or NUL-containing binary payloads disguised with a shebang.
    bytes.starts_with(b"#!") && (bytes.contains(&0) || std::str::from_utf8(bytes).is_err())
}

pub(crate) fn static_asset_media_type(path: &str) -> Option<&'static str> {
    let (_, ext) = path.rsplit_once('.')?;
    Some(match ext.to_ascii_lowercase().as_str() {
        "ttf" => "font/ttf",
        "otf" => "font/otf",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        "gif" => "image/gif",
        "ico" => "image/x-icon",
        "pdf" => "application/pdf",
        "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "pptx" => "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        "xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        "odt" => "application/vnd.oasis.opendocument.text",
        "ods" => "application/vnd.oasis.opendocument.spreadsheet",
        "odp" => "application/vnd.oasis.opendocument.presentation",
        _ => return None,
    })
}

pub(crate) fn known_unsupported_binary_extension(path: &str) -> bool {
    let Some((_, ext)) = path.rsplit_once('.') else {
        return false;
    };
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "bmp"
            | "tiff"
            | "eot"
            | "zip"
            | "tar"
            | "gz"
            | "tgz"
            | "bz2"
            | "xz"
            | "7z"
            | "mp3"
            | "mp4"
            | "wav"
            | "ogg"
            | "sqlite"
            | "db"
    )
}

pub(crate) fn classify_binary(path: &str, bytes: &[u8]) -> Result<BinaryDisposition, PackageError> {
    if has_executable_extension(path) || is_executable_magic(bytes) {
        return Err(PackageError::ExecutableBinary(path.to_owned()));
    }
    if let Some(media_type) = static_asset_media_type(path) {
        return Ok(BinaryDisposition::StaticAsset(media_type));
    }
    if known_unsupported_binary_extension(path) {
        return Ok(BinaryDisposition::Unsupported);
    }
    Ok(BinaryDisposition::TextOrOther)
}

fn classify_asset_kind(path: &str) -> SkillResourceKind {
    match path.split('/').next() {
        Some("references" | "rules") => SkillResourceKind::Reference,
        Some("assets" | "templates" | "template") => SkillResourceKind::Asset,
        _ => SkillResourceKind::Asset,
    }
}

fn skip(path: String, reason: SkillSkipReason) -> SkillSkippedFile {
    SkillSkippedFile { path, reason }
}

pub fn validate_name(name: &str) -> Result<(), PackageError> {
    let valid = !name.is_empty()
        && name.len() <= MAX_NAME_CHARS
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && !name.starts_with('-')
        && !name.ends_with('-')
        && !name.contains("--");
    valid.then_some(()).ok_or(PackageError::InvalidName)
}

/// A relative `/`-separated path without empty, `.` or `..` segments.
fn valid_path(path: &str) -> bool {
    !path.is_empty()
        && path.len() <= 512
        && !path.starts_with('/')
        && !path.contains('\\')
        && !path.contains(':')
        && path
            .split('/')
            .all(|part| !part.is_empty() && part != "." && part != "..")
        && !path.chars().any(char::is_control)
}

pub(crate) fn text_file(bytes: Vec<u8>) -> Option<String> {
    if bytes.contains(&0) {
        return None;
    }
    String::from_utf8(bytes).ok()
}

fn script_language(path: &str) -> Option<String> {
    let extension = path.rsplit_once('.')?.1;
    Some(
        match extension {
            "py" => "python",
            "sh" | "bash" => "bash",
            "js" | "mjs" | "cjs" => "javascript",
            "ts" => "typescript",
            "ps1" => "powershell",
            "rb" => "ruby",
            "go" => "go",
            "rs" => "rust",
            "pl" => "perl",
            "bat" | "cmd" => "batch",
            _ => return None,
        }
        .to_owned(),
    )
}

fn classify(path: &str) -> (SkillResourceKind, Option<String>) {
    let first = path.split('/').next();
    let language = script_language(path);
    if first == Some("scripts") || (path.contains("/scripts/") && language.is_some()) {
        return (SkillResourceKind::Script, language);
    }
    let kind = match first {
        Some("references" | "rules") => SkillResourceKind::Reference,
        Some("assets" | "templates" | "template") => SkillResourceKind::Asset,
        _ => SkillResourceKind::Other,
    };
    (kind, None)
}

#[cfg(test)]
mod tests;
