//! Safe parser and dependency normalizer for `agents/openai.yaml`.
//!
//! Uses `yaml_rust2::parser::Parser` event streaming so YAML anchors, aliases,
//! and multi-document streams are rejected instead of expanded.

use super::{PackageError, PackageResource};
use desk_agent_protocol::ai_agent::skill::{
    SkillDependenciesSummary, SkillDependencyStatus, SkillInterfaceInfo, SkillMcpDependency,
};
use std::collections::{BTreeMap, BTreeSet};
use yaml_rust2::parser::{Event, Parser};
use yaml_rust2::scanner::TScalarStyle;

pub const OPENAI_MANIFEST_PATH: &str = "agents/openai.yaml";
pub const MAX_OPENAI_MANIFEST_BYTES: usize = 8 * 1024;
const MAX_DISPLAY_NAME_CHARS: usize = 128;
const MAX_TOOL_VALUE_CHARS: usize = 128;
const MAX_DESCRIPTION_CHARS: usize = 256;

/// Image MIME types allowed for the read-only skill icon endpoint.
/// SVG is excluded explicitly to prevent stored XSS.
pub fn is_allowed_icon_media_type(media_type: &str) -> bool {
    matches!(media_type, "image/png" | "image/jpeg" | "image/webp")
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ParsedOpenAiManifest {
    pub interface: Option<SkillInterfaceInfo>,
    pub raw_icon_small: Option<String>,
    pub mcp_servers: Vec<SkillMcpDependency>,
    pub cli_bins: Vec<String>,
    pub api_notes: Vec<String>,
    pub policy_explicit: bool,
}

fn invalid() -> PackageError {
    PackageError::InvalidField(OPENAI_MANIFEST_PATH)
}

struct Events<'a> {
    parser: Parser<std::str::Chars<'a>>,
}

impl Events<'_> {
    fn next(&mut self) -> Result<Event, PackageError> {
        let (event, _) = self.parser.next_token().map_err(|_| invalid())?;
        match &event {
            Event::Alias(_) => Err(invalid()),
            Event::Scalar(_, _, anchor, _)
            | Event::SequenceStart(anchor, _)
            | Event::MappingStart(anchor, _)
                if *anchor != 0 =>
            {
                Err(invalid())
            }
            _ => Ok(event),
        }
    }

    fn skip_value(&mut self, first: Event) -> Result<(), PackageError> {
        let mut depth = match first {
            Event::SequenceStart(..) | Event::MappingStart(..) => 1usize,
            Event::Scalar(..) => 0,
            _ => return Err(invalid()),
        };
        while depth > 0 {
            match self.next()? {
                Event::SequenceStart(..) | Event::MappingStart(..) => depth += 1,
                Event::SequenceEnd | Event::MappingEnd => depth -= 1,
                Event::Scalar(..) => {}
                _ => return Err(invalid()),
            }
        }
        Ok(())
    }
}

fn null_scalar(value: &str, style: TScalarStyle) -> bool {
    style == TScalarStyle::Plain && matches!(value, "" | "~" | "null" | "Null" | "NULL")
}

fn optional_scalar(event: Event, max_chars: usize) -> Result<Option<String>, PackageError> {
    let Event::Scalar(value, style, ..) = event else {
        return Err(invalid());
    };
    if null_scalar(&value, style) {
        return Ok(None);
    }
    let trimmed = value.trim();
    if trimmed.is_empty() || trimmed.chars().count() > max_chars {
        return Ok(None);
    }
    Ok(Some(trimmed.to_owned()))
}

fn optional_bool(event: Event) -> Result<Option<bool>, PackageError> {
    let Event::Scalar(value, style, ..) = event else {
        return Err(invalid());
    };
    if null_scalar(&value, style) {
        return Ok(None);
    }
    if style != TScalarStyle::Plain {
        return Err(invalid());
    }
    match value.as_str() {
        "true" | "True" | "TRUE" => Ok(Some(true)),
        "false" | "False" | "FALSE" => Ok(Some(false)),
        _ => Err(invalid()),
    }
}

fn valid_hex_color(color: &str) -> bool {
    let Some(hex) = color.strip_prefix('#') else {
        return false;
    };
    (hex.len() == 3 || hex.len() == 6) && hex.bytes().all(|b| b.is_ascii_hexdigit())
}

fn sanitize_local_icon(raw: Option<String>) -> Option<String> {
    let value = raw?;
    let lower = value.to_ascii_lowercase();
    if lower.starts_with("http://")
        || lower.starts_with("https://")
        || lower.starts_with("data:")
        || lower.starts_with("//")
    {
        return None;
    }
    let trimmed = value.strip_prefix("./").unwrap_or(&value);
    super::valid_path(trimmed).then(|| trimmed.to_owned())
}

fn parse_interface(
    events: &mut Events<'_>,
    first: Event,
) -> Result<(Option<SkillInterfaceInfo>, Option<String>), PackageError> {
    if matches!(first, Event::Scalar(ref v, s, ..) if null_scalar(v, s)) {
        return Ok((None, None));
    }
    let Event::MappingStart(..) = first else {
        return Err(invalid());
    };
    let mut info = SkillInterfaceInfo::default();
    let mut raw_icon_small = None;
    loop {
        let key = match events.next()? {
            Event::MappingEnd => break,
            Event::Scalar(key, ..) => key,
            _ => return Err(invalid()),
        };
        let value = events.next()?;
        match key.as_str() {
            "display_name" => info.display_name = optional_scalar(value, MAX_DISPLAY_NAME_CHARS)?,
            "short_description" => {
                info.short_description = optional_scalar(value, MAX_DESCRIPTION_CHARS)?
            }
            "brand_color" => {
                if let Some(color) = optional_scalar(value, MAX_OPENAI_MANIFEST_BYTES)? {
                    if !valid_hex_color(&color) {
                        return Err(invalid());
                    }
                    info.brand_color = Some(color);
                }
            }
            "icon_small" => {
                raw_icon_small = sanitize_local_icon(optional_scalar(value, 512)?);
            }
            _ => events.skip_value(value)?,
        }
    }
    let has_text = info.display_name.is_some()
        || info.short_description.is_some()
        || info.brand_color.is_some();
    Ok((has_text.then_some(info), raw_icon_small))
}

fn parse_dependencies(
    events: &mut Events<'_>,
    first: Event,
    out: &mut ParsedOpenAiManifest,
) -> Result<(), PackageError> {
    if matches!(first, Event::Scalar(ref v, s, ..) if null_scalar(v, s)) {
        return Ok(());
    }
    let Event::MappingStart(..) = first else {
        return Err(invalid());
    };
    loop {
        let key = match events.next()? {
            Event::MappingEnd => break,
            Event::Scalar(key, ..) => key,
            _ => return Err(invalid()),
        };
        let value = events.next()?;
        if key != "tools" {
            events.skip_value(value)?;
            continue;
        }
        if matches!(value, Event::Scalar(ref v, s, ..) if null_scalar(v, s)) {
            continue;
        }
        let Event::SequenceStart(..) = value else {
            return Err(invalid());
        };
        loop {
            match events.next()? {
                Event::SequenceEnd => break,
                Event::MappingStart(..) => {
                    let mut tool_type = None;
                    let mut tool_value = None;
                    let mut description = None;
                    loop {
                        let tkey = match events.next()? {
                            Event::MappingEnd => break,
                            Event::Scalar(k, ..) => k,
                            _ => return Err(invalid()),
                        };
                        let tval = events.next()?;
                        match tkey.as_str() {
                            "type" => tool_type = optional_scalar(tval, 32)?,
                            "value" => tool_value = optional_scalar(tval, MAX_TOOL_VALUE_CHARS)?,
                            "description" => {
                                description = optional_scalar(tval, MAX_DESCRIPTION_CHARS)?
                            }
                            _ => events.skip_value(tval)?,
                        }
                    }
                    let (Some(kind), Some(name)) = (tool_type, tool_value) else {
                        return Err(invalid());
                    };
                    match kind.as_str() {
                        "mcp" => {
                            if !out.mcp_servers.iter().any(|existing| existing.name == name) {
                                out.mcp_servers.push(SkillMcpDependency {
                                    name,
                                    description,
                                    status: SkillDependencyStatus::Unknown,
                                });
                            }
                        }
                        "cli" => {
                            out.cli_bins.push(name);
                            if let Some(desc) = description {
                                out.api_notes.push(desc);
                            }
                        }
                        "api" => {
                            let note = match description {
                                Some(desc) => format!("API: {name} — {desc}"),
                                None => format!("API: {name}"),
                            };
                            out.api_notes.push(note);
                        }
                        _ => {}
                    }
                }
                _ => return Err(invalid()),
            }
        }
    }
    Ok(())
}

fn parse_policy(events: &mut Events<'_>, first: Event) -> Result<bool, PackageError> {
    if matches!(first, Event::Scalar(ref v, s, ..) if null_scalar(v, s)) {
        return Ok(false);
    }
    let Event::MappingStart(..) = first else {
        return Err(invalid());
    };
    let mut explicit = false;
    loop {
        let key = match events.next()? {
            Event::MappingEnd => break,
            Event::Scalar(key, ..) => key,
            _ => return Err(invalid()),
        };
        let value = events.next()?;
        match key.as_str() {
            "invocation" => {
                if optional_scalar(value, 32)?.as_deref() == Some("explicit") {
                    explicit = true;
                }
            }
            "allow_implicit_invocation" => {
                if optional_bool(value)? == Some(false) {
                    explicit = true;
                }
            }
            _ => events.skip_value(value)?,
        }
    }
    Ok(explicit)
}

/// Parses `agents/openai.yaml` strictly without YAML aliases/anchors or multi-documents.
pub fn parse(text: &str) -> Result<ParsedOpenAiManifest, PackageError> {
    if text.len() > MAX_OPENAI_MANIFEST_BYTES {
        return Err(invalid());
    }
    let body = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut events = Events {
        parser: Parser::new_from_str(body),
    };
    if events.next()? != Event::StreamStart || events.next()? != Event::DocumentStart {
        return Err(invalid());
    }
    let root = events.next()?;
    if matches!(root, Event::Scalar(ref v, s, ..) if null_scalar(v, s)) {
        if events.next()? != Event::DocumentEnd || events.next()? != Event::StreamEnd {
            return Err(invalid());
        }
        return Ok(ParsedOpenAiManifest::default());
    }
    if !matches!(root, Event::MappingStart(..)) {
        return Err(invalid());
    }
    let mut parsed = ParsedOpenAiManifest::default();
    let mut seen_keys = BTreeSet::new();
    loop {
        let key = match events.next()? {
            Event::MappingEnd => break,
            Event::Scalar(key, ..) => key,
            _ => return Err(invalid()),
        };
        if !seen_keys.insert(key.clone()) {
            return Err(invalid());
        }
        let value = events.next()?;
        match key.as_str() {
            "interface" => {
                let (info, raw_icon) = parse_interface(&mut events, value)?;
                parsed.interface = info;
                parsed.raw_icon_small = raw_icon;
            }
            "dependencies" => parse_dependencies(&mut events, value, &mut parsed)?,
            "policy" => parsed.policy_explicit = parse_policy(&mut events, value)?,
            _ => events.skip_value(value)?,
        }
    }
    if events.next()? != Event::DocumentEnd || events.next()? != Event::StreamEnd {
        return Err(invalid());
    }
    Ok(parsed)
}

/// Resolves `raw_icon` only when it matches an allowed raster image asset inside the package.
pub fn resolve_icon_path<'a, I>(raw_icon: Option<&str>, assets: I) -> Option<String>
where
    I: IntoIterator<Item = (&'a str, &'a str)>,
{
    let target = raw_icon?;
    assets
        .into_iter()
        .find(|(path, media_type)| *path == target && is_allowed_icon_media_type(media_type))
        .map(|(path, _)| path.to_owned())
}

/// Finalizes `SkillInterfaceInfo` against the package's current static image assets.
pub fn finalize_interface<'a, I>(
    manifest: &ParsedOpenAiManifest,
    assets: I,
) -> Option<SkillInterfaceInfo>
where
    I: IntoIterator<Item = (&'a str, &'a str)>,
{
    let icon_small = resolve_icon_path(manifest.raw_icon_small.as_deref(), assets);
    let mut info = manifest.interface.clone().unwrap_or_default();
    info.icon_small = icon_small;
    (info.display_name.is_some()
        || info.short_description.is_some()
        || info.brand_color.is_some()
        || info.icon_small.is_some())
    .then_some(info)
}

/// Recomputes `SkillInterfaceInfo` from retained package resources and assets.
pub fn resolve_interface_for_resources<'a, I>(
    resources: &[PackageResource],
    assets: I,
) -> Result<Option<SkillInterfaceInfo>, PackageError>
where
    I: IntoIterator<Item = (&'a str, &'a str)>,
{
    let Some(res) = resources.iter().find(|r| r.path == OPENAI_MANIFEST_PATH) else {
        return Ok(None);
    };
    let parsed = parse(&res.text)?;
    Ok(finalize_interface(&parsed, assets))
}

fn push_string_list(target: &mut BTreeSet<String>, value: Option<&serde_json::Value>) {
    let Some(items) = value.and_then(serde_json::Value::as_array) else {
        return;
    };
    for item in items {
        if let Some(s) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) {
            target.insert(s.to_owned());
        }
    }
}

/// Normalizes MCP, CLI, env var and note declarations from `agents/openai.yaml`,
/// `metadata.openclaw.requires`, and `compatibility`.
pub fn normalize_dependencies(
    manifest: Option<&ParsedOpenAiManifest>,
    metadata: &BTreeMap<String, serde_json::Value>,
    compatibility: Option<&str>,
) -> Option<SkillDependenciesSummary> {
    let mut mcp_servers = Vec::new();
    let mut cli_set = BTreeSet::new();
    let mut env_set = BTreeSet::new();
    let mut notes = Vec::new();
    let mut seen_notes = BTreeSet::new();

    if let Some(compat) = compatibility.map(str::trim).filter(|s| !s.is_empty())
        && seen_notes.insert(compat.to_owned())
    {
        notes.push(compat.to_owned());
    }

    if let Some(m) = manifest {
        for mcp in &m.mcp_servers {
            if !mcp_servers
                .iter()
                .any(|existing: &SkillMcpDependency| existing.name == mcp.name)
            {
                mcp_servers.push(mcp.clone());
            }
        }
        for bin in &m.cli_bins {
            cli_set.insert(bin.clone());
        }
        for note in &m.api_notes {
            if seen_notes.insert(note.clone()) {
                notes.push(note.clone());
            }
        }
    }

    if let Some(requires) = metadata.get("openclaw").and_then(|v| v.get("requires")) {
        push_string_list(&mut cli_set, requires.get("bins"));
        push_string_list(&mut env_set, requires.get("env"));
    }

    let summary = SkillDependenciesSummary {
        mcp_servers,
        cli_bins: cli_set.into_iter().collect(),
        env_vars: env_set.into_iter().collect(),
        notes,
    };
    (!summary.is_empty()).then_some(summary)
}
