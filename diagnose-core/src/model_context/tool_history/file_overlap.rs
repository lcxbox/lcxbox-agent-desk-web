//! A file reference is valid only while its complete source is in this request.
use super::{
    ChatMessage, ModelRequest, Replay, TextLineRange, ToolHistory, ToolStatus, Value, eligible,
    file, json,
};
use crate::provider_preflight::text_file::read_window::ReadMode;
use std::collections::HashMap;

const MAX_BASES_PER_FILE: usize = 4;

fn line_overlap(a: (u64, u64), b: (u64, u64)) -> u64 {
    let start = a.0.max(b.0);
    let end = a.1.min(b.1);
    if start <= end { end - start + 1 } else { 0 }
}

fn record_base<'a>(
    bases: &mut Vec<(&'a str, String, u64, u64)>,
    pinned: &std::collections::HashSet<&str>,
    id: &'a str,
    sha256: &str,
    range: (u64, u64),
) {
    // Keep up to `MAX_BASES_PER_FILE` non-overlapping complete bases for the
    // latest file version, preserving any base still referenced by an accepted
    // `FileOverlap` dependent.
    bases.retain(|(bid, b_sha, s, e)| {
        b_sha == sha256 && (pinned.contains(*bid) || line_overlap((*s, *e), range) == 0)
    });
    bases.push((id, sha256.to_owned(), range.0, range.1));
    if bases.len() > MAX_BASES_PER_FILE
        && let Some(evict) = bases
            .iter()
            .position(|(bid, _, _, _)| !pinned.contains(*bid))
    {
        bases.remove(evict);
    }
}

/// Only accepted, independent reads can supply a base. The file alias binds the
/// device, approved root and resolved path. Never consult the checkpoint index.
pub(crate) fn select(request: &mut ModelRequest, history: &ToolHistory) {
    let Some(refs) = request.ui_references.as_ref() else {
        return;
    };
    if history.active.is_empty() {
        return;
    }
    let locator_index_by_msg: HashMap<String, usize> = request
        .result_locators
        .iter()
        .enumerate()
        .map(|(i, l)| (l.message_id.clone(), i))
        .collect();
    let pinned_bases: std::collections::HashSet<String> = request
        .result_locators
        .iter()
        .filter_map(|l| match &l.replay {
            Replay::FileOverlap(base) => Some(base.clone()),
            _ => None,
        })
        .collect();
    let pinned_refs: std::collections::HashSet<&str> =
        pinned_bases.iter().map(String::as_str).collect();
    let mut bases_by_file: HashMap<&str, Vec<(&str, String, u64, u64)>> = HashMap::new();
    for m in &request.messages {
        if super::name(m) != Some("read_text_file") {
            continue;
        }
        let id = &m.message_id;
        let Some(alias) = refs.file_alias_for_message(id, None) else {
            continue;
        };
        let Some(&loc_idx) = locator_index_by_msg.get(id.as_str()) else {
            bases_by_file.remove(alias);
            continue;
        };
        let loc = &mut request.result_locators[loc_idx];
        if matches!(
            loc.replay,
            Replay::Receipt | Replay::Prefix(_) | Replay::UiReceipt(_) | Replay::Superseded(_)
        ) || matches!(loc.text_read, Some(ReadMode::Search { .. }))
        {
            continue;
        }
        if loc.text_read != Some(ReadMode::Body)
            || !eligible(m)
            || m.tool_status != Some(ToolStatus::Completed)
            || m.tool_ok == Some(false)
        {
            bases_by_file.remove(alias);
            continue;
        }
        let Some(read) = file(m) else {
            continue;
        };
        if read.truncated
            || read.next_start_byte.is_some()
            || !read.matches.is_empty()
            || !read.segments.is_empty()
            || read.start_line == 0
            || read.end_line < read.start_line
            || read.end_line > read.total_lines
        {
            continue;
        }
        let range = (read.start_line, read.end_line);
        let bases = bases_by_file.entry(alias).or_default();
        let best_base = (!read.sha256.is_empty())
            .then(|| {
                bases
                    .iter()
                    .filter_map(|(bid, b_sha, bs, be)| {
                        if b_sha != &read.sha256 {
                            return None;
                        }
                        let ov = line_overlap((*bs, *be), range);
                        (ov > 0).then_some((ov, *bid))
                    })
                    .max_by_key(|&(ov, _)| ov)
                    .map(|(_, bid)| bid)
            })
            .flatten();
        match (&loc.replay, best_base) {
            (Replay::Full, _) if history.active.contains_key(id) && best_base.is_none() => {
                if !read.sha256.is_empty() {
                    record_base(bases, &pinned_refs, id, &read.sha256, range);
                }
            }
            // A parallel read may itself have to be displayed in full.
            // Do not let a sibling reference text hidden behind that read.
            (Replay::Full, Some(base)) => {
                if history.active.contains_key(id) {
                    // Already delivered as full: keep it as a full base candidate for later reads.
                    record_base(bases, &pinned_refs, id, &read.sha256, range);
                } else {
                    loc.replay = Replay::FileOverlap(base.to_owned());
                }
            }
            (Replay::FileOverlap(base), _)
                if bases
                    .iter()
                    .any(|(bid, b_sha, _, _)| *bid == base.as_str() && b_sha == &read.sha256) => {}
            (Replay::FileOverlap(_), _) => {
                loc.replay = Replay::Full;
                if history.active.contains_key(id) && !read.sha256.is_empty() {
                    record_base(bases, &pinned_refs, id, &read.sha256, range);
                }
            }
            _ => {}
        }
    }
}

pub(crate) fn project(original: &ModelRequest, projected: &mut ModelRequest) {
    let orig_pos: HashMap<&str, usize> = original
        .messages
        .iter()
        .enumerate()
        .map(|(i, m)| (m.message_id.as_str(), i))
        .collect();
    let mut expanded = std::collections::HashSet::new();
    for loc in &mut projected.result_locators {
        let Replay::FileOverlap(base) = &loc.replay else {
            continue;
        };
        let Some(&i) = orig_pos.get(loc.message_id.as_str()) else {
            continue;
        };
        let Some(&j) = orig_pos.get(base.as_str()).filter(|&&j| j < i) else {
            loc.replay = Replay::Full;
            continue;
        };
        // Once a prior dependent expands it becomes the latest visible text.
        if !expanded.contains(base)
            && let Some(short) = difference(
                &original.messages[j],
                &original.messages[i],
                &projected.messages[j].text,
                &projected.messages[i].text,
            )
        {
            projected.messages[i].replace_identifiers(short);
        } else {
            expanded.insert(base.clone());
            loc.replay = Replay::Full;
        }
    }
}

fn difference(base: &ChatMessage, next: &ChatMessage, before: &str, after: &str) -> Option<String> {
    let a = file(base)?;
    let b = file(next)?;
    if a.sha256.is_empty()
        || a.sha256 != b.sha256
        || a.byte_len != b.byte_len
        || a.total_lines != b.total_lines
    {
        return None;
    }
    for read in [&a, &b] {
        if read.truncated
            || read.next_start_byte.is_some()
            || !read.matches.is_empty()
            || !read.segments.is_empty()
            || read.start_line == 0
            || read.end_line > read.total_lines
        {
            return None;
        }
    }
    let start = a.start_line.max(b.start_line);
    let end = a.end_line.min(b.end_line);
    if start > end {
        return None;
    }
    let prior: Value = serde_json::from_str(before).ok()?;
    let mut current: Value = serde_json::from_str(after).ok()?;
    if !prior["file"].is_string() || prior["file"] != current["file"] {
        return None;
    }
    let old = prior["content_utf8"]
        .as_str()?
        .split_inclusive('\n')
        .collect::<Vec<_>>();
    let new = current["content_utf8"]
        .as_str()?
        .split_inclusive('\n')
        .collect::<Vec<_>>();
    if old.len() as u64 != a.end_line - a.start_line + 1
        || new.len() as u64 != b.end_line - b.start_line + 1
    {
        return None;
    }
    let left = (start - b.start_line) as usize;
    let right = (end - b.start_line) as usize + 1;
    let offset = (start - a.start_line) as usize;
    if new[left..right] != old[offset..offset + right - left] {
        return None;
    }
    let mut parts = Vec::new();
    if left > 0 {
        parts.push(json!({"lines":[b.start_line,start-1],"text":new[..left].concat()}));
    }
    if right < new.len() {
        parts.push(json!({"lines":[end+1,b.end_line],"text":new[right..].concat()}));
    }
    let body = current.as_object_mut()?;
    body.remove("content_utf8");
    body.insert(
        "same_as_previous_content_utf8".into(),
        json!({"source_lines":[a.start_line,a.end_line],"lines":[start,end]}),
    );
    if !parts.is_empty() {
        body.insert("segments".into(), Value::Array(parts));
    }
    let short = current.to_string();
    let cost = |s: &str| json!(s).to_string().len();
    (cost(&short) < cost(after)).then_some(short)
}

pub(super) fn shown(m: &ChatMessage) -> Vec<TextLineRange> {
    let Ok(v) = serde_json::from_str::<Value>(&m.text) else {
        return vec![];
    };
    v["segments"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|part| {
            Some(TextLineRange {
                start_line: part["lines"][0].as_u64()?,
                end_line: part["lines"][1].as_u64()?,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn record_base_retains_up_to_four_non_overlapping_same_version_bases() {
        let mut bases = Vec::new();
        let none = std::collections::HashSet::new();
        record_base(&mut bases, &none, "b1", "v1", (1, 100));
        record_base(&mut bases, &none, "b2", "v1", (101, 200));
        record_base(&mut bases, &none, "b3", "v1", (201, 300));
        record_base(&mut bases, &none, "b4", "v1", (301, 400));
        record_base(&mut bases, &none, "b5", "v1", (401, 500));
        assert_eq!(bases.len(), MAX_BASES_PER_FILE);
        assert_eq!(bases[0].0, "b2");
        assert_eq!(bases[3].0, "b5");

        // Pinned base referenced by an accepted `FileOverlap` is kept across overlap.
        let mut pinned = std::collections::HashSet::new();
        pinned.insert("b2");
        record_base(&mut bases, &pinned, "b6", "v1", (101, 150));
        assert!(bases.iter().any(|(id, _, _, _)| *id == "b2"));

        // Overlapping a newer version clears old version bases.
        record_base(&mut bases, &none, "n1", "v2", (1, 100));
        assert_eq!(bases.len(), 1);
        assert_eq!(bases[0].0, "n1");
    }

    #[test]
    fn line_overlap_picks_largest_single_base_match() {
        assert_eq!(line_overlap((1, 200), (100, 250)), 101);
        assert_eq!(line_overlap((201, 400), (100, 250)), 50);
        assert_eq!(line_overlap((1, 50), (51, 100)), 0);
    }
}
