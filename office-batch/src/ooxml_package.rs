//! In-memory package boundary for direct OOXML experiments. Never extracts paths.
//! This is not sufficient authorization to open an arbitrary package in Office.
use std::{
    collections::{BTreeMap, HashSet},
    io::{Cursor, Read},
};
pub type PackageResult<T> = Result<T, Box<dyn std::error::Error>>;
const MAX_ARCHIVE: usize = 16 * 1024 * 1024;
const MAX_PART: usize = 4 * 1024 * 1024;
const MAX_EXPANDED: usize = 32 * 1024 * 1024;
/// Attributes on one element. Real OOXML elements carry a handful; a cap keeps
/// the per-element attribute and duplicate checks bounded.
const MAX_ELEMENT_ATTRIBUTES: usize = 256;
/// Namespace declarations on one element, which namespace-aware readers must
/// allocate bindings for.
const MAX_ELEMENT_NAMESPACES: usize = 64;
/// Parser work shared by every XML part of one package, so many individually
/// small parts cannot add up to an unbounded amount of synchronous parsing.
const MAX_PACKAGE_XML_EVENTS: usize = 4_000_000;
const MAX_PACKAGE_XML_ATTRIBUTES: usize = 2_000_000;

/// Remaining XML parsing work for one package.
struct ParseBudget {
    events: usize,
    attributes: usize,
}

impl ParseBudget {
    fn new() -> Self {
        Self {
            events: MAX_PACKAGE_XML_EVENTS,
            attributes: MAX_PACKAGE_XML_ATTRIBUTES,
        }
    }

    fn event(&mut self) -> PackageResult<()> {
        self.events = self
            .events
            .checked_sub(1)
            .ok_or("OOXML parsing work exceeds limit")?;
        Ok(())
    }

    fn attribute(&mut self) -> PackageResult<()> {
        self.attributes = self
            .attributes
            .checked_sub(1)
            .ok_or("OOXML attribute work exceeds limit")?;
        Ok(())
    }
}

/// OOXML parts are XML 1.0 documents.
pub(crate) const XML_VERSION: quick_xml::XmlVersion = quick_xml::XmlVersion::Implicit1_0;

const CONTENT_TYPES_NS: &[u8] = b"http://schemas.openxmlformats.org/package/2006/content-types";

pub(crate) struct ContentTypesIndex {
    defaults: BTreeMap<String, String>,
    overrides: BTreeMap<String, String>,
}

impl ContentTypesIndex {
    pub(crate) fn content_type_for(&self, part_name: &str) -> Option<&str> {
        let override_key = format!("/{part_name}").to_ascii_lowercase();
        if let Some(mime) = self.overrides.get(&override_key) {
            return Some(mime.as_str());
        }
        let ext = part_name
            .rsplit_once('.')
            .map(|(_, ext)| ext.to_ascii_lowercase())?;
        self.defaults.get(&ext).map(String::as_str)
    }

    pub(crate) fn is_xml_part(&self, part_name: &str) -> bool {
        let lower = part_name.to_ascii_lowercase();
        lower.ends_with(".xml")
            || lower.ends_with(".rels")
            || is_xml_mime(self.content_type_for(part_name))
    }
}

pub(crate) fn is_xml_mime(mime: Option<&str>) -> bool {
    mime.is_some_and(|value| {
        let lower = value.to_ascii_lowercase();
        let base = lower.split(';').next().unwrap_or_default().trim();
        matches!(base, "application/xml" | "text/xml") || base.ends_with("+xml")
    })
}

pub(crate) fn parse_content_types(
    content_types: &[u8],
    require_namespace: bool,
) -> PackageResult<ContentTypesIndex> {
    let mut reader = quick_xml::NsReader::from_str(std::str::from_utf8(content_types)?);
    reader.config_mut().expand_empty_elements = true;
    let mut defaults = BTreeMap::new();
    let mut overrides = BTreeMap::new();
    let mut depth = 0usize;
    loop {
        use quick_xml::{events::Event, name::ResolveResult};
        let (namespace, event) = reader.read_resolved_event()?;
        match event {
            Event::Start(element) => {
                depth += 1;
                let is_ct_ns = matches!(namespace, ResolveResult::Bound(ref ns) if ns.as_ref() == CONTENT_TYPES_NS);
                let allowed_root_ns =
                    is_ct_ns || (!require_namespace && matches!(namespace, ResolveResult::Unbound));
                if depth == 1 {
                    if !allowed_root_ns {
                        return Err("wrong content-types namespace".into());
                    }
                    if element.local_name().as_ref() != b"Types" {
                        return Err("wrong content-types root".into());
                    }
                } else {
                    if !is_ct_ns {
                        return Err("content-types entries require standard namespace".into());
                    }
                    if depth != 2 {
                        return Err("nested content type".into());
                    }
                    let mut attrs = BTreeMap::new();
                    for attribute in element.attributes() {
                        let attribute = attribute?;
                        attrs.insert(
                            std::str::from_utf8(attribute.key.as_ref())?.to_owned(),
                            attribute
                                .decoded_and_normalized_value(XML_VERSION, reader.decoder())?
                                .into_owned(),
                        );
                    }
                    let mime = attrs
                        .get("ContentType")
                        .filter(|v| !v.is_empty())
                        .ok_or("missing content type")?
                        .clone();
                    match element.local_name().as_ref() {
                        b"Default" => {
                            let extension = attrs
                                .get("Extension")
                                .filter(|v| !v.is_empty())
                                .ok_or("missing extension")?
                                .to_ascii_lowercase();
                            if defaults.insert(extension, mime).is_some() {
                                return Err("duplicate default content type".into());
                            }
                        }
                        b"Override" => {
                            let path = attrs
                                .get("PartName")
                                .filter(|v| !v.is_empty() && v.starts_with('/'))
                                .ok_or("invalid part content type name")?
                                .to_ascii_lowercase();
                            if overrides.insert(path, mime).is_some() {
                                return Err("duplicate override content type".into());
                            }
                        }
                        _ => return Err("unknown content type entry".into()),
                    }
                }
            }
            Event::End(_) => {
                depth = depth.checked_sub(1).ok_or("unmatched content type end")?;
            }
            Event::Eof => break,
            _ => {}
        }
    }
    Ok(ContentTypesIndex {
        defaults,
        overrides,
    })
}

pub fn read(bytes: &[u8]) -> PackageResult<BTreeMap<String, Vec<u8>>> {
    if bytes.len() > MAX_ARCHIVE {
        return Err("OOXML archive exceeds limit".into());
    }
    let mut archive = zip::ZipArchive::new(Cursor::new(bytes))?;
    if archive.len() > 1024 {
        return Err("too many OOXML parts".into());
    }
    let mut names = HashSet::new();
    let mut parts = BTreeMap::new();
    let mut total = 0usize;
    let mut budget = ParseBudget::new();
    for index in 0..archive.len() {
        let mut entry = archive.by_index(index)?;
        let name = std::str::from_utf8(entry.name_raw())?.to_owned();
        let folded = name.to_ascii_lowercase();
        if !valid_name(&name) || !names.insert(folded.clone()) || entry.encrypted() {
            return Err("ambiguous or unsafe OOXML part".into());
        }
        if entry
            .unix_mode()
            .is_some_and(|mode| !matches!(mode & 0o170000, 0 | 0o100000 | 0o040000))
        {
            return Err("nonregular OOXML part".into());
        }
        if entry.is_dir() {
            continue;
        }
        if ["/embeddings/", "/activex/", "/externallinks/"]
            .iter()
            .any(|value| folded.contains(value))
        {
            return Err("active or embedded OOXML content is unsupported".into());
        }
        if entry.size() > MAX_PART as u64 {
            return Err("OOXML part exceeds limit".into());
        }
        let mut data = Vec::new();
        entry
            .by_ref()
            .take(MAX_PART as u64 + 1)
            .read_to_end(&mut data)?;
        total = total
            .checked_add(data.len())
            .ok_or("expanded package overflow")?;
        if data.len() > MAX_PART || total > MAX_EXPANDED {
            return Err("expanded OOXML exceeds limit".into());
        }
        parts.insert(name, data);
    }
    if !parts.contains_key("[Content_Types].xml") || !parts.contains_key("_rels/.rels") {
        return Err("missing OOXML package metadata".into());
    }
    // Parse and validate [Content_Types].xml before inspecting payload parts so
    // non-.xml parts declared as XML are always checked even when the manifest
    // appears at the end of the archive.
    inspect_xml(&parts["[Content_Types].xml"], &mut budget)?;
    let content_types = parse_content_types(&parts["[Content_Types].xml"], false)?;
    for (name, data) in &parts {
        if name != "[Content_Types].xml" && content_types.is_xml_part(name) {
            inspect_xml(data, &mut budget)?;
        }
    }
    for name in parts
        .keys()
        .filter(|name| name.to_ascii_lowercase().ends_with(".bin"))
    {
        if !printer_settings(name, &parts["[Content_Types].xml"])? {
            return Err("unsupported binary OOXML part".into());
        }
    }
    Ok(parts)
}

fn printer_settings(name: &str, content_types: &[u8]) -> PackageResult<bool> {
    const MIME: &str =
        "application/vnd.openxmlformats-officedocument.presentationml.printerSettings";
    let Some(number) = name
        .strip_prefix("ppt/printerSettings/printerSettings")
        .and_then(|value| value.strip_suffix(".bin"))
    else {
        return Ok(false);
    };
    if number.is_empty() || !number.bytes().all(|value| value.is_ascii_digit()) {
        return Ok(false);
    }
    let index = parse_content_types(content_types, true)?;
    Ok(index
        .content_type_for(name)
        .is_some_and(|value| value == MIME))
}

fn valid_name(name: &str) -> bool {
    let trimmed = name.strip_suffix('/').unwrap_or(name);
    !trimmed.is_empty()
        && name.len() <= 512
        && !name
            .chars()
            .any(|value| value.is_control() || matches!(value, '\\' | ':' | '%' | '?' | '#'))
        && trimmed
            .split('/')
            .all(|part| !matches!(part, "" | "." | ".."))
}

fn inspect_xml(bytes: &[u8], budget: &mut ParseBudget) -> PackageResult<()> {
    let text = std::str::from_utf8(bytes)?;
    let mut reader = quick_xml::Reader::from_str(text);
    reader.config_mut().expand_empty_elements = true;
    let mut depth = 0usize;
    let mut roots = 0usize;
    loop {
        use quick_xml::events::Event;
        budget.event()?;
        match reader.read_event()? {
            Event::DocType(_) => return Err("DTD is unsupported in OOXML".into()),
            Event::Start(element) | Event::Empty(element) => {
                if depth == 0 {
                    roots += 1;
                    if roots > 1 {
                        return Err("multiple XML roots".into());
                    }
                }
                depth += 1;
                if depth > 128 {
                    return Err("XML nesting exceeds limit".into());
                }
                let mut attributes = 0usize;
                let mut namespaces = 0usize;
                for attribute in element.attributes() {
                    let attribute = attribute?;
                    budget.attribute()?;
                    attributes += 1;
                    if attributes > MAX_ELEMENT_ATTRIBUTES {
                        return Err("XML element has too many attributes".into());
                    }
                    let key = attribute.key.as_ref();
                    if key == b"xmlns" || key.starts_with(b"xmlns:") {
                        namespaces += 1;
                        if namespaces > MAX_ELEMENT_NAMESPACES {
                            return Err("XML element declares too many namespaces".into());
                        }
                    }
                    let value =
                        attribute.decoded_and_normalized_value(XML_VERSION, reader.decoder())?;
                    match attribute.key.local_name().as_ref() {
                        b"TargetMode" if value != "Internal" => {
                            return Err("external relationship is unsupported".into());
                        }
                        b"Target"
                            if value.contains(':')
                                || value.starts_with("//")
                                || value.contains('\\') =>
                        {
                            return Err("external relationship target is unsupported".into());
                        }
                        b"ContentType" | b"Type" => {
                            let lower = value.to_ascii_lowercase();
                            if [
                                "macroenabled",
                                "vbaproject",
                                "oleobject",
                                "activex",
                                "externallink",
                            ]
                            .iter()
                            .any(|part| lower.contains(part))
                            {
                                return Err("active content type is unsupported".into());
                            }
                        }
                        _ => {}
                    }
                }
            }
            Event::End(_) => {
                depth = depth.checked_sub(1).ok_or("unmatched XML end")?;
            }
            Event::Text(value) if depth == 0 && !value.decode()?.trim().is_empty() => {
                return Err("text outside XML root".into());
            }
            Event::Eof if depth != 0 || roots != 1 => {
                return Err("missing or truncated XML root".into());
            }
            Event::Eof => break,
            _ => {}
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    fn package(name: &str, data: &[u8]) -> Vec<u8> {
        package_types(name, data, b"<Types/>")
    }
    fn package_types(name: &str, data: &[u8], types: &[u8]) -> Vec<u8> {
        let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
        for (part, bytes) in [
            ("[Content_Types].xml", types),
            ("_rels/.rels", b"<Relationships/>".as_slice()),
            (name, data),
        ] {
            writer
                .start_file(part, zip::write::SimpleFileOptions::default())
                .unwrap();
            writer.write_all(bytes).unwrap();
        }
        writer.finish().unwrap().into_inner()
    }
    #[test]
    fn preserves_inert_part_bytes_without_extracting() {
        let bytes = b"<slide><title>hello</title></slide>";
        assert_eq!(
            read(&package("ppt/slides/slide1.xml", bytes)).unwrap()["ppt/slides/slide1.xml"],
            bytes
        );
    }
    fn inspect_xml_alone(bytes: &[u8]) -> PackageResult<()> {
        inspect_xml(bytes, &mut ParseBudget::new())
    }

    fn attributes(count: usize, prefix: &str) -> String {
        (0..count)
            .map(|index| format!(" {prefix}{index}=\"x\""))
            .collect()
    }

    #[test]
    fn many_attributes_on_one_element_are_rejected_at_the_package_boundary() {
        let accepted = format!("<Types{}/>", attributes(MAX_ELEMENT_ATTRIBUTES, "a"));
        assert!(inspect_xml_alone(accepted.as_bytes()).is_ok());
        // The advisory's shape: one short tag with thousands of distinct
        // attributes. It must be refused, not parsed quadratically.
        let hostile = format!("<Types{}/>", attributes(16_000, "a"));
        let started = std::time::Instant::now();
        assert!(
            read(&package_types(
                "word/document.xml",
                b"<w/>",
                hostile.as_bytes()
            ))
            .is_err()
        );
        assert!(started.elapsed() < std::time::Duration::from_secs(1));
    }

    #[test]
    fn namespace_declarations_per_element_are_bounded() {
        let accepted = format!("<r{}/>", attributes(MAX_ELEMENT_NAMESPACES, "xmlns:n"));
        assert!(inspect_xml_alone(accepted.as_bytes()).is_ok());
        let hostile = format!("<r{}/>", attributes(MAX_ELEMENT_NAMESPACES + 1, "xmlns:n"));
        assert!(inspect_xml_alone(hostile.as_bytes()).is_err());
    }

    #[test]
    fn parsing_work_is_shared_across_every_part_of_a_package() {
        let mut budget = ParseBudget {
            events: 10,
            attributes: 3,
        };
        assert!(inspect_xml(b"<a x=\"1\"><b/></a>", &mut budget).is_ok());
        // The second part inherits what the first one spent.
        assert!(inspect_xml(b"<a x=\"1\" y=\"2\" z=\"3\"/>", &mut budget).is_err());
        let mut budget = ParseBudget {
            events: 3,
            attributes: 100,
        };
        assert!(inspect_xml(b"<a><b/><c/><d/></a>", &mut budget).is_err());
    }

    #[test]
    fn preserves_only_explicitly_typed_printer_settings_binary() {
        let name = "ppt/printerSettings/printerSettings1.bin";
        let types = "<Types xmlns=\"http://schemas.openxmlformats.org/package/2006/content-types\"><Default Extension=\"bin\" ContentType=\"application/vnd.openxmlformats-officedocument.presentationml.printerSettings\"/></Types>";
        let payload = [0, 255, 0, 127];
        assert_eq!(
            read(&package_types(name, &payload, types.as_bytes())).unwrap()[name],
            payload
        );
        for changed in [types.replace("presentationml.printerSettings", "presentationml.other"), types.replace("2006/content-types", "2006/wrong"), types.replace("</Types>", "<Override PartName=\"/ppt/printerSettings/printerSettings1.bin\" ContentType=\"application/octet-stream\"/></Types>"), types.replace("</Types>", "<Default Extension=\"BIN\" ContentType=\"application/octet-stream\"/></Types>")] {
            assert!(read(&package_types(name, &payload, changed.as_bytes())).is_err());
        }
        assert!(
            read(&package_types(
                "ppt/vbaProject.bin",
                &payload,
                types.as_bytes()
            ))
            .is_err()
        );
        assert!(
            inspect_xml_alone(b"<Relationship Type=\"http://example.invalid/vbaProject\"/>")
                .is_err()
        );
    }
    #[test]
    fn rejects_paths_active_payloads_and_case_collisions() {
        for name in [
            "../escape.xml",
            "/absolute.xml",
            "ppt\\slide.xml",
            "ppt/%2e.xml",
            "PPT/../slide.xml",
            "ppt/vbaProject.bin",
            "ppt/embeddings/object.xml",
            "_RELS/.rels",
        ] {
            assert!(read(&package(name, b"<x/>")).is_err(), "{name}");
        }
    }
    #[test]
    fn rejects_external_entities_relationships_and_content_types() {
        for xml in [
            "<!DOCTYPE x SYSTEM 'https://example.invalid/a'><x/>",
            "<x TargetMode=\"External\" Target=\"https://example.invalid\"/>",
            "<x Target=\"https&#58;//example.invalid\"/>",
            "<x ContentType=\"application/vnd.ms-powerpoint.presentation.macroEnabled.main+xml\"/>",
            "<x></wrong>",
        ] {
            assert!(read(&package("ppt/part.xml", xml.as_bytes())).is_err());
        }
    }
    #[test]
    fn refuses_oversized_expansion() {
        assert!(read(&package("ppt/large.xml", &vec![b' '; MAX_PART + 1])).is_err());
    }

    #[test]
    fn rejects_missing_multiple_truncated_or_deep_xml_roots() {
        for xml in [
            String::new(),
            "<x/><y/>".into(),
            "<x>".into(),
            "text<x/>".into(),
            format!("{}{}", "<x>".repeat(129), "</x>".repeat(129)),
        ] {
            assert!(read(&package("ppt/part.xml", xml.as_bytes())).is_err());
        }
    }

    #[test]
    fn inspects_non_xml_part_declared_as_xml_even_when_manifest_is_last() {
        let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
        // Place the disguised XML part BEFORE [Content_Types].xml in the archive.
        let types = br#"<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Override PartName="/xl/worksheets/sheet1.part" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/></Types>"#;
        for (part, bytes) in [
            (
                "xl/worksheets/sheet1.part",
                b"<!DOCTYPE x SYSTEM 'https://example.invalid/a'><x/>".as_slice(),
            ),
            ("_rels/.rels", b"<Relationships/>".as_slice()),
            ("[Content_Types].xml", types.as_slice()),
        ] {
            writer
                .start_file(part, zip::write::SimpleFileOptions::default())
                .unwrap();
            writer.write_all(bytes).unwrap();
        }
        let archive = writer.finish().unwrap().into_inner();
        assert!(read(&archive).is_err());
    }
}
