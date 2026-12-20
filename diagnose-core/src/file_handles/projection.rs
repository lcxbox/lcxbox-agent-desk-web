use super::*;
use crate::provider_preflight::text_file::read_window::ReadMode;
use serde_json::json;

impl UiReferenceState {
    pub(crate) fn project_file_message(
        &self,
        message: &mut ChatMessage,
        locator: Option<&crate::result_model_ids::ResultLocator>,
    ) {
        if !matches!(
            message.role,
            ChatRole::Tool | ChatRole::UntrustedOutput | ChatRole::SystemEvent
        ) {
            return;
        }
        let source = message
            .data_envelope
            .as_ref()
            .map(|label| label.provenance.source_tool_name.as_str())
            .unwrap_or_default();
        let directory_result = matches!(
            source,
            "request_directory" | "directory_decision" | "directory_proposal_pending"
        );
        if !file_tool(source)
            && !directory_result
            && !self.files.receipts.contains_key(&message.message_id)
        {
            return;
        }
        let Ok(mut value) = serde_json::from_str::<Value>(&message.text) else {
            return;
        };
        let id = message.message_id.as_str();
        if message.data_envelope.is_none() {
            crate::result_model_ids::hide_internal(&mut value);
        }
        if directory_result {
            if let Some(request) = value
                .as_object_mut()
                .and_then(|o| o.remove("directory_request_id"))
            {
                if let Some(alias) = request
                    .as_str()
                    .and_then(|req| self.directory_alias_for_request(req))
                {
                    value["directory"] = alias.into();
                }
                message.replace_identifiers(value.to_string());
            }
            return;
        }
        if let Some(list) = value
            .pointer_mut("/ReadContext/FileMetadataInspect")
            .and_then(Value::as_object_mut)
        {
            list.remove("snapshot_id");
            list.remove("entries");
            if list.get("truncated").and_then(Value::as_bool) == Some(false) {
                list.remove("truncated");
            }
            let keep_modified = self.files.time_filtered_receipts.contains(id);
            let mut entries = list
                .remove("directory_entries")
                .and_then(|v| v.as_array().cloned())
                .unwrap_or_default();
            let receipts = self.files.receipts.get(id);
            for item in &mut entries {
                let Some(o) = item.as_object_mut() else {
                    continue;
                };
                let name = o.remove("exact_name");
                let is_dir = o
                    .get("is_directory")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let alias = name.as_ref().and_then(Value::as_str).and_then(|name| {
                    receipts?.iter().find(|alias| {
                        let b = &self.files.handles[*alias];
                        alias.starts_with(if is_dir { 'd' } else { 'f' })
                            && b.name.as_deref() == Some(name)
                            && b.listing.is_some()
                    })
                });
                o.remove("object_ref");
                o.remove("parent_snapshot_id");
                let has_relative = o
                    .get("relative_path")
                    .and_then(Value::as_str)
                    .is_some_and(|s| !s.is_empty());
                if has_relative {
                    o.remove("display_name");
                    o.remove("name");
                } else if let Some(name) = o.remove("display_name") {
                    o.insert("name".into(), name);
                }
                if let Some(alias) = alias {
                    o.insert(
                        if is_dir { "directory" } else { "file" }.into(),
                        alias.as_str().into(),
                    );
                } else if !has_relative {
                    o.insert("notice".into(), "No usable handle for this entry.".into());
                }
                crate::result_model_ids::omit_null_fields(o, &["relative_path"]);
                crate::result_model_ids::project_file_entry_fields(item);
                if let Some(o) = item.as_object_mut() {
                    if !is_dir {
                        o.remove("is_directory");
                    }
                    if !keep_modified {
                        o.remove("modified_at");
                    }
                }
            }
            let mut directories = Vec::new();
            let mut files = Vec::new();
            for item in entries {
                let is_dir = item
                    .get("is_directory")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                if let Some(o) = item.as_object()
                    && is_dir
                    && !o.contains_key("directory")
                    && !o.contains_key("modified_at")
                    && !o.contains_key("notice")
                    && let Some(path) = o.get("relative_path").and_then(Value::as_str)
                {
                    directories.push(Value::String(path.to_owned()));
                    continue;
                }
                let mut item = item;
                if let Some(o) = item.as_object_mut() {
                    o.remove("is_directory");
                }
                if is_dir {
                    directories.push(item);
                } else {
                    files.push(item);
                }
            }
            list.insert("directories".into(), Value::Array(directories));
            list.insert("files".into(), Value::Array(files));
            crate::result_model_ids::omit_null_fields(
                list,
                &["pagination_id", "pagination_consistency", "next_cursor"],
            );
            if let Some(root) = receipts
                .and_then(|ids| ids.first())
                .filter(|id| id.starts_with('d'))
            {
                list.insert("directory".into(), root.as_str().into());
            }
            value = Value::Object(std::mem::take(list));
        } else if let Some(search) = value
            .pointer_mut("/ReadContext/FileContentSearch")
            .and_then(Value::as_object_mut)
        {
            search.remove("directory_snapshot_id");
            let mut hints = Vec::new();
            if locator.is_some_and(|l| l.literal_pipe)
                && search.get("files_matched").and_then(Value::as_u64) == Some(0)
            {
                hints.push("Use regex=true for alternatives separated by |.".to_owned());
            }
            if search.get("truncation_reason").and_then(Value::as_str) == Some("max_files")
                && let Some(n) = search.get("files_scanned").and_then(Value::as_u64)
            {
                hints.push(format!(
                    "Stopped after scanning {n} files. Narrow relative_path or file_extensions."
                ));
            }
            if !hints.is_empty() {
                search.insert("hint".into(), json!(hints.join(" ")));
            }
            crate::result_model_ids::omit_null_fields(search, &["truncation_reason"]);
            if search.get("truncated").and_then(Value::as_bool) == Some(false) {
                search.remove("truncated");
            }
            for zero_key in ["skipped_credential_files", "skipped_binary_or_large_files"] {
                if search.get(zero_key).and_then(Value::as_u64) == Some(0) {
                    search.remove(zero_key);
                }
            }
            if let Some(root) = self
                .files
                .receipts
                .get(id)
                .and_then(|ids| ids.first())
                .filter(|id| id.starts_with('d'))
            {
                search.insert("directory".into(), root.as_str().into());
            }
            value = Value::Object(std::mem::take(search));
        } else if let Some(read) = value
            .pointer_mut("/ReadContext/FileContentRead")
            .and_then(Value::as_object_mut)
        {
            read.remove("file");
            read.remove("sha256");
            if read
                .get("relative_path")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.is_empty())
            {
                read.remove("display_name");
            }
            if locator.is_some_and(|l| l.literal_pipe)
                && read
                    .get("matches")
                    .and_then(Value::as_array)
                    .is_some_and(Vec::is_empty)
            {
                read.insert(
                    "hint".into(),
                    json!("Use regex=true for alternatives separated by |."),
                );
            }
            project_text_window(read, locator.and_then(|l| l.text_read));
            if read.get("truncated").and_then(Value::as_bool) == Some(false) {
                read.remove("truncated");
            }
            crate::result_model_ids::omit_null_fields(read, &["next_start_byte", "relative_path"]);
            if let Some(alias) = self.file_alias_for_message(id, None) {
                read.insert("file".into(), alias.into());
            }
            value = Value::Object(std::mem::take(read));
        } else if value.pointer("/output/value").is_some() {
            if let Some(object) = value.as_object_mut() {
                crate::result_model_ids::omit_null_fields(object, &["message"]);
            }
            if let Some(payload) = value.pointer_mut("/output/value") {
                for path in ["", "/updated_file", "/artifact"] {
                    if let Some(body) = payload.pointer_mut(path).and_then(Value::as_object_mut) {
                        for field in [
                            "original",
                            "file",
                            "directory",
                            "destination_parent",
                            "content",
                            "original_sha256",
                            "updated_sha256",
                            "recovery",
                        ] {
                            body.remove(field);
                        }
                        crate::result_model_ids::omit_null_fields(
                            body,
                            &[
                                "updated_file",
                                "updated_size_bytes",
                                "artifact",
                                "recovery_id",
                                "message",
                            ],
                        );
                    }
                }
            }
            if let Some(alias) = self.file_alias_for_message(id, None) {
                value["file"] = alias.into();
            }
        } else if value["result_externalized"] == true
            && let Some(alias) = self.file_alias_for_message(id, None)
        {
            value["file"] = alias.into();
        } else {
            return;
        }
        message.replace_identifiers(value.to_string());
    }
}

fn project_text_window(read: &mut serde_json::Map<String, Value>, mode: Option<ReadMode>) {
    if let Some(segments) = read.get_mut("segments").and_then(Value::as_array_mut) {
        for segment in segments {
            let Some(obj) = segment.as_object_mut() else {
                continue;
            };
            if let Some(actual) = obj.remove("returned").filter(|a| !a.is_null()) {
                obj.insert(
                    "lines".into(),
                    json!([actual["start_line"], actual["end_line"]]),
                );
            }
            if obj["reason"] == "complete" {
                obj.remove("requested");
                obj.remove("reason");
            }
            if obj["next_start_byte"].is_null() {
                obj.remove("next_start_byte");
            }
        }
        for field in [
            "byte_len",
            "content_utf8",
            "start_line",
            "end_line",
            "matches",
            "next_start_byte",
        ] {
            read.remove(field);
        }
        return;
    }
    let byte_len = read.remove("byte_len").and_then(|n| n.as_u64());
    let truncated = read.get("truncated") == Some(&Value::Bool(true));
    let body = read.get("content_utf8").and_then(Value::as_str);
    let has_hits = read
        .get("matches")
        .and_then(Value::as_array)
        .is_some_and(|m| !m.is_empty());
    if has_hits || matches!(mode, Some(ReadMode::Search { .. })) {
        for field in ["content_utf8", "start_line", "end_line"] {
            read.remove(field);
        }
        if !truncated && let Some(matches) = read.get_mut("matches").and_then(Value::as_array_mut) {
            for hit in matches.iter_mut() {
                if let Some(fields) = hit.as_object_mut() {
                    fields.remove("byte_offset");
                }
            }
            if let Some(ReadMode::Search { context_lines }) = mode
                && context_lines > 0
                && matches.len() > 1
            {
                merge_context(matches, context_lines);
            }
        }
        return;
    }
    // A zero-byte file has identical native receipts for a read and a search miss.
    if body == Some("") && mode.is_none() {
        return;
    }
    let complete = !truncated
        && body.is_some_and(|text| {
            Some(text.len() as u64) == byte_len
                && read.get("start_line").and_then(Value::as_u64)
                    == Some(u64::from(!text.is_empty()))
                && read.get("end_line") == read.get("total_lines")
        });
    read.remove("matches");
    if complete {
        read.remove("start_line");
        read.remove("end_line");
    }
}

/// Merge only overlapping line ranges. Splitting on LF retains CRLF and a final empty segment.
fn merge_context(matches: &mut Vec<Value>, context: u64) {
    fn hit(item: &Value) -> Option<(u64, &str)> {
        item["line"].as_u64().zip(item["text"].as_str())
    }
    let first_line = |line: u64| line.saturating_sub(context).max(1);
    let mut groups = Vec::with_capacity(matches.len());
    let mut rest = matches.as_mut_slice();
    while let Some((first, tail)) = rest.split_first_mut() {
        let Some((line, text)) = hit(first) else {
            groups.push(first.take());
            rest = tail;
            continue;
        };
        let start = first_line(line);
        let mut hits = vec![line];
        let mut rows: Vec<_> = text.split('\n').collect();
        for next in tail.iter() {
            let Some((line, text)) = hit(next) else { break };
            if line <= *hits.last().unwrap() {
                break;
            }
            let offset = (first_line(line) - start) as usize;
            if offset >= rows.len() {
                break;
            }
            let more = text.split('\n');
            if rows[offset..]
                .iter()
                .zip(more.clone())
                .any(|(a, b)| *a != b)
            {
                break;
            }
            rows.extend(more.skip(rows.len() - offset));
            hits.push(line);
        }
        let count = hits.len();
        groups.push(if count == 1 {
            first.take()
        } else {
            json!({"start_line": start, "lines": hits, "text": rows.join("\n")})
        });
        rest = &mut tail[count - 1..];
    }
    *matches = groups;
}
