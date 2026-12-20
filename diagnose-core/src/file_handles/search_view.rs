//! Format only redacted search receipts. Coordinates come from the device.
use crate::{chat::ChatMessage, result_model_ids::ResultLocator, search_matcher::SearchMatcher};
use desk_agent_protocol::computer_use::FileSearchHit;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Debug, PartialEq, Eq, serde::Deserialize)]
pub(crate) struct Selection {
    query: String,
    #[serde(default)]
    regex: Option<bool>,
    #[serde(default)]
    case_sensitive: Option<bool>,
    #[serde(default)]
    output_mode: Option<String>,
}

const OMITTED: &str = "[正文省略]";
const LIMIT: usize = 512;

fn excerpt(text: &str, matcher: Option<&SearchMatcher>) -> String {
    let Some(range) = matcher.and_then(|m| m.find(text)) else {
        return OMITTED.into();
    };
    let budget = LIMIT - 2 * "…".len();
    let start = range
        .start
        .saturating_sub(budget.saturating_sub(range.len()) / 2)
        .min(text.len().saturating_sub(budget));
    let end = text.floor_char_boundary(start + budget);
    let start = text.ceil_char_boundary(start);
    format!(
        "{}{}{}",
        if start > 0 { "…" } else { "" },
        &text[start..end],
        if end < text.len() { "…" } else { "" }
    )
}

fn render(hits: &[FileSearchHit], counts: &[usize], matcher: Option<&SearchMatcher>) -> String {
    let mut rows = BTreeMap::new();
    let mut matches = BTreeSet::new();
    for (hit, &count) in hits.iter().zip(counts) {
        matches.insert(hit.line);
        let visible = hit.text.matches('\n').count() + 1 == count && !hit.text.is_empty();
        for (offset, line) in hit.text.split('\n').take(count).enumerate() {
            let number = hit.start_line + offset as u64;
            let row = visible.then_some(line);
            rows.entry(number)
                .and_modify(|prev| {
                    if *prev != row {
                        *prev = None
                    }
                })
                .or_insert(row);
        }
        rows.entry(hit.line).or_insert(None);
    }
    let mut result = Vec::new();
    let mut last = None;
    for (number, row) in rows {
        if last.is_some_and(|n| number - n > 1) {
            result.push("--".to_owned());
        }
        let separator = if matches.contains(&number) { ':' } else { '-' };
        let line = row.unwrap_or(OMITTED);
        let bounded;
        let line = if line.len() > LIMIT {
            bounded = excerpt(line, matcher);
            &bounded
        } else {
            line
        };
        result.push(format!("{number}{separator}{line}"));
        last = Some(number);
    }
    result.join("\n")
}

pub(crate) struct Layout(Vec<Vec<usize>>);

impl Layout {
    pub(crate) fn capture(message: &ChatMessage) -> Option<Self> {
        if message.data_envelope.as_ref()?.provenance.source_tool_name
            != crate::tool_names::SEARCH_TEXT_FILES
        {
            return None;
        }
        let value: Value = serde_json::from_str(&message.text).ok()?;
        Some(Self(
            value["files"]
                .as_array()?
                .iter()
                .map(|file| {
                    file["matches"]
                        .as_array()?
                        .iter()
                        .map(|hit| Some(hit["text"].as_str()?.matches('\n').count() + 1))
                        .collect()
                })
                .collect::<Option<_>>()?,
        ))
    }

    pub(crate) fn format(self, message: &mut ChatMessage, locators: &[ResultLocator]) {
        let selection = locators
            .iter()
            .find(|v| v.message_id == message.message_id)
            .and_then(|v| v.search.as_ref());
        let lines = selection.is_some_and(|s| s.output_mode.as_deref() == Some("lines"));
        let Ok(mut value) = serde_json::from_str::<Value>(&message.text) else {
            return;
        };
        let Some(files) = value["files"].as_array_mut() else {
            return;
        };
        let matcher = std::cell::OnceCell::new();
        for (file, counts) in files.iter_mut().zip(self.0) {
            let Some(obj) = file.as_object_mut() else {
                continue;
            };
            let Some(raw) = obj.remove("matches") else {
                continue;
            };
            let Ok(hits) = serde_json::from_value::<Vec<FileSearchHit>>(raw) else {
                continue;
            };
            if lines {
                obj.insert("returned_matches".into(), json!(hits.len()));
                obj.insert(
                    "lines".into(),
                    json!(hits.iter().map(|h| h.line).collect::<Vec<_>>()),
                );
            } else {
                let compiled = if hits.iter().any(|h| h.text.len() > LIMIT) {
                    matcher
                        .get_or_init(|| {
                            selection.and_then(|s| {
                                SearchMatcher::build(
                                    &s.query,
                                    s.regex.unwrap_or(true),
                                    s.case_sensitive.unwrap_or(true),
                                )
                                .ok()
                            })
                        })
                        .as_ref()
                } else {
                    None
                };
                obj.insert("text".into(), json!(render(&hits, &counts, compiled)));
            }
        }
        if lines {
            value["output_mode"] = json!("lines");
        }
        message.replace_identifiers(value.to_string());
    }
}

#[test]
fn file_evidence_selection_merges_coordinates_and_hides_conflicts() {
    let hit = |start_line, line, text: &str| FileSearchHit {
        start_line,
        line,
        text: text.into(),
    };
    let hits = [
        hit(1, 2, "a\nb\n<redacted>"),
        hit(2, 3, "b\nsecret\nd"),
        hit(5, 5, "e"),
        hit(8, 8, ""),
    ];
    let text = render(&hits, &[3, 3, 1, 1], None);
    assert_eq!(text, "1-a\n2:b\n3:[正文省略]\n4-d\n5:e\n--\n8:[正文省略]");
    let long = "中".repeat(600) + "needle";
    let short = excerpt(
        &long,
        Some(&SearchMatcher::build("needle", true, true).unwrap()),
    );
    assert!(short.len() <= LIMIT && short.ends_with("needle"));
    assert_eq!(excerpt(&long, None), OMITTED);
}
