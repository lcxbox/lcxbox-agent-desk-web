use super::*;
use crate::{
    conversation_history::{
        HistoryLoadContext, HistoryPage, LOAD_CONVERSATION_HISTORY_TOOL_NAME,
        load_history_page_bounded,
    },
    model_profile::ModelUseCase,
    prompt::ResponseFormatSpec,
    seam::ModelRequest,
    ui_model_ids::project_request,
};
use sha2::{Digest, Sha256};

fn receipt(body: &str, length: usize, lines: u64, start: u64, end: u64, matches: Value) -> Value {
    json!({
        "file": ObjectRef {token:"native".into(), snapshot_id:"snap".into(), object_kind:ObjectKind::File, expires_at:"2099-01-01T00:00:00Z".into()},
        "display_name":"notes.txt", "relative_path":"notes.txt", "content_utf8":body,
        "byte_len":length, "sha256":format!("{:x}", Sha256::digest(body.as_bytes())),
        "total_lines":lines, "start_line":start, "end_line":end,
        "truncated":false, "next_start_byte":null, "matches":matches
    })
}

fn add(s: &mut PersistedAgentSession, id: &str, args: Value, read: Value) -> ChatMessage {
    let mut args = args;
    args["directory"] = json!("d1");
    args["relative_path"] = json!("notes.txt");
    observed(
        s,
        "read_text_file",
        id,
        args,
        json!({"directory_request_id":"root","relative_path":"notes.txt"}),
        json!({"ReadContext":{"FileContentRead":read}}),
    )
}

fn project(args: Value, read: Value) -> Value {
    let messages = crate::result_model_ids::tests::evidence(
        "read_text_file",
        "read",
        args,
        json!({"ReadContext":{"FileContentRead":read}}),
    );
    let request = ModelRequest::text_only(messages, ResponseFormatSpec::None);
    let projected = project_request(&request);
    assert_eq!(projected.messages, project_request(&projected).messages);
    assert!(request.messages[2].text.contains("byte_len"));
    serde_json::from_str(&projected.messages[2].text).unwrap()
}

#[test]
fn complete_and_partial_utf8_windows_have_distinct_line_metadata() {
    let body = "甲\r\n乙\n";
    let full = project(
        json!({"file":"f1"}),
        receipt(body, body.len(), 2, 1, 2, json!([])),
    );
    assert_eq!(
        full,
        json!({"relative_path":"notes.txt","total_lines":2,"content_utf8":body})
    );
    let mut cut = receipt("甲", 65540, 1, 1, 1, json!([]));
    cut["truncated"] = json!(true);
    cut["next_start_byte"] = json!(3);
    let prefix = project(json!({"file":"f1"}), cut);
    assert_eq!(prefix["next_start_byte"], 3);
    assert_eq!(prefix["truncated"], true);
    let tail = project(
        json!({"file":"f1","start_byte":65537}),
        receipt("乙", 65540, 1, 1, 1, json!([])),
    );
    assert_eq!(tail["start_line"], 1);
    assert_eq!(tail["end_line"], 1);
    assert!(tail.get("byte_len").is_none());
    let partial = project(
        json!({"file":"f1","start_line":2}),
        receipt("乙\n", body.len(), 2, 2, 2, json!([])),
    );
    assert_eq!(partial["start_line"], 2);
    assert_eq!(partial["end_line"], 2);
}

fn hit(line: u64, text: &str) -> Value {
    json!({"line":line,"byte_offset":line-1,"text":text})
}

#[test]
fn merge_preserves_exact_rows_and_all_hit_positions() {
    let search = |hits: Value| {
        project(
            json!({"file":"f1","query":"日志"}),
            receipt("", 2048, 20, 0, 0, hits),
        )
    };
    let snippet = "日志\r\n日志\r\n日志\r\n日志\r\n日志\r";
    let hits = json!([
        hit(10, snippet),
        hit(11, snippet),
        hit(12, snippet),
        hit(18, snippet)
    ]);
    let grouped = search(hits.clone());
    assert_eq!(
        grouped["matches"],
        json!([
            {"start_line":8,"lines":[10,11,12],"text":(["日志\r"; 7].join("\n"))},
            {"line":18,"text":snippet}
        ])
    );
    assert!(grouped["matches"].to_string().len() < hits.to_string().len());
    for field in ["content_utf8", "byte_len", "start_line", "end_line"] {
        assert!(grouped.get(field).is_none());
    }
    let empty = search(json!([]));
    assert_eq!(empty["matches"], json!([]));
    assert!(empty.get("content_utf8").is_none());

    for query in ["\n", "a\n"] {
        let actual = project(
            json!({"query":query,"context_lines":1}),
            receipt("", 4, 2, 0, 0, json!([hit(1, "a\na"), hit(2, "a\na\n")])),
        );
        assert_eq!(
            actual["matches"],
            json!([{"start_line":1,"lines":[1,2],"text":"a\na\n"}])
        );
    }
    let contained = search(json!([hit(1, "a\nb\nc"), hit(2, "a\nb\nc")]));
    assert_eq!(
        contained["matches"],
        json!([{"start_line":1,"lines":[1,2],"text":"a\nb\nc"}])
    );
    for hits in [
        json!([hit(1, "a\nb"), hit(2, "a\nx")]),
        json!([hit(2, "a\nb"), hit(1, "a\nb")]),
        json!([hit(3, snippet), hit(8, snippet)]),
    ] {
        assert_eq!(search(hits)["matches"].as_array().unwrap().len(), 2);
    }
    let mut cut = receipt("", 100000, 5, 0, 0, json!([hit(1, "x\nx"), hit(2, "x\nx")]));
    cut["truncated"] = json!(true);
    let truncated = project(json!({"query":"x","max_matches":2}), cut.clone());
    assert_eq!(truncated["matches"], cut["matches"]);
    assert_eq!(truncated["truncated"], true);
}

#[test]
fn dense_search_compacts_the_same_windows_without_losing_hits() {
    let rows: Vec<_> = (1..=64)
        .map(|n| {
            format!(
                "row {n:02} - {}",
                if (10..=59).contains(&n) {
                    "match"
                } else {
                    "other"
                }
            )
        })
        .collect();
    let hits: Vec<_> = (10..=59)
        .map(|line| {
            let text = rows[line - 3..line + 2].join("\n");
            json!({"line":line,"text":text,"byte_offset":(line-1)*15+9})
        })
        .collect();
    let raw = receipt("", rows.join("\n").len(), 64, 0, 0, json!(hits));
    let mut unknown = crate::result_model_ids::tests::evidence(
        "read_text_file",
        "read",
        json!({}),
        json!({"ReadContext":{"FileContentRead":raw}}),
    )
    .pop()
    .unwrap();
    crate::ui_model_ids::project_result_view(&mut unknown, None, None);
    let ungrouped: Value = serde_json::from_str(&unknown.text).unwrap();
    let dense = project(json!({"file":"f1","query":"match"}), raw);
    assert_eq!(ungrouped["matches"].as_array().unwrap().len(), 50);
    assert_eq!(
        dense["matches"],
        json!([{"start_line":8,"lines":(10..=59).collect::<Vec<_>>(),"text":rows[7..61].join("\n")}])
    );
    let before = ungrouped["matches"].to_string().len();
    let after = dense["matches"].to_string().len();
    assert!(after < before);
    println!("Dense search JSON bytes: {before} -> {after}");
}

#[test]
fn replay_and_numbered_approval_evidence_use_each_original_window() {
    let mut s = session();
    crate::file_model_input::tests::approve_directory(&mut s, "root");
    let empty = receipt("", 0, 0, 0, 0, json!([]));
    let body = add(&mut s, "body", json!({"query":null}), empty.clone());
    let miss = add(&mut s, "miss", json!({"query":"x"}), empty);
    let dense = add(
        &mut s,
        "dense",
        json!({"query":"x","context_lines":1}),
        receipt("", 3, 2, 0, 0, json!([hit(1, "x\nx"), hit(2, "x\nx")])),
    );
    let isolated = add(
        &mut s,
        "isolated",
        json!({"query":"x","context_lines":0}),
        receipt("", 3, 2, 0, 0, json!([hit(1, "x"), hit(2, "x")])),
    );
    let restored =
        PersistedAgentSession::decode_json(&s.encode_json_for_storage().unwrap()).unwrap();
    let mut request =
        ModelRequest::text_only(restored.conversation.clone(), ResponseFormatSpec::None);
    request.ui_references = Some(restored.ui_references.clone());
    let wire = project_request(&request);
    let result = |m: &ChatMessage| -> Value {
        serde_json::from_str(
            &wire
                .messages
                .iter()
                .find(|v| v.message_id == m.message_id)
                .unwrap()
                .text,
        )
        .unwrap()
    };
    assert_eq!(result(&body)["content_utf8"], "");
    assert!(result(&body).get("matches").is_none());
    assert_eq!(result(&miss)["matches"], json!([]));
    assert!(result(&miss).get("content_utf8").is_none());
    assert_eq!(
        result(&dense)["matches"],
        json!([{"start_line":1,"lines":[1,2],"text":"x\nx"}])
    );
    assert_eq!(
        result(&isolated)["matches"],
        json!([{"line":1,"text":"x"},{"line":2,"text":"x"}])
    );
    assert_eq!(result(&dense)["file"], "f1");
    let mut unknown = miss.clone();
    crate::ui_model_ids::project_result_view(&mut unknown, None, None);
    let raw: Value = serde_json::from_str(&unknown.text).unwrap();
    assert_eq!(raw["matches"], json!([]));
    assert_eq!(raw["content_utf8"], "");

    let history = load_history_page_bounded(
        &ToolCall {
            id: "history".into(),
            name: LOAD_CONVERSATION_HISTORY_TOOL_NAME.into(),
            arguments_json: r#"{"include_tool_results":true}"#.into(),
        },
        &restored.conversation,
        None,
        Some(&isolated.message_id),
        &HistoryLoadContext {
            call_id: "history",
            ui_references: Some(&restored.ui_references),
            result_locators: &request.result_locators,
            ..Default::default()
        },
        1,
    )
    .unwrap();
    let page: HistoryPage = serde_json::from_str(&history.content).unwrap();
    assert!(
        page.messages
            .iter()
            .any(|m| serde_json::from_str::<Value>(&m.text).ok() == Some(result(&dense)))
    );

    let sources = [&isolated, &miss, &dense, &body];
    let pairs: Vec<_> = sources
        .iter()
        .enumerate()
        .map(|(i, m)| {
            (
                crate::approval_review::evidence_number(i),
                m.message_id.clone(),
            )
        })
        .collect();
    let evidence: Vec<_> = sources
        .iter()
        .zip(&pairs)
        .map(|(m, (id, _))| json!({"event_id":id,"trust":"untrusted_content","text":m.text}))
        .collect();
    let candidate = json!({"tool_name":"exec_command","context":{"evidence":evidence}});
    let message = ChatMessage::text(
        "review",
        ChatRole::System,
        format!("<candidate_json>{candidate}</candidate_json>"),
    );
    let mut review = ModelRequest::text_only(vec![message], ResponseFormatSpec::None);
    review.use_case = ModelUseCase::Approval;
    crate::approval_egress::bind_review_sources(
        &mut review,
        &restored.ui_references,
        &request.result_locators,
        &pairs,
    );
    let output = project_request(&review);
    let text = &output.messages[0].text;
    let candidate: Value = serde_json::from_str(
        text.strip_prefix("<candidate_json>")
            .unwrap()
            .strip_suffix("</candidate_json>")
            .unwrap(),
    )
    .unwrap();
    for (i, m) in sources.iter().enumerate() {
        let item: Value = serde_json::from_str(
            candidate["context"]["evidence"][i]["text"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(item, result(m));
    }
}
