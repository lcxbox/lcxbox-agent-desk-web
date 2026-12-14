//! Immutable Office artifact inputs. Numbers retain their decimal representation.
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use wincode::{SchemaRead, SchemaWrite};

#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum TableSource {
    PreviewId(String),
    Table(InlineTable),
}

#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
#[serde(deny_unknown_fields)]
pub struct InlineTable {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<TableCell>>,
}

#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
#[serde(untagged, deny_unknown_fields)]
pub enum TableCell {
    Text(String),
    Integer(i64),
    Decimal { decimal: String },
    Blank,
}

fn valid_text(text: &str) -> bool {
    text.chars().count() <= 8192
        && text.chars().all(|ch| {
            matches!(ch, '\t' | '\n' | '\r')
                || (!ch.is_control() && !matches!(ch, '\u{fffe}' | '\u{ffff}'))
        })
}

fn decimal_number(value: &str) -> bool {
    let value = value.strip_prefix('-').unwrap_or(value);
    let Some((whole, fraction)) = value.split_once('.') else {
        return false;
    };
    !whole.is_empty()
        && (whole == "0" || !whole.starts_with('0'))
        && (1..=15).contains(&fraction.len())
        && whole
            .bytes()
            .chain(fraction.bytes())
            .all(|c| c.is_ascii_digit())
        && whole
            .bytes()
            .chain(fraction.bytes())
            .skip_while(|&c| c == b'0')
            .count()
            <= 15
}

impl InlineTable {
    pub fn validate(&self, max_columns: usize, max_rows: usize) -> Result<(), &'static str> {
        let width = self.columns.len();
        if !(1..=max_columns).contains(&width)
            || !(1..=max_rows).contains(&self.rows.len())
            || self.rows.len() * width > 4096
        {
            return Err("Table exceeds the output format limits or 4096 cells, or is empty.");
        }
        let mut names = std::collections::HashSet::new();
        if self
            .columns
            .iter()
            .any(|name| name.trim().is_empty() || !valid_text(name) || !names.insert(name.trim()))
        {
            return Err("Provide unique non-empty column headings.");
        }
        for row in &self.rows {
            if row.len() != width {
                return Err("Each row must have one cell per column.");
            }
            for cell in row {
                if !match cell {
                    TableCell::Blank => true,
                    TableCell::Text(text) => valid_text(text),
                    TableCell::Integer(n) => n.unsigned_abs() < 1_000_000_000_000_000,
                    TableCell::Decimal { decimal } => decimal_number(decimal),
                } {
                    return Err(
                        "Use valid XML text up to 8192 characters or at most 15 significant decimal digits.",
                    );
                }
            }
        }
        if serde_json::to_vec(self)
            .map_err(|_| "Invalid table.")?
            .len()
            > 32 * 1024
        {
            return Err("Inline tables must fit within 32 KiB.");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn cells_keep_types_and_precision_on_both_transports() {
        let data = json!({"table":{"columns":["a","b","c","d"],"rows":[["001",3,{"decimal":"-12.50"},null]]}});
        let source: TableSource = serde_json::from_value(data.clone()).unwrap();
        assert_eq!(serde_json::to_value(&source).unwrap(), data);
        let bytes = wincode::serialize(&source).unwrap();
        assert_eq!(wincode::deserialize::<TableSource>(&bytes).unwrap(), source);
        for cell in ["true", "1.2", "1e-500", r#"{"decimal":"1.2","x":0}"#, "[]"] {
            assert!(serde_json::from_str::<TableCell>(cell).is_err(), "{cell}");
        }
        for value in [
            "1e9",
            "1.",
            ".2",
            "01.2",
            "0.1234567890123456",
            "100000000000000.1",
        ] {
            assert!(!decimal_number(value));
        }
        assert!(decimal_number("-0.000000000000001"));
    }
}
