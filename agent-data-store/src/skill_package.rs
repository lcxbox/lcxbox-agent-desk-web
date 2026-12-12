//! Validation of Agent Skills packages (`SKILL.md` plus text files) before storage.
//! Every upload, online edit and model proposal goes through this one parser.

mod archive;
pub mod diff;
mod frontmatter;

use desk_agent_protocol::ai_agent::skill::{
    SkillArchiveInspection, SkillExecutionContext, SkillFileMeta, SkillPackageInput,
    SkillResourceKind, SkillSkipReason, SkillSkippedFile, SkillWarning,
};
use desk_diagnose_core::redaction::{CredentialSeverity, classify_credentials};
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
pub const MAX_ZIP_BYTES: usize = 8 * 1024 * 1024;
pub const MAX_UNPACKED_BYTES: usize = 4 * 1024 * 1024;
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
    pub body: String,
    pub resources: Vec<PackageResource>,
}

impl SkillPackage {
    pub fn size_bytes(&self) -> u64 {
        (self.body.len() + self.resources.iter().map(|r| r.text.len()).sum::<usize>()) as u64
    }

    pub fn file_metas(&self) -> Vec<SkillFileMeta> {
        self.resources.iter().map(PackageResource::meta).collect()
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
    match (&input.zip_base64, &input.skill_md) {
        (Some(zip), None) if input.files.is_empty() => {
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
    let (fields, body) = frontmatter::parse(skill_md)?;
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
    let mut total = skill_md.len();
    for (path, bytes) in files {
        if archive::ignored(&path) {
            continue;
        }
        if !valid_path(&path) || path == SKILL_FILE || resources.iter().any(|r| r.path == path) {
            skipped.push(skip(path, SkillSkipReason::InvalidPath));
            continue;
        }
        let Some(text) = text_file(bytes) else {
            skipped.push(skip(path, SkillSkipReason::Binary));
            continue;
        };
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
            body,
            resources,
        },
        skipped,
        warnings,
    })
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
