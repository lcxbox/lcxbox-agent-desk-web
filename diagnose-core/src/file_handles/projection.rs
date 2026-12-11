use super::*;

impl UiReferenceState {
    pub(crate) fn project_file_message(&self, message: &mut ChatMessage) {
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
            list.insert("entries".into(), Value::Array(entries));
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
            if read
                .get("matches")
                .and_then(Value::as_array)
                .is_some_and(Vec::is_empty)
            {
                read.remove("matches");
            }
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
