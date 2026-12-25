//! Exact, policy-bound reads from original inline tool results.
use super::*;
use crate::model_context::tool_history::{self, Replay, ToolHistory};
use crate::search_matcher::SearchMatcher;
use serde_json::Value;
use sha2::{Digest, Sha256};

#[derive(Deserialize, Serialize, Default)]
#[serde(deny_unknown_fields)]
struct Exact {
    result_message_id: Option<String>,
    file_index: Option<bool>,
    file: Option<String>,
    cursor: Option<String>,
    max_bytes: Option<usize>,
    field: Option<String>,
    start_line: Option<u64>,
    max_lines: Option<u64>,
    query: Option<String>,
    regex: Option<bool>,
    case_sensitive: Option<bool>,
    context_lines: Option<usize>,
}

pub(crate) fn requested(call: &ToolCall) -> bool {
    serde_json::from_str::<Value>(&call.arguments_json)
        .is_ok_and(|v| v.get("file_index").is_some() || v.get("result_message_id").is_some())
}
fn unavailable() -> AgentError {
    invalid("Historical result unavailable for this selection.")
}
fn find<'a>(value: &'a Value, key: &str) -> Option<&'a Value> {
    let obj = value.as_object()?;
    obj.get(key)
        .or_else(|| obj.values().find_map(|v| find(v, key)))
}

impl Exact {
    fn select(
        &self,
        tool: &str,
        projected: &str,
        refs: Option<&crate::ui_references::UiReferenceState>,
    ) -> Result<String, AgentError> {
        let range = self.start_line.is_some() || self.max_lines.is_some();
        if (self.query.is_none()
            && (self.regex.is_some()
                || self.case_sensitive.is_some()
                || self.context_lines.is_some()))
            || (self.query.is_some() && (range || self.field.is_none()))
            || self.start_line == Some(0)
            || self.max_lines == Some(0)
            || self.context_lines.unwrap_or(0) > 5
        {
            return Err(invalid(
                "Use a file line window or a field query, never both.",
            ));
        }
        let Some(field) = self.field.as_deref().or(range.then_some("body")) else {
            return Ok(projected.into());
        };
        let value: Value = serde_json::from_str(projected).map_err(|_| unavailable())?;
        let matcher = self
            .query
            .as_deref()
            .map(|q| {
                if q.len() > 512 {
                    return Err(invalid("query exceeds 512 bytes"));
                }
                SearchMatcher::build(
                    q,
                    self.regex.unwrap_or(true),
                    self.case_sensitive.unwrap_or(true),
                )
            })
            .transpose()?;
        let context = self.context_lines.unwrap_or_default();
        let mut chunks = Vec::new();
        match (tool, field) {
            ("read_text_file", "body") => {
                if let Some(segments) = find(&value, "segments").and_then(Value::as_array) {
                    for s in segments {
                        if let Some(start) = s["lines"][0].as_u64() {
                            chunks.push((start, s["text"].as_str().ok_or_else(unavailable)?));
                        }
                    }
                } else {
                    chunks.push((
                        find(&value, "start_line")
                            .and_then(Value::as_u64)
                            .unwrap_or(1),
                        find(&value, "content_utf8")
                            .and_then(Value::as_str)
                            .ok_or_else(unavailable)?,
                    ));
                }
            }
            ("exec_command", "stdout" | "stderr" | "terminal") if !range => {
                chunks.push((
                    1,
                    find(&value, field)
                        .and_then(Value::as_str)
                        .ok_or_else(unavailable)?,
                ));
            }
            ("read_text_file" | "search_text_files", "matches")
            | ("inspect_files", "entries")
            | ("inspect_desktop_ui", "nodes")
                if !range && context == 0 =>
            {
                let accepts = |item: &Value, attrs: &[&str]| {
                    matcher.as_ref().is_none_or(|m| {
                        item.as_str()
                            .into_iter()
                            .chain(attrs.iter().filter_map(|a| item.get(*a)?.as_str()))
                            .any(|s| s.lines().any(|line| m.matches_line(line)))
                    })
                };
                let mut selected = Vec::new();
                if tool == "search_text_files" {
                    for file in value["files"].as_array().ok_or_else(unavailable)? {
                        for hit in file["matches"].as_array().ok_or_else(unavailable)? {
                            if accepts(hit, &["text"]) {
                                selected.push(json!({"file":file["file"],"relative_path":file["relative_path"],"match":hit}));
                            }
                        }
                    }
                } else {
                    let keys: &[&str] = match field {
                        "matches" => &["matches"],
                        "entries" => &["files", "directories"],
                        _ => &["nodes"],
                    };
                    let attrs: &[&str] = match field {
                        "matches" => &["text"],
                        "entries" => &["name", "display_name", "relative_path"],
                        _ => &["name", "role", "native_id", "value", "text", "description"],
                    };
                    let mut available = false;
                    for key in keys {
                        let Some(items) = find(&value, key).and_then(Value::as_array) else {
                            continue;
                        };
                        available = true;
                        selected.extend(items.iter().filter(|item| accepts(item, attrs)).cloned());
                    }
                    if !available {
                        return Err(unavailable());
                    }
                }
                if field == "nodes" {
                    return crate::ui_model_tree::render_selected(&value, selected, refs)
                        .ok_or_else(unavailable);
                }
                return Ok(Value::Array(selected).to_string());
            }
            _ => return Err(unavailable()),
        }
        if chunks.is_empty() {
            return Err(unavailable());
        }
        if matcher.is_none() && !range && chunks.len() == 1 {
            return Ok(chunks[0].1.to_owned());
        }
        let first = self.start_line.unwrap_or(1);
        let end = first.saturating_add(self.max_lines.unwrap_or(u64::MAX));
        let mut result = String::new();
        for (start, text) in chunks {
            let lines = text.lines().collect::<Vec<_>>();
            let mut keep = vec![false; lines.len()];
            for (i, line) in lines.iter().enumerate() {
                if (first..end).contains(&(start + i as u64))
                    && matcher.as_ref().is_none_or(|m| m.matches_line(line))
                {
                    keep[i.saturating_sub(context)..(i + context + 1).min(lines.len())].fill(true);
                }
            }
            for (i, line) in lines.iter().enumerate() {
                if keep[i] {
                    result.push_str(&format!("{}:{}\n", start + i as u64, line));
                }
            }
        }
        if range && result.is_empty() {
            return Err(unavailable());
        }
        Ok(result)
    }

    fn page(
        &mut self,
        ctx: &HistoryLoadContext<'_>,
        session: &str,
        alias: &str,
        text: &str,
        truncated: Option<bool>,
        complete: &[desk_agent_protocol::computer_use::TextLineRange],
    ) -> Result<String, AgentError> {
        let size = self.max_bytes.take().unwrap_or(4096);
        if !(1..=8192).contains(&size) {
            return Err(invalid("max_bytes must be 1..8192"));
        }
        let cursor = self.cursor.take();
        let mut binding = Sha256::new();
        binding.update(serde_json::to_vec(&(session, alias, &self, truncated)).unwrap());
        binding.update(text);
        let token = |n: usize| {
            format!(
                "p{n:x}.{:x}",
                binding
                    .clone()
                    .chain_update((n as u64).to_be_bytes())
                    .finalize()
            )
        };
        let start = if let Some(c) = cursor {
            let n = c
                .strip_prefix('p')
                .and_then(|s| s.split_once('.'))
                .and_then(|(n, _)| usize::from_str_radix(n, 16).ok())
                .ok_or_else(unavailable)?;
            if n >= text.len() || !text.is_char_boundary(n) || token(n) != c {
                return Err(invalid("History cursor expired. Restart the selection."));
            }
            n
        } else {
            0
        };
        let mut n = size.min(text.len() - start);
        loop {
            let end = text.floor_char_boundary(start + n);
            if end == start && !text.is_empty() {
                return Err(invalid(
                    "Insufficient history bytes for the next character.",
                ));
            }
            let more = end < text.len();
            let mut page = json!({"source":alias,"source_truncated":truncated,"field":self.field,"text_fragment":&text[start..end],"has_more":more,"cursor":more.then(||token(end)),"remaining_calls":ctx.remaining_calls});
            if self.query.is_none() && (self.start_line.is_some() || self.max_lines.is_some()) {
                let mut rows = Vec::new();
                let mut at = start;
                for row in text[start..end].split_inclusive('\n') {
                    if (at == 0 || text.as_bytes()[at - 1] == b'\n')
                        && row.ends_with('\n')
                        && let Some((s, _)) = row.split_once(':')
                        && let Ok(n) = s.parse::<u64>()
                        && complete
                            .iter()
                            .any(|range| (range.start_line..=range.end_line).contains(&n))
                    {
                        rows.push(desk_agent_protocol::computer_use::TextLineRange {
                            start_line: n,
                            end_line: n,
                        });
                    }
                    at += row.len();
                }
                tool_history::merge_lines(&mut rows);
                if !rows.is_empty() {
                    page["shown_lines"] = json!(rows);
                }
            }
            if let Some(content) = serialize_and_check_fit(
                &page,
                ctx.call_id,
                ctx.max_response_bytes
                    .unwrap_or(MAX_HISTORY_RESULT_BYTES)
                    .min(8192),
            )? {
                return Ok(content);
            }
            if n == 0 {
                return Err(invalid("Insufficient history budget."));
            }
            n /= 2;
        }
    }
}

pub(crate) fn load(
    call: &ToolCall,
    conversation: &[ChatMessage],
    policy: Option<&ModelEgressPolicy>,
    covered: Option<&str>,
    ctx: &HistoryLoadContext<'_>,
    history: &ToolHistory,
    session: &str,
) -> Result<HistoryLoadResult, AgentError> {
    let mut input: Exact = serde_json::from_str(&call.arguments_json)
        .map_err(|_| invalid("Exact history and ordinary paging are mutually exclusive."))?;
    let refs = ctx.ui_references.ok_or_else(unavailable)?;
    let boundary = covered.and_then(|id| conversation.iter().position(|m| m.message_id == id));
    if input.file_index == Some(true)
        && input.result_message_id.is_none()
        && input.field.is_none()
        && input.start_line.is_none()
        && input.max_lines.is_none()
        && input.query.is_none()
        && input.regex.is_none()
        && input.context_lines.is_none()
        && input.case_sensitive.is_none()
    {
        let end = boundary.ok_or_else(unavailable)?;
        let selected = history
            .files
            .iter()
            .flatten()
            .filter_map(|f| {
                conversation[..=end]
                    .iter()
                    .find(|m| m.message_id == f.message && tool_history::eligible(m))
            })
            .collect::<Vec<_>>();
        let (auth, _) = authorize_candidates(conversation, &selected, None, policy)?;
        let mut rows = vec![];
        let mut source_envelopes = vec![];
        for a in auth {
            let id = &a.message.message_id;
            if !a.data_read
                && !a.was_image
                && let Some(file) = refs.file_alias_for_message(id, None)
                && input.file.as_deref().is_none_or(|f| f == file)
                && let Some(alias) = refs.message_alias(id)
                && let Some(read) = tool_history::file(&a.message)
            {
                let Some((version, source)) =
                    history
                        .files
                        .iter()
                        .enumerate()
                        .find_map(|(version, group)| {
                            group
                                .iter()
                                .find(|s| s.message == *id)
                                .map(|s| (version + 1, s))
                        })
                else {
                    continue;
                };
                rows.push(json!({
                    "file":file,"historical_group":version,"result_message_id":alias,
                    "shown_lines":source.shown,"lines":[read.start_line,read.end_line],
                    "segments":read.segments.iter().map(|s|s.returned).collect::<Vec<_>>(),
                    "source_truncated":read.truncated
                }));
                source_envelopes.extend(a.exported_envelope);
            }
        }
        let content = input.page(
            ctx,
            session,
            "file_index",
            &json!({"coverage":"bounded","files":rows}).to_string(),
            None,
            &[],
        )?;
        return Ok(HistoryLoadResult {
            content,
            source_envelopes,
        });
    }
    if input.file_index.is_some() || input.file.is_some() {
        return Err(unavailable());
    }
    let id = input.result_message_id.as_deref().ok_or_else(unavailable)?;
    let alias = refs.message_alias(id).ok_or_else(unavailable)?;
    let (pos, m) = conversation
        .iter()
        .enumerate()
        .find(|(_, m)| m.message_id == id)
        .ok_or_else(unavailable)?;
    if !tool_history::eligible(m)
        || !(boundary.is_some_and(|b| pos <= b)
            || history
                .active
                .get(id)
                .is_some_and(|d| d.replay != Replay::Full))
        || !ctx.result_locators.iter().any(|l| l.message_id == id)
    {
        return Err(unavailable());
    }
    let (mut auth, _) = authorize_candidates(conversation, &[m], Some(0), policy)?;
    let mut a = auth
        .pop()
        .filter(|a| !a.was_image && !a.data_read)
        .ok_or_else(unavailable)?;
    let message = &mut a.message;
    crate::ui_model_ids::project_model_message(
        message,
        ctx.ui_references,
        ctx.result_locators,
        ModelUseCase::Agent,
    );
    let layout = crate::file_handles::search_view::Layout::capture(message);
    redact_message_full(
        message,
        ctx.custom_redaction.ok_or_else(unavailable)?,
        ctx.known_secrets.ok_or_else(unavailable)?,
    );
    let truncated = serde_json::from_str::<Value>(&message.text)
        .ok()
        .and_then(|v| {
            if matches!(input.field.as_deref(), Some("stdout" | "stderr")) {
                return Some(
                    find(&v, &format!("{}_truncated", input.field.as_ref().unwrap()))
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                );
            }
            if input.field.as_deref() == Some("terminal") {
                return Some(
                    find(&v, "truncated")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                );
            }
            find(&v, "truncated").and_then(Value::as_bool).or_else(|| {
                (a.source_tool_name == "list_applications")
                    .then(|| {
                        find(&v, "enumeration_complete")
                            .and_then(Value::as_bool)
                            .map(|complete| !complete)
                    })
                    .flatten()
            })
        });
    if input.field.is_none()
        && let Some(layout) = layout
    {
        layout.format(message, ctx.result_locators);
    }
    match input.field.as_deref() {
        None => {
            crate::ui_model_tree::format(message, ctx.ui_references);
        }
        Some("nodes") => crate::ui_model_tree::exact_nodes(message, ctx.ui_references),
        _ => {}
    }
    let text = input.select(&a.source_tool_name, &message.text, ctx.ui_references)?;
    // Numbered output can include either end of a split line. Only whole
    // source lines seen in one page count towards the next checkpoint.
    let mut complete = Vec::new();
    if (input.start_line.is_some() || input.max_lines.is_some())
        && let Some(read) = tool_history::file(m)
    {
        complete = tool_history::complete_lines(&read);
        let locator = ctx
            .result_locators
            .iter()
            .find(|l| l.message_id == id)
            .ok_or_else(unavailable)?;
        if conversation[..pos]
            .iter()
            .rev()
            .flat_map(|m| &m.tool_calls)
            .find(|c| c.id == locator.call_id)
            .and_then(|c| serde_json::from_str::<Value>(&c.arguments_json).ok())
            .is_some_and(|v| v["start_byte"].as_u64().unwrap_or(0) > 0)
        {
            for range in &mut complete {
                range.start_line = range.start_line.saturating_add(1);
            }
        }
    }
    let content = input.page(ctx, session, alias, &text, truncated, &complete)?;
    Ok(HistoryLoadResult {
        content,
        source_envelopes: a.exported_envelope.into_iter().collect(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use desk_agent_protocol::computer_use::TextLineRange;

    fn context() -> HistoryLoadContext<'static> {
        HistoryLoadContext {
            ui_references: None,
            result_locators: &[],
            custom_redaction: None,
            known_secrets: None,
            call_id: "history-call",
            max_response_bytes: Some(1024),
            remaining_calls: Some(2),
        }
    }

    #[test]
    fn exact_ui_nodes_match_native_id_without_searching_reference_fields() {
        let select = Exact {
            field: Some("nodes".into()),
            query: Some("^save-field$".into()),
            ..Default::default()
        };
        let source = json!({"ReadContext":{"DesktopUiInspect":{"truncated":false,"nodes":[
            {"native_id":"save-field","name":"Match","role":"AXButton","location":{"status":"hidden","window":{"id":"w3"}}},
            {"native_id":"save-field-copy","name":"Partial","role":"AXButton"},
            {"element_id":"save-field","name":"Wrong","role":"AXButton"}
        ]}}});
        let result = select
            .select("inspect_desktop_ui", &source.to_string(), None)
            .unwrap();
        assert!(
            result.contains("n=1") && result.contains("Match"),
            "{result}"
        );
        assert!(result.contains("w3"), "{result}");
        assert!(!result.contains("Partial") && !result.contains("Wrong"));
    }

    #[test]
    fn exact_cursor_binds_source_session_and_query_and_preserves_unicode() {
        let text = "a\u{754c}\n".repeat(450);
        let selection = |cursor| Exact {
            field: Some("stdout".into()),
            query: Some("a".into()),
            cursor,
            ..Default::default()
        };
        let ctx = context();
        let mut cursor = None;
        let mut actual = String::new();
        loop {
            let out = selection(cursor)
                .page(&ctx, "one", "msg1", &text, Some(true), &[])
                .unwrap();
            assert!(
                crate::ai_agent::history::serialized_tool_response_bytes(ctx.call_id, &out, None)
                    .unwrap()
                    <= 1024
            );
            let page: Value = serde_json::from_str(&out).unwrap();
            assert_eq!(page["source_truncated"], true);
            actual.push_str(page["text_fragment"].as_str().unwrap());
            if page["has_more"] == false {
                break;
            }
            cursor = Some(page["cursor"].as_str().unwrap().to_owned());
            for (session, alias, content) in [
                ("two", "msg1", text.as_str()),
                ("one", "msg2", text.as_str()),
                ("one", "msg1", "different"),
            ] {
                assert!(
                    selection(cursor.clone())
                        .page(&ctx, session, alias, content, Some(true), &[])
                        .is_err()
                );
            }
            let mut changed = selection(cursor.clone());
            changed.query = Some("b".into());
            assert!(
                changed
                    .page(&ctx, "one", "msg1", &text, Some(true), &[])
                    .is_err()
            );
        }
        assert_eq!(actual, text);
    }

    #[test]
    fn exact_disjoint_windows_do_not_invent_gap_or_credit_partial_lines() {
        let raw = json!({"segments":[{"lines":[3,4],"text":"start\nbody\n"},{"lines":[9,10],"text":"last\ncut"}]}).to_string();
        let mut window = Exact {
            start_line: Some(3),
            max_lines: Some(8),
            max_bytes: Some(18),
            ..Default::default()
        };
        let text = window.select("read_text_file", &raw, None).unwrap();
        assert_eq!(text, "3:start\n4:body\n9:last\n10:cut\n");
        let complete = [
            TextLineRange {
                start_line: 3,
                end_line: 4,
            },
            TextLineRange {
                start_line: 9,
                end_line: 9,
            },
        ];
        let first: Value = serde_json::from_str(
            &window
                .page(&context(), "one", "msg1", &text, Some(true), &complete)
                .unwrap(),
        )
        .unwrap();
        assert_eq!(first["shown_lines"], json!([complete[0]]));
        window.cursor = Some(first["cursor"].as_str().unwrap().to_owned());
        let second: Value = serde_json::from_str(
            &window
                .page(&context(), "one", "msg1", &text, Some(true), &complete)
                .unwrap(),
        )
        .unwrap();
        assert!(second.get("shown_lines").is_none());
        window.start_line = Some(5);
        window.max_lines = Some(4);
        assert!(window.select("read_text_file", &raw, None).is_err());
    }

    #[test]
    fn exact_terminal_field_selects_pty_output_stream() {
        let pty = json!({"started": true, "exit_code": 0, "terminal": "hello pty\nline 2\n", "truncated": true}).to_string();
        let select = Exact {
            field: Some("terminal".into()),
            ..Default::default()
        };
        let out = select.select("exec_command", &pty, None).unwrap();
        assert_eq!(out, "hello pty\nline 2\n");
    }
}
