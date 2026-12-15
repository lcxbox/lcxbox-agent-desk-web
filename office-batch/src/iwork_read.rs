//! Limited, in-memory iWork package inspection. No paths, application access or writes.
use crate::{docx_inspect, ooxml_package::PackageResult, pptx_inspect, xlsx_cells};
use iwork::{CellValue, Document, Form, Kind, Package, pb::Message};
use std::{
    collections::HashSet,
    io::{Cursor, Read},
};

const MIB: usize = 1024 * 1024;
const PART: usize = 4 * MIB;
const UNSUPPORTED: &str = "Unsupported or incomplete iWork document";
const LIMIT: &str = "iWork document exceeds the inspection limits";

fn charge_snappy(mut bytes: &[u8], budget: &mut usize) -> PackageResult<()> {
    while !bytes.is_empty() {
        let [0, a, b, c, tail @ ..] = bytes else {
            return Err(UNSUPPORTED.into());
        };
        let len = u32::from_le_bytes([*a, *b, *c, 0]) as usize;
        let (block, rest) = tail.split_at_checked(len).ok_or(UNSUPPORTED)?;
        let size = snap::raw::decompress_len(block).map_err(|_| UNSUPPORTED)?;
        if !(1..=65536).contains(&size) {
            return Err(LIMIT.into());
        }
        *budget = budget.checked_sub(size).ok_or(LIMIT)?;
        bytes = rest;
    }
    Ok(())
}

fn load(bytes: &[u8], kind: Kind) -> PackageResult<Document> {
    if bytes.len() > 16 * MIB {
        return Err(LIMIT.into());
    }
    let mut archive = zip::ZipArchive::new(Cursor::new(bytes)).map_err(|_| UNSUPPORTED)?;
    if archive.len() > 1024 {
        return Err(LIMIT.into());
    }
    let mut names = HashSet::new();
    let mut expanded = 32 * MIB;
    let mut remaining = 16 * MIB;
    let mut entries = Vec::new();
    for i in 0..archive.len() {
        let mut entry = archive.by_index(i).map_err(|_| UNSUPPORTED)?;
        let name = std::str::from_utf8(entry.name_raw())
            .map_err(|_| UNSUPPORTED)?
            .to_string();
        if name.len() > 512
            || name.contains(['\\', ':'])
            || name.chars().any(char::is_control)
            || name
                .trim_end_matches('/')
                .split('/')
                .any(|part| matches!(part, "" | "." | ".."))
            || !names.insert(name.to_lowercase())
            || entry.encrypted()
            || entry
                .unix_mode()
                .is_some_and(|m| !matches!(m & 0o170000, 0 | 0o040000 | 0o100000))
        {
            return Err(UNSUPPORTED.into());
        }
        if entry.is_dir() {
            continue;
        }
        let limit = PART.min(expanded);
        if entry.size() > limit as u64 {
            return Err(LIMIT.into());
        }
        let mut data = Vec::new();
        entry
            .by_ref()
            .take(limit as u64 + 1)
            .read_to_end(&mut data)
            .map_err(|_| UNSUPPORTED)?;
        if data.len() > limit || data.len() as u64 != entry.size() {
            return Err(LIMIT.into());
        }
        expanded -= data.len();
        if name.ends_with(".iwa") {
            if !name.starts_with("Index/") {
                return Err(UNSUPPORTED.into());
            }
            charge_snappy(&data, &mut remaining)?;
            entries.push((name, data));
        }
    }
    let doc = Document::from_package(Package {
        entries,
        form: Form::SingleFile,
    })
    .map_err(|_| UNSUPPORTED)?;
    let mut ids = HashSet::new();
    let mut dimensions = 65536usize;
    for (_, obj) in doc.objects() {
        if ids.len() >= 32768 || !ids.insert(obj.identifier) || obj.messages.is_empty() {
            return Err(UNSUPPORTED.into());
        }
        if obj.message_type() == iwork::table::TYPE_TABLE_MODEL {
            let m = Message::decode(obj.payload()).map_err(|_| UNSUPPORTED)?;
            let rows = m.varint(6).ok_or(UNSUPPORTED)?;
            let cols = m.varint(7).ok_or(UNSUPPORTED)?;
            if rows > 50000 || cols > 1024 {
                return Err(LIMIT.into());
            }
            dimensions = dimensions
                .checked_sub((rows + cols) as usize)
                .ok_or(LIMIT)?;
        }
    }
    // Pages with inline tables can look like Numbers to a component-based classifier.
    let root = doc.object(1).ok_or(UNSUPPORTED)?.1;
    let m = Message::decode(root.payload()).map_err(|_| UNSUPPORTED)?;
    let child = |field| -> Option<u32> {
        let id = Message::decode(m.bytes(field)?).ok()?.varint(1)?;
        Some(doc.object(id)?.1.message_type())
    };
    let actual = match (root.message_type(), child(1), child(2)) {
        (10000, _, _) => Kind::Pages,
        (1, Some(2), Some(2)) => return Err(UNSUPPORTED.into()),
        (1, Some(2), _) => Kind::Numbers,
        (1, _, Some(2)) => Kind::Keynote,
        _ => return Err(UNSUPPORTED.into()),
    };
    if actual != kind {
        return Err("iWork document type does not match the selected format".into());
    }
    Ok(doc)
}

pub fn pages(bytes: &[u8], limit: usize) -> PackageResult<docx_inspect::Projection> {
    let mut doc = load(bytes, Kind::Pages)?;
    let text = doc
        .body_mut()
        .and_then(|body| body.read())
        .map_err(|_| "Pages requires a visible document body")?;
    if text.len() > limit {
        return Err(LIMIT.into());
    }
    Ok(docx_inspect::Projection { body_text: text })
}

pub fn keynote(
    bytes: &[u8],
    slide_number: usize,
    limit: usize,
) -> PackageResult<pptx_inspect::Projection> {
    let doc = load(bytes, Kind::Keynote)?;
    let slide = doc
        .slides()
        .into_iter()
        .nth(slide_number.checked_sub(1).ok_or(UNSUPPORTED)?)
        .ok_or("No such slide in Keynote file")?;
    let title = slide.title.map(|t| t.text);
    if title.as_ref().map_or(0, String::len) + slide.notes.len() > limit {
        return Err(LIMIT.into());
    }
    Ok(pptx_inspect::Projection {
        slide_number,
        title,
        presenter_notes: Some(slide.notes),
        can_replace_title: false,
        can_set_notes: false,
    })
}

pub fn numbers(
    bytes: &[u8],
    sheet: &str,
    address: &str,
    limit: usize,
) -> PackageResult<(String, xlsx_cells::Observation)> {
    let (row, col) = xlsx_cells::coordinates(address)?;
    let doc = load(bytes, Kind::Numbers)?;
    let mut tables = doc
        .tables()
        .into_iter()
        .filter(|t| t.sheet.as_deref() == Some(sheet));
    let table = tables.next().ok_or("Numbers sheet or table not found")?;
    if tables.next().is_some() || !table.problems.is_empty() {
        return Err("Numbers requires a single unambiguous table on the selected sheet".into());
    }
    let cell = table
        .cell(row, col)
        .ok_or("Numbers cell has no stored record")?;
    if cell.has_formula {
        return Err("Numbers formula cell cannot be verified. Cached value omitted.".into());
    }
    let (storage_type, value) = match &cell.value {
        CellValue::Number(n) => ("number", n.to_string()),
        CellValue::Text(s) => ("text", s.clone()),
        CellValue::Bool(b) => ("boolean", b.to_string()),
        _ => return Err("Unsupported Numbers cell type".into()),
    };
    if table.name.len() + value.len() > limit {
        return Err(LIMIT.into());
    }
    Ok((
        table.name,
        xlsx_cells::Observation {
            stored: xlsx_cells::StoredCell {
                storage_type: storage_type.into(),
                value: Some(value),
                formula: None,
            },
            text: None,
        },
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn generated_packages_require_the_right_root_and_exact_target() -> PackageResult<()> {
        let dir = tempfile::tempdir()?;
        let mut doc = Document::new(Kind::Pages)?;
        doc.body_mut()?.set("hello 页面")?;
        let path = dir.path().join("example.pages");
        doc.save(&path)?;
        let data = std::fs::read(&path)?;
        assert!(pages(&data, 1024)?.body_text.contains("hello 页面"));
        assert!(pages(&data, 1).is_err());
        assert!(keynote(&data, 1, 1024).is_err());
        let mut deck = Document::new(Kind::Keynote)?;
        deck.slide_mut(0)?.notes("notes")?;
        let path = dir.path().join("example.key");
        deck.save(&path)?;
        let data = std::fs::read(&path)?;
        assert_eq!(
            keynote(&data, 1, 1024)?.presenter_notes.as_deref(),
            Some("notes")
        );
        assert!(keynote(&data, 0, 1024).is_err());
        assert!(keynote(&data, 2, 1024).is_err());
        assert!(pages(&data, 1024).is_err());
        let mut sheet = Document::new_spreadsheet("Data", "Q1", 4, 3)?;
        sheet.table_mut("Q1")?.set("A2", 2)?;
        sheet.table_mut("Q1")?.formula("A3", "=A2*2", 4)?;
        sheet.table_mut("Q1")?.set("A2", 7)?;
        let path = dir.path().join("example.numbers");
        sheet.save(&path)?;
        let data = std::fs::read(&path)?;
        let (name, cell) = numbers(&data, "Data", "A2", 1024)?;
        assert_eq!(name, "Q1");
        assert_eq!(cell.stored.value.as_deref(), Some("7"));
        assert!(
            numbers(&data, "Data", "A3", 1024)
                .unwrap_err()
                .to_string()
                .contains("Cached value omitted")
        );
        assert!(numbers(&data, "Other", "A2", 1024).is_err());
        assert!(keynote(&data, 1, 1024).is_err());
        Ok(())
    }

    #[test]
    fn counts_all_blocks_before_expanding_any() {
        let block = snap::raw::Encoder::new().compress_vec(&[1; 1024]).unwrap();
        let mut chunk = vec![0, block.len() as u8, 0, 0];
        chunk.extend(block);
        let mut budget = 2047;
        charge_snappy(&chunk, &mut budget).unwrap();
        assert_eq!(budget, 1023);
        assert!(charge_snappy(&chunk, &mut budget).is_err());
        assert!(charge_snappy(&chunk[..5], &mut budget).is_err());
        assert!(charge_snappy(&[1, 0, 0, 0], &mut budget).is_err());
    }
    #[test]
    fn malformed_input_cannot_select_a_default_document() {
        for data in [b"".as_slice(), b"not a zip", b"PK\x03\x04"] {
            assert!(pages(data, 1024).is_err());
            assert!(keynote(data, 1, 1024).is_err());
            assert!(numbers(data, "Sheet1", "A1", 1024).is_err());
        }
    }
}
