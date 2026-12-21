//! A file reference is valid only while its complete source is in this request.
use super::{
    ChatMessage, ModelRequest, Replay, TextLineRange, ToolHistory, ToolStatus, Value, eligible,
    file, json,
};
use crate::provider_preflight::text_file::read_window::ReadMode;
use std::collections::HashMap;

/// Only accepted, independent reads can supply a base. The file alias binds the
/// device, approved root and resolved path. Never consult the checkpoint index.
pub(crate) fn select(request: &mut ModelRequest, history: &ToolHistory) {
    let Some(refs) = request.ui_references.as_ref() else {
        return;
    };
    if history.active.is_empty() {
        return;
    }
    let mut previous = HashMap::new();
    for m in &request.messages {
        if super::name(m) != Some("read_text_file") {
            continue;
        }
        let id = &m.message_id;
        let Some(alias) = refs.file_alias_for_message(id, None) else {
            continue;
        };
        let Some(loc) = request
            .result_locators
            .iter_mut()
            .find(|l| l.message_id == *id)
        else {
            previous.remove(alias);
            continue;
        };
        if matches!(loc.replay, Replay::Receipt | Replay::Prefix(_))
            || matches!(loc.text_read, Some(ReadMode::Search { .. }))
        {
            continue;
        }
        let prior = previous.remove(alias);
        if loc.text_read != Some(ReadMode::Body)
            || !eligible(m)
            || m.tool_status != Some(ToolStatus::Completed)
            || m.tool_ok == Some(false)
        {
            continue;
        }
        match (&loc.replay, prior) {
            (Replay::Full, _) if history.active.contains_key(id) => {
                previous.insert(alias, id);
            }
            // A parallel read may itself have to be displayed in full.
            // Do not let a sibling reference text hidden behind that read.
            (Replay::Full, Some(base)) => loc.replay = Replay::FileOverlap(base.clone()),
            (Replay::FileOverlap(base), Some(before)) if base == before => {
                previous.insert(alias, before);
            }
            (Replay::FileOverlap(_), _) => loc.replay = Replay::Full,
            _ => {}
        }
    }
}

pub(crate) fn project(original: &ModelRequest, projected: &mut ModelRequest) {
    let mut expanded = std::collections::HashSet::new();
    for loc in &mut projected.result_locators {
        let Replay::FileOverlap(base) = &loc.replay else {
            continue;
        };
        let Some(i) = original
            .messages
            .iter()
            .position(|m| m.message_id == loc.message_id)
        else {
            continue;
        };
        let Some(j) = original.messages[..i]
            .iter()
            .position(|m| m.message_id == *base)
        else {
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
