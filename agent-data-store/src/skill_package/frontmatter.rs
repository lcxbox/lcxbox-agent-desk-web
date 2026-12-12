//! YAML frontmatter of `SKILL.md`, read through the event parser so anchors,
//! aliases and extra documents are rejected instead of expanded.

use super::{
    MAX_ARGUMENT_HINT_CHARS, MAX_COMPATIBILITY_CHARS, MAX_DESCRIPTION_CHARS, MAX_FRONTMATTER_BYTES,
    MAX_LICENSE_CHARS, MAX_METADATA_DEPTH, MAX_METADATA_ENTRIES, MAX_METADATA_JSON_BYTES,
    MAX_METADATA_KEY_CHARS, MAX_WHEN_TO_USE_CHARS, PackageError, SkillPackage,
};
use desk_agent_protocol::ai_agent::skill::SkillExecutionContext;
use std::collections::{BTreeMap, BTreeSet};
use yaml_rust2::parser::{Event, Parser};
use yaml_rust2::scanner::TScalarStyle;

#[derive(Debug)]
pub(super) struct Fields {
    pub name: String,
    pub description: String,
    pub compatibility: Option<String>,
    pub license: Option<String>,
    pub metadata: BTreeMap<String, serde_json::Value>,
    pub allowed_tools: Option<String>,
    pub disable_model_invocation: bool,
    pub disable_model_invocation_explicit: bool,
    pub user_invocable: bool,
    pub argument_hint: Option<String>,
    pub when_to_use: Option<String>,
    pub execution_context: SkillExecutionContext,
}

impl Default for Fields {
    fn default() -> Self {
        Self {
            name: String::new(),
            description: String::new(),
            compatibility: None,
            license: None,
            metadata: BTreeMap::new(),
            allowed_tools: None,
            disable_model_invocation: false,
            disable_model_invocation_explicit: false,
            user_invocable: true,
            argument_hint: None,
            when_to_use: None,
            execution_context: SkillExecutionContext::Inline,
        }
    }
}

fn invalid(reason: &'static str) -> PackageError {
    PackageError::InvalidFrontmatter(reason)
}

/// Splits `SKILL.md` into validated fields and the instruction body.
pub(super) fn parse(skill_md: &str) -> Result<(Fields, String), PackageError> {
    let text = skill_md.strip_prefix('\u{feff}').unwrap_or(skill_md);
    let mut lines = text.split_inclusive('\n');
    let first = lines.next().ok_or(invalid("missing frontmatter"))?;
    if first.trim_end_matches(['\r', '\n']) != "---" {
        return Err(invalid("missing frontmatter"));
    }
    let mut offset = first.len();
    let mut end = None;
    for line in lines {
        if line.trim_end_matches(['\r', '\n']).trim_end() == "---" {
            end = Some((offset, offset + line.len()));
            break;
        }
        offset += line.len();
    }
    let (header_end, body_start) = end.ok_or(invalid("unterminated frontmatter"))?;
    let header = &text[first.len()..header_end];
    if header.len() > MAX_FRONTMATTER_BYTES {
        return Err(invalid("frontmatter is too large"));
    }
    let fields = parse_fields(header)?;
    Ok((fields, text[body_start..].to_owned()))
}

struct Events<'a> {
    parser: Parser<std::str::Chars<'a>>,
}

impl Events<'_> {
    fn next(&mut self) -> Result<Event, PackageError> {
        let (event, _) = self
            .parser
            .next_token()
            .map_err(|_| invalid("malformed YAML"))?;
        match &event {
            Event::Alias(_) => Err(invalid("YAML aliases are not supported")),
            Event::Scalar(_, _, anchor, _)
            | Event::SequenceStart(anchor, _)
            | Event::MappingStart(anchor, _)
                if *anchor != 0 =>
            {
                Err(invalid("YAML anchors are not supported"))
            }
            _ => Ok(event),
        }
    }

    /// Consumes one complete value whose first event was already read.
    fn skip_value(&mut self, first: Event) -> Result<(), PackageError> {
        let mut depth = match first {
            Event::SequenceStart(..) | Event::MappingStart(..) => 1usize,
            Event::Scalar(..) => 0,
            _ => return Err(invalid("malformed YAML")),
        };
        while depth > 0 {
            match self.next()? {
                Event::SequenceStart(..) | Event::MappingStart(..) => depth += 1,
                Event::SequenceEnd | Event::MappingEnd => depth -= 1,
                Event::Scalar(..) => {}
                _ => return Err(invalid("malformed YAML")),
            }
        }
        Ok(())
    }
}

fn null_scalar(value: &str, style: TScalarStyle) -> bool {
    style == TScalarStyle::Plain && matches!(value, "" | "~" | "null" | "Null" | "NULL")
}

fn optional_scalar(
    event: Event,
    field: &'static str,
    max_chars: usize,
) -> Result<Option<String>, PackageError> {
    let Event::Scalar(value, style, ..) = event else {
        return Err(PackageError::InvalidField(field));
    };
    if null_scalar(&value, style) {
        return Ok(None);
    }
    if value.chars().count() > max_chars || value.trim().is_empty() {
        return Err(PackageError::InvalidField(field));
    }
    Ok(Some(value))
}

fn parse_fields(header: &str) -> Result<Fields, PackageError> {
    let mut events = Events {
        parser: Parser::new_from_str(header),
    };
    if events.next()? != Event::StreamStart || events.next()? != Event::DocumentStart {
        return Err(invalid("frontmatter must be a mapping"));
    }
    if !matches!(events.next()?, Event::MappingStart(..)) {
        return Err(invalid("frontmatter must be a mapping"));
    }
    let mut fields = Fields::default();
    let mut seen = std::collections::BTreeSet::new();
    let (mut name, mut description) = (None, None);
    loop {
        let key = match events.next()? {
            Event::MappingEnd => break,
            Event::Scalar(key, ..) => key,
            _ => return Err(invalid("frontmatter keys must be text")),
        };
        if !seen.insert(key.clone()) {
            return Err(invalid("duplicate frontmatter key"));
        }
        let value = events.next()?;
        match key.as_str() {
            "name" => {
                name = Some(
                    optional_scalar(value, "name", usize::MAX)
                        .ok()
                        .flatten()
                        .ok_or(PackageError::InvalidName)?,
                )
            }
            "description" => {
                description = optional_scalar(value, "description", MAX_DESCRIPTION_CHARS)?
            }
            "compatibility" => fields.compatibility = compatibility(&mut events, value)?,
            "license" => fields.license = optional_scalar(value, "license", MAX_LICENSE_CHARS)?,
            "allowed-tools" => fields.allowed_tools = allowed_tools(&mut events, value)?,
            "disable-model-invocation" => {
                if let Some(flag) = optional_bool(value, "disable-model-invocation")? {
                    fields.disable_model_invocation = flag;
                    fields.disable_model_invocation_explicit = true;
                }
            }
            "user-invocable" => {
                if let Some(flag) = optional_bool(value, "user-invocable")? {
                    fields.user_invocable = flag;
                }
            }
            "argument-hint" => {
                fields.argument_hint =
                    optional_scalar(value, "argument-hint", MAX_ARGUMENT_HINT_CHARS)?
            }
            "when_to_use" => {
                fields.when_to_use = optional_scalar(value, "when_to_use", MAX_WHEN_TO_USE_CHARS)?
            }
            "context" => {
                fields.execution_context = match optional_scalar(value, "context", 32)?.as_deref() {
                    None | Some("inline") => SkillExecutionContext::Inline,
                    Some("fork") => SkillExecutionContext::Fork,
                    Some(_) => return Err(PackageError::InvalidField("context")),
                };
            }
            "metadata" => fields.metadata = metadata(&mut events, value)?,
            _ => events.skip_value(value)?,
        }
    }
    if events.next()? != Event::DocumentEnd || events.next()? != Event::StreamEnd {
        return Err(invalid("frontmatter must be one YAML document"));
    }
    fields.name = name.ok_or(PackageError::InvalidName)?;
    fields.description = description.ok_or(PackageError::InvalidField("description"))?;
    Ok(fields)
}

/// Standard allows a short note string; some ecosystem packages provide a list of requirements.
fn compatibility(events: &mut Events<'_>, first: Event) -> Result<Option<String>, PackageError> {
    const FIELD: &str = "compatibility";
    let value = match first {
        Event::SequenceStart(..) => {
            let mut items = Vec::new();
            loop {
                match events.next()? {
                    Event::SequenceEnd => break,
                    Event::Scalar(item, style, ..) => {
                        if null_scalar(&item, style) || item.trim().is_empty() {
                            return Err(PackageError::InvalidField(FIELD));
                        }
                        items.push(item.trim().to_owned());
                    }
                    _ => return Err(PackageError::InvalidField(FIELD)),
                }
            }
            (!items.is_empty()).then(|| items.join(", "))
        }
        event => optional_scalar(event, FIELD, MAX_COMPATIBILITY_CHARS)?,
    };
    match value {
        Some(value) if value.chars().count() > MAX_COMPATIBILITY_CHARS => {
            Err(PackageError::InvalidField(FIELD))
        }
        value => Ok(value),
    }
}

fn optional_bool(event: Event, field: &'static str) -> Result<Option<bool>, PackageError> {
    let Event::Scalar(value, style, ..) = event else {
        return Err(PackageError::InvalidField(field));
    };
    if null_scalar(&value, style) {
        return Ok(None);
    }
    if style != TScalarStyle::Plain {
        return Err(PackageError::InvalidField(field));
    }
    match value.as_str() {
        "true" | "True" | "TRUE" => Ok(Some(true)),
        "false" | "False" | "FALSE" => Ok(Some(false)),
        _ => Err(PackageError::InvalidField(field)),
    }
}

/// The open standard uses one space-separated string; some clients write a list.
fn allowed_tools(events: &mut Events<'_>, first: Event) -> Result<Option<String>, PackageError> {
    const FIELD: &str = "allowed-tools";
    let value = match first {
        Event::SequenceStart(..) => {
            let mut tools = Vec::new();
            loop {
                match events.next()? {
                    Event::SequenceEnd => break,
                    Event::Scalar(tool, ..) if !tool.trim().is_empty() => tools.push(tool),
                    _ => return Err(PackageError::InvalidField(FIELD)),
                }
            }
            (!tools.is_empty()).then(|| tools.join(" "))
        }
        event => optional_scalar(event, FIELD, 4096)?,
    };
    match value {
        Some(value) if value.len() > 4096 => Err(PackageError::InvalidField(FIELD)),
        value => Ok(value),
    }
}

fn yaml_scalar_to_json(
    value: String,
    style: TScalarStyle,
) -> Result<serde_json::Value, PackageError> {
    if style != TScalarStyle::Plain {
        return Ok(serde_json::Value::String(value));
    }
    if null_scalar(&value, style) {
        return Ok(serde_json::Value::Null);
    }
    match value.as_str() {
        "true" | "True" | "TRUE" => return Ok(serde_json::Value::Bool(true)),
        "false" | "False" | "FALSE" => return Ok(serde_json::Value::Bool(false)),
        _ => {}
    }
    if (value == "0" || !value.starts_with('0'))
        && !value.starts_with("-0")
        && let Ok(int) = value.parse::<i64>()
    {
        return Ok(serde_json::Value::Number(int.into()));
    }
    let lower = value.to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        ".nan" | ".inf" | "+.inf" | "-.inf" | "nan" | "inf" | "-inf" | "+inf"
    ) {
        return Err(PackageError::InvalidField("metadata"));
    }
    if (value.contains('.') || value.contains('e') || value.contains('E'))
        && let Ok(float) = value.parse::<f64>()
    {
        let number =
            serde_json::Number::from_f64(float).ok_or(PackageError::InvalidField("metadata"))?;
        return Ok(serde_json::Value::Number(number));
    }
    Ok(serde_json::Value::String(value))
}

fn yaml_value_to_json(
    events: &mut Events<'_>,
    first: Event,
    depth: usize,
) -> Result<serde_json::Value, PackageError> {
    const FIELD: &str = "metadata";
    if depth > MAX_METADATA_DEPTH {
        return Err(PackageError::InvalidField(FIELD));
    }
    match first {
        Event::Scalar(value, style, ..) => yaml_scalar_to_json(value, style),
        Event::SequenceStart(..) => {
            if depth + 1 > MAX_METADATA_DEPTH {
                return Err(PackageError::InvalidField(FIELD));
            }
            let mut items = Vec::new();
            loop {
                match events.next()? {
                    Event::SequenceEnd => break,
                    event => items.push(yaml_value_to_json(events, event, depth + 1)?),
                }
            }
            Ok(serde_json::Value::Array(items))
        }
        Event::MappingStart(..) => {
            if depth + 1 > MAX_METADATA_DEPTH {
                return Err(PackageError::InvalidField(FIELD));
            }
            let mut obj = serde_json::Map::new();
            let mut seen = BTreeSet::new();
            loop {
                let key = match events.next()? {
                    Event::MappingEnd => break,
                    Event::Scalar(key, ..) => key,
                    _ => return Err(PackageError::InvalidField(FIELD)),
                };
                if key.is_empty()
                    || key.chars().count() > MAX_METADATA_KEY_CHARS
                    || !seen.insert(key.clone())
                {
                    return Err(PackageError::InvalidField(FIELD));
                }
                let val_event = events.next()?;
                obj.insert(key, yaml_value_to_json(events, val_event, depth + 1)?);
            }
            Ok(serde_json::Value::Object(obj))
        }
        _ => Err(PackageError::InvalidField(FIELD)),
    }
}

fn metadata(
    events: &mut Events<'_>,
    first: Event,
) -> Result<BTreeMap<String, serde_json::Value>, PackageError> {
    const FIELD: &str = "metadata";
    let mut map = BTreeMap::new();
    match first {
        Event::Scalar(value, style, ..) if null_scalar(&value, style) => return Ok(map),
        Event::MappingStart(..) => {}
        _ => return Err(PackageError::InvalidField(FIELD)),
    }
    loop {
        let key = match events.next()? {
            Event::MappingEnd => break,
            Event::Scalar(key, ..) => key,
            _ => return Err(PackageError::InvalidField(FIELD)),
        };
        if key.is_empty()
            || key.chars().count() > MAX_METADATA_KEY_CHARS
            || map.len() >= MAX_METADATA_ENTRIES
        {
            return Err(PackageError::InvalidField(FIELD));
        }
        let val_event = events.next()?;
        let value = yaml_value_to_json(events, val_event, 1)?;
        if map.insert(key, value).is_some() {
            return Err(PackageError::InvalidField(FIELD));
        }
    }
    let json = serde_json::to_string(&map).map_err(|_| PackageError::InvalidField(FIELD))?;
    if json.len() > MAX_METADATA_JSON_BYTES {
        return Err(PackageError::InvalidField(FIELD));
    }
    Ok(map)
}

fn quote(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for ch in value.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn render_yaml_value(out: &mut String, value: &serde_json::Value, indent: usize) {
    let pad = " ".repeat(indent);
    match value {
        serde_json::Value::Null => out.push_str("null"),
        serde_json::Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        serde_json::Value::Number(n) => out.push_str(&n.to_string()),
        serde_json::Value::String(s) => out.push_str(&quote(s)),
        serde_json::Value::Array(items) => {
            if items.is_empty() {
                out.push_str("[]");
                return;
            }
            for item in items {
                out.push('\n');
                out.push_str(&pad);
                out.push_str("- ");
                match item {
                    serde_json::Value::Object(obj) if !obj.is_empty() => {
                        let mut first = true;
                        for (k, v) in obj {
                            if !first {
                                out.push('\n');
                                out.push_str(&" ".repeat(indent + 2));
                            }
                            first = false;
                            out.push_str(&format!("{}: ", quote(k)));
                            render_yaml_value(out, v, indent + 4);
                        }
                    }
                    serde_json::Value::Array(nested) if !nested.is_empty() => {
                        render_yaml_value(out, item, indent + 2);
                    }
                    _ => render_yaml_value(out, item, indent + 2),
                }
            }
        }
        serde_json::Value::Object(obj) => {
            if obj.is_empty() {
                out.push_str("{}");
                return;
            }
            for (k, v) in obj {
                out.push('\n');
                out.push_str(&pad);
                out.push_str(&format!("{}:", quote(k)));
                match v {
                    serde_json::Value::Array(items) if !items.is_empty() => {
                        render_yaml_value(out, v, indent + 2);
                    }
                    serde_json::Value::Object(nested) if !nested.is_empty() => {
                        render_yaml_value(out, v, indent + 2);
                    }
                    _ => {
                        out.push(' ');
                        render_yaml_value(out, v, indent + 2);
                    }
                }
            }
        }
    }
}

pub(super) fn render(package: &SkillPackage) -> String {
    let mut out = format!(
        "---\nname: {}\ndescription: {}\n",
        package.name,
        quote(&package.description)
    );
    if let Some(value) = &package.compatibility {
        out.push_str(&format!("compatibility: {}\n", quote(value)));
    }
    if let Some(value) = &package.license {
        out.push_str(&format!("license: {}\n", quote(value)));
    }
    if let Some(value) = &package.allowed_tools {
        out.push_str(&format!("allowed-tools: {}\n", quote(value)));
    }
    let has_openai_manifest = package
        .resources
        .iter()
        .any(|r| r.path == super::openai_manifest::OPENAI_MANIFEST_PATH);
    if package.disable_model_invocation {
        out.push_str("disable-model-invocation: true\n");
    } else if has_openai_manifest {
        out.push_str("disable-model-invocation: false\n");
    }
    if !package.user_invocable {
        out.push_str("user-invocable: false\n");
    }
    if let Some(value) = &package.argument_hint {
        out.push_str(&format!("argument-hint: {}\n", quote(value)));
    }
    if let Some(value) = &package.when_to_use {
        out.push_str(&format!("when_to_use: {}\n", quote(value)));
    }
    if package.execution_context == SkillExecutionContext::Fork {
        out.push_str("context: fork\n");
    }
    if !package.metadata.is_empty() {
        out.push_str("metadata:");
        for (key, value) in &package.metadata {
            out.push_str(&format!("\n  {}:", quote(key)));
            match value {
                serde_json::Value::Array(items) if !items.is_empty() => {
                    render_yaml_value(&mut out, value, 4);
                }
                serde_json::Value::Object(nested) if !nested.is_empty() => {
                    render_yaml_value(&mut out, value, 4);
                }
                _ => {
                    out.push(' ');
                    render_yaml_value(&mut out, value, 4);
                }
            }
        }
        out.push('\n');
    }
    out.push_str("---\n");
    out.push_str(&package.body);
    out
}
