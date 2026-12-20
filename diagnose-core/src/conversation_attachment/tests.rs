use super::*;
use read::{ReadMode, ReadPage, ReadRequest, read_page};

fn metadata(id: &str, kind: ContentKind, content: &str) -> AttachmentMetadata {
    AttachmentMetadata {
        attachment_id: id.into(),
        conversation_id: "conversation".into(),
        actor_id: "owner".into(),
        device_id: "device".into(),
        message_id: "message".into(),
        source: AttachmentSource::ToolResult {
            tool_call_id: "call".into(),
        },
        part: "body".into(),
        kind,
        media_type: "text/plain".into(),
        original_bytes: content.len() as u64,
        size_bytes: content.len() as u64,
        source_truncated: false,
        storage_truncated: false,
        created_at_unix_ms: 1,
        last_accessed_at_unix_ms: 1,
        availability: Availability::Available,
        image_source: None,
        source_envelope: None,
    }
}

fn body(page: &ReadPage) -> &str {
    page.content
        .as_ref()
        .map_or("", |content| content.text.as_str())
}

fn request() -> ReadRequest {
    ReadRequest {
        attachment_id: "a".into(),
        selection: ReadMode::Read {
            start_line: None,
            end_line: None,
        },
        limit: 100,
        max_bytes: MAX_PAGE_BYTES,
        cursor: None,
    }
}

#[test]
fn result_thresholds_do_not_mutate_json() {
    // Structured results and text bodies stay inline up to 32 KiB.
    for (size, external) in [
        (4 * 1024 + 1, false),
        (16 * 1024 + 1, false),
        (MAX_JSON_BYTES, false),
    ] {
        let content = format!("\"{}\"", "x".repeat(size - 2));
        let prepared = prepare_text(ContentKind::Json, content.clone()).unwrap();
        assert_eq!(prepared.content, content);
        assert_eq!(prepared.external, external, "{size}");
    }
    for (size, external) in [
        (16 * 1024 + 1, false),
        (32 * 1024, false),
        (32 * 1024 + 1, true),
        (33 * 1024, true),
    ] {
        let prepared = prepare_text(ContentKind::Text, "x".repeat(size)).unwrap();
        assert_eq!(prepared.external, external, "{size}");
    }
    let error = prepare_text(
        ContentKind::Json,
        format!("\"{}\"", "x".repeat(MAX_JSON_BYTES - 1)),
    )
    .unwrap_err();
    assert_eq!(error.kind, AgentErrorKind::OutputLimitExceeded);
    assert!(!error.retryable);
    assert!(prepare_text(ContentKind::Json, "{broken".into()).is_err());
}

#[test]
fn text_prefix_preserves_utf8_and_original_digest() {
    let input = "界".repeat(140_000);
    let prepared = prepare_text(ContentKind::Text, input.clone()).unwrap();
    assert!(prepared.storage_truncated);
    assert_eq!(prepared.original_bytes, input.len());
    assert!(prepared.content.len() <= MAX_TEXT_BYTES);
    assert_eq!(prepared.content.len(), 399_999);
}

#[test]
fn json_cannot_be_searched_and_tampering_is_rejected() {
    let content = "{\"name\":\"保存\"}";
    let meta = metadata("a", ContentKind::Json, content);
    let mut req = request();
    req.selection = ReadMode::Search {
        queries: vec!["保存".into()],
        ignore_case: false,
        before_context: 0,
        after_context: 0,
    };
    assert!(read_page(&meta, content.as_bytes(), &req).is_err());
    req.selection = ReadMode::Read {
        start_line: None,
        end_line: None,
    };
    assert!(read_page(&meta, b"{}", &req).is_err());
}

#[test]
fn json_page_marks_fragments_even_when_a_fragment_is_itself_valid_json() {
    let content = "[\n1234\n]";
    let meta = metadata("a", ContentKind::Json, content);
    let mut req = request();
    assert!(
        !read_page(&meta, content.as_bytes(), &req)
            .unwrap()
            .json_fragment
    );
    req.selection = ReadMode::Read {
        start_line: Some(2),
        end_line: Some(2),
    };
    let page = read_page(&meta, content.as_bytes(), &req).unwrap();
    assert!(page.json_fragment);
    assert!(!page.has_more);
    assert!(serde_json::from_str::<serde_json::Value>(body(&page)).is_ok());
}

#[test]
fn long_line_pages_reconstruct_original_without_splitting_characters() {
    let content = format!("{}\r\nend\n", "界\\\"".repeat(9000));
    let meta = metadata("a", ContentKind::Text, &content);
    let mut req = request();
    req.max_bytes = 101;
    let mut reconstructed = String::new();
    for _ in 0..1000 {
        let page = read_page(&meta, content.as_bytes(), &req).unwrap();
        assert!(page.body_bytes <= 101);
        assert!(page.body_bytes > 0);
        reconstructed.push_str(body(&page));
        req.cursor = page.cursor;
        if !page.has_more {
            break;
        }
    }
    assert_eq!(reconstructed, content);
}

#[test]
fn search_merges_context_preserves_crlf_and_binds_cursor() {
    let content = "before\r\nSAVE first\r\n保存 second\r\nafter\r\n";
    let meta = metadata("a", ContentKind::Text, content);
    let mut req = request();
    req.selection = ReadMode::Search {
        queries: vec!["save".into(), "保存".into()],
        ignore_case: true,
        before_context: 1,
        after_context: 1,
    };
    req.limit = 1;
    let page = read_page(&meta, content.as_bytes(), &req).unwrap();
    assert_eq!(
        page.lines.iter().map(|line| line.line).collect::<Vec<_>>(),
        vec![1, 2]
    );
    assert_eq!(page.queries, vec!["save", "保存"]);
    assert_eq!(page.lines[1].matched_queries, vec![0]);
    req.cursor = page.cursor;
    let next = read_page(&meta, content.as_bytes(), &req).unwrap();
    assert_eq!(
        next.lines.iter().map(|line| line.line).collect::<Vec<_>>(),
        vec![3, 4]
    );
    assert!(!next.has_more);
    req.selection = ReadMode::Search {
        queries: vec!["different".into()],
        ignore_case: false,
        before_context: 0,
        after_context: 0,
    };
    assert!(read_page(&meta, content.as_bytes(), &req).is_err());
}

#[test]
fn a_line_range_past_the_end_reports_the_stored_line_count() {
    let content = "one\r\ntwo\r\nthree";
    let meta = metadata("a", ContentKind::Text, content);
    let mut req = request();
    req.selection = ReadMode::Read {
        start_line: Some(5),
        end_line: Some(9),
    };
    let past = read_page(&meta, content.as_bytes(), &req).unwrap();
    assert!(past.content.is_none() && past.lines.is_empty());
    assert_eq!(past.total_lines, 3);
    req.selection = ReadMode::Read {
        start_line: Some(3),
        end_line: Some(9),
    };
    let last = read_page(&meta, content.as_bytes(), &req).unwrap();
    assert_eq!(last.content.as_ref().unwrap().start_line, 3);
    assert_eq!(body(&last), "three");
    assert_eq!(last.total_lines, 3);
}

#[test]
fn evicted_is_not_an_empty_search_and_no_hit_is_success() {
    let mut meta = metadata("a", ContentKind::Text, "hello");
    let mut req = request();
    req.selection = ReadMode::Search {
        queries: vec!["missing".into()],
        ignore_case: false,
        before_context: 0,
        after_context: 0,
    };
    assert!(read_page(&meta, b"hello", &req).unwrap().lines.is_empty());
    meta.availability = Availability::Evicted { at_unix_ms: 7 };
    assert!(
        read_page(&meta, b"hello", &req)
            .unwrap_err()
            .message
            .contains("evicted")
    );
}

#[test]
fn quota_uses_cross_type_lru_and_checks_batch_before_eviction() {
    let mut rows = vec![
        metadata("a", ContentKind::Text, ""),
        metadata("b", ContentKind::Image, ""),
        metadata("c", ContentKind::Json, ""),
    ];
    for row in &mut rows {
        row.size_bytes = MAX_SESSION_BYTES / 3;
    }
    rows[0].last_accessed_at_unix_ms = 100;
    rows[1].last_accessed_at_unix_ms = 3;
    rows[2].last_accessed_at_unix_ms = 2;
    assert!(eviction_candidates(&rows, 0).unwrap().is_empty());
    assert_eq!(eviction_candidates(&rows, 2).unwrap()[0].attachment_id, "c");
    assert!(eviction_candidates(&rows, MAX_SESSION_BYTES + 1).is_err());
    rows[2].availability = Availability::Deleted { at_unix_ms: 4 };
    assert!(eviction_candidates(&rows, 2).unwrap().is_empty());
    rows[1].conversation_id = "other".into();
    assert!(eviction_candidates(&rows, 1).is_err());
}

fn delivery(
    parts: Vec<batch::OutputPart>,
    time: u64,
) -> Result<batch::PreparedDelivery, AgentError> {
    batch::prepare_delivery(
        &batch::DeliveryIdentity {
            conversation_id: "conversation",
            actor_id: "owner",
            device_id: "device",
            message_id: "message",
            tool_call_id: "call",
        },
        parts,
        time,
    )
}

fn text_part(name: &str, count: usize) -> batch::OutputPart {
    batch::OutputPart {
        name: name.into(),
        content: batch::PartContent::Text("x".repeat(count)),
        source_truncated: false,
    }
}

#[test]
fn command_pressure_externalization_requires_an_extra_read_for_the_same_evidence() {
    let identity = batch::DeliveryIdentity {
        conversation_id: "conversation",
        actor_id: "owner",
        device_id: "device",
        message_id: "message",
        tool_call_id: "call",
    };
    let stdout = format!(
        "{}\nunique-diagnostic\n{}",
        "a".repeat(12000),
        "b".repeat(12000)
    );
    for threshold in [INLINE_TEXT_BYTES, 16 * 1024] {
        let prepared = batch::prepare_delivery_with_forced(
            &identity,
            vec![
                batch::OutputPart {
                    name: "stdout".into(),
                    content: batch::PartContent::Text(stdout.clone()),
                    source_truncated: false,
                },
                text_part("stderr", 128),
            ],
            &[stdout.len() > threshold, false],
            1,
        )
        .unwrap();
        assert_eq!(prepared.parts.len(), 2);
        if threshold == INLINE_TEXT_BYTES {
            assert!(prepared.attachments.is_empty());
            assert_eq!(prepared.stored_bytes, 0);
        } else {
            let [part] = prepared.attachments.as_slice() else {
                panic!("one stream only")
            };
            assert_eq!(part.metadata.part, "stdout");
            assert_eq!(part.content, stdout.as_bytes());
            let mut req = request();
            req.attachment_id = part.metadata.attachment_id.clone();
            req.selection = ReadMode::Read {
                start_line: Some(2),
                end_line: Some(2),
            };
            let page = read_page(&part.metadata, &part.content, &req).unwrap();
            assert_eq!(body(&page).trim(), "unique-diagnostic");
        }
    }
}

#[test]
fn personal_conversation_without_device_keeps_web_result_attachments() {
    let identity = batch::DeliveryIdentity {
        conversation_id: "personal-conversation",
        actor_id: "owner",
        device_id: "",
        message_id: "message",
        tool_call_id: "web-read",
    };
    let delivery =
        batch::prepare_delivery(&identity, vec![text_part("body", INLINE_TEXT_BYTES + 1)], 1)
            .unwrap();
    let [attachment] = delivery.attachments.as_slice() else {
        panic!("expected one externalized body")
    };
    assert!(attachment.metadata.device_id.is_empty());
    assert_eq!(attachment.metadata.actor_id, identity.actor_id);
    assert_eq!(
        attachment.metadata.conversation_id,
        identity.conversation_id
    );
    attachment.metadata.verify(&attachment.content).unwrap();

    let mut image = attachment.metadata.clone();
    image.kind = ContentKind::Image;
    assert_eq!(
        image.verify(&attachment.content).unwrap_err().message,
        "Attachment metadata exceeds its identity bounds"
    );
}

#[test]
fn streams_are_externalized_individually_without_envelope_recursion() {
    let small = delivery(
        vec![
            text_part("stdout", INLINE_TEXT_BYTES),
            text_part("stderr", INLINE_TEXT_BYTES),
        ],
        1,
    )
    .unwrap();
    assert!(small.attachments.is_empty());
    assert_eq!(small.parts.len(), 2);
    assert!(serde_json::to_vec(&small.parts).unwrap().len() > INLINE_TEXT_BYTES);
    let split = delivery(
        vec![
            text_part("stdout", INLINE_TEXT_BYTES + 1),
            text_part("stderr", INLINE_TEXT_BYTES),
        ],
        1,
    )
    .unwrap();
    assert_eq!(split.attachments.len(), 1);
    assert_eq!(split.attachments[0].metadata.part, "stdout");
    assert_eq!(split.stored_bytes, INLINE_TEXT_BYTES as u64 + 1);
    let reference = serde_json::to_string(&split.parts[0]).unwrap();
    assert!(!reference.contains(&"x".repeat(20)));
    assert!(!reference.contains("preview"));
}

#[test]
fn batch_rejects_late_invalid_json_or_image_without_partial_delivery() {
    let mut parts = vec![text_part("stdout", 20_000)];
    parts.push(batch::OutputPart {
        name: "body".into(),
        content: batch::PartContent::Json("{broken".into()),
        source_truncated: false,
    });
    assert!(delivery(parts, 1).is_err());
    assert!(
        delivery(
            vec![
                text_part("stdout", 20_000),
                batch::OutputPart {
                    name: "image".into(),
                    content: batch::PartContent::ImageDataUrl(
                        "data:image/png;base64,notvalid!".into()
                    ),
                    source_truncated: false,
                }
            ],
            1
        )
        .is_err()
    );
    assert!(
        delivery(
            vec![text_part("same", 20_000), text_part("same", 20_000)],
            1
        )
        .is_err()
    );
}

#[test]
fn source_declared_text_is_not_reclassified_as_json() {
    let parts = vec![batch::OutputPart {
        name: "stdout".into(),
        content: batch::PartContent::Text(format!("{{{}", "x".repeat(40_000))),
        source_truncated: true,
    }];
    let prepared = delivery(parts, 1).unwrap();
    assert_eq!(prepared.attachments[0].metadata.kind, ContentKind::Text);
    assert!(prepared.parts[0].source_truncated);
    assert!(!prepared.attachments[0].metadata.storage_truncated);
}

#[test]
fn batch_retries_preserve_access_time_and_never_resurrect_tombstones() {
    let first = delivery(vec![text_part("stdout", 36_000)], 1).unwrap();
    let retry = delivery(vec![text_part("stdout", 36_000)], 99).unwrap();
    let mut stored = first.attachments[0].metadata.clone();
    stored.last_accessed_at_unix_ms = 20;
    let plan = batch::plan_batch(std::slice::from_ref(&stored), &retry.attachments).unwrap();
    assert!(plan.insert_indices.is_empty());
    assert!(plan.evict_ids.is_empty());
    let changed = delivery(vec![text_part("stdout", 36_001)], 99).unwrap();
    assert!(batch::plan_batch(std::slice::from_ref(&stored), &changed.attachments).is_err());
    stored.availability = Availability::Evicted { at_unix_ms: 21 };
    assert!(batch::plan_batch(std::slice::from_ref(&stored), &retry.attachments).is_err());
    stored.availability = Availability::Deleted { at_unix_ms: 21 };
    assert!(batch::plan_batch(&[stored], &retry.attachments).is_err());
}

#[test]
fn batch_quota_protects_already_present_parts_from_its_own_eviction() {
    let incoming = delivery(
        vec![text_part("stdout", 36_000), text_part("stderr", 36_000)],
        1,
    )
    .unwrap();
    let protected = incoming.attachments[0].metadata.clone();
    let mut other = metadata("other", ContentKind::Text, "");
    other.size_bytes = MAX_SESSION_BYTES - 36_000;
    other.last_accessed_at_unix_ms = 100;
    let plan = batch::plan_batch(&[protected, other], &incoming.attachments).unwrap();
    assert_eq!(plan.insert_indices, vec![1]);
    assert_eq!(plan.evict_ids, vec!["other"]);
    let mut cross_subject = incoming.attachments.clone();
    cross_subject[1].metadata.actor_id = "someone_else".into();
    assert!(batch::plan_batch(&[], &cross_subject).is_err());
}

#[test]
fn goal_dependencies_are_not_lru_victims() {
    let incoming = delivery(vec![text_part("stdout", 36_000)], 1).unwrap();
    let mut checkpoint = metadata("checkpoint", ContentKind::Text, "");
    checkpoint.size_bytes = MAX_SESSION_BYTES / 2;
    checkpoint.last_accessed_at_unix_ms = 1;
    let mut other = metadata("other", ContentKind::Text, "");
    other.size_bytes = MAX_SESSION_BYTES / 2;
    other.last_accessed_at_unix_ms = 2;
    let existing = [checkpoint, other];
    let plan =
        batch::plan_batch_protecting(&existing, &incoming.attachments, &["checkpoint".into()])
            .unwrap();
    assert_eq!(plan.evict_ids, vec!["other"]);
    let capacity = batch::plan_batch_protecting(
        &existing,
        &incoming.attachments,
        &["checkpoint".into(), "other".into()],
    )
    .unwrap_err();
    assert_eq!(
        capacity.kind,
        desk_agent_protocol::AgentErrorKind::AttachmentCapacity
    );
    assert!(
        batch::plan_batch_protecting(&existing, &incoming.attachments, &["missing".into()],)
            .is_err()
    );
}

#[test]
fn a_line_range_page_fills_its_byte_budget_whatever_the_line_count() {
    // A typical source file of short lines fits one page.
    let source = "  color: #333;\n".repeat(640);
    assert!(source.len() > 9000 && source.len() < 16384);
    let meta = metadata("a", ContentKind::Text, &source);
    let mut req = request();
    req.max_bytes = 16384;
    let page = read_page(&meta, source.as_bytes(), &req).unwrap();
    assert!(!page.has_more);
    assert_eq!(body(&page), source);
    assert!(page.lines.is_empty());

    // Longer files page by bytes; short lines are never split.
    let content = "x\n".repeat(20_000);
    let meta = metadata("a", ContentKind::Text, &content);
    let pages = read_all(&meta, &content, req.clone());
    assert_eq!(
        pages.iter().map(|page| page.body_bytes).collect::<Vec<_>>(),
        vec![16384, 16384, 7232]
    );
    assert_eq!(
        pages
            .iter()
            .map(|page| page.content.as_ref().unwrap().start_line)
            .collect::<Vec<_>>(),
        vec![1, 8193, 16385]
    );
    assert_eq!(pages.iter().map(body).collect::<String>(), content);

    // Multi-byte lines keep character and line boundaries.
    let content = "界面元素\n".repeat(2000);
    let meta = metadata("a", ContentKind::Text, &content);
    let pages = read_all(&meta, &content, req);
    assert_eq!(pages.len(), 2);
    for page in &pages {
        let content = page.content.as_ref().unwrap();
        assert_eq!(content.byte_offset_in_line, 0);
        assert!(content.text.ends_with('\n'));
    }
    assert_eq!(pages[0].body_bytes, 1260 * 13);
    assert_eq!(pages.iter().map(body).collect::<String>(), content);
}

#[test]
fn many_short_search_hits_keep_metadata_bounded_and_can_be_fully_read() {
    let content = "x\n".repeat(2000);
    let meta = metadata("a", ContentKind::Text, &content);
    let mut req = request();
    req.selection = ReadMode::Search {
        queries: vec!["x".into()],
        ignore_case: false,
        before_context: 0,
        after_context: 0,
    };
    req.limit = 1000;
    let mut recovered = String::new();
    loop {
        let page = read_page(&meta, content.as_bytes(), &req).unwrap();
        assert!(!page.lines.is_empty());
        assert!(page.content.is_none());
        let encoded_body: usize = page
            .lines
            .iter()
            .map(|line| serde_json::to_vec(&line.text).unwrap().len())
            .sum();
        assert!(
            serde_json::to_vec(&page).unwrap().len() - encoded_body
                <= read::MAX_PAGE_METADATA_BYTES
        );
        for line in &page.lines {
            assert_eq!(line.matched_queries, vec![0]);
            recovered.push_str(&line.text);
        }
        req.cursor = page.cursor;
        if !page.has_more {
            break;
        }
    }
    assert_eq!(recovered, content);
}

#[test]
fn json_cursor_continues_on_the_same_view_and_expires_when_the_view_is_regenerated() {
    let content = "[\n\"alpha-1\",\n\"bravo-2\",\n\"delta-3\"\n]";
    let meta = metadata("a", ContentKind::Json, content);
    let mut req = request();
    req.max_bytes = 12;
    let first = read_page(&meta, content.as_bytes(), &req).unwrap();
    assert!(first.has_more);
    req.cursor = first.cursor;
    // Unchanged bytes, such as an owner REST read of the stored attachment.
    let second = read_page(&meta, content.as_bytes(), &req).unwrap();
    assert_ne!(
        first.content.unwrap().start_line,
        second.content.unwrap().start_line
    );
    // A model view regenerated with other aliases keeps the attachment id and size.
    let regenerated = content.replace("bravo-2", "bravo-9");
    assert_eq!(regenerated.len(), content.len());
    assert!(read_page(&meta, regenerated.as_bytes(), &req).is_err());
}

fn read_all(meta: &AttachmentMetadata, content: &str, mut req: ReadRequest) -> Vec<ReadPage> {
    let mut pages = Vec::new();
    for _ in 0..1000 {
        let page = read_page(meta, content.as_bytes(), &req).unwrap();
        req.cursor = page.cursor.clone();
        let more = page.has_more;
        pages.push(page);
        if !more {
            return pages;
        }
    }
    panic!("paging did not finish");
}

#[test]
fn a_line_that_fits_a_page_moves_to_the_next_page_whole() {
    let token = "acme_0123456789ABCDEF";
    let content = format!(
        "{}\n{token} tail\n{}\nend\n",
        "a".repeat(23),
        "b".repeat(70)
    );
    let meta = metadata("a", ContentKind::Text, &content);
    let mut req = request();
    req.max_bytes = 32;
    let pages = read_all(&meta, &content, req);
    // The first page holds only the first line; the token line follows whole.
    assert_eq!(body(&pages[0]), format!("{}\n", "a".repeat(23)));
    assert_eq!(pages[0].body_bytes, 24);
    let second = pages[1].content.as_ref().unwrap();
    assert_eq!((second.start_line, second.byte_offset_in_line), (2, 0));
    assert!(second.text.starts_with(&format!("{token} tail\nbbb")));
    // A line longer than a page is still split inside the line.
    assert!(pages.iter().any(|page| {
        let content = page.content.as_ref().unwrap();
        content.start_line == 3 && content.byte_offset_in_line > 0
    }));
    assert_eq!(pages.iter().map(body).collect::<String>(), content);
}

#[test]
fn a_search_hit_deferred_to_the_next_page_is_read_once() {
    let content = format!(
        "{}\nfind {}\nafter\nfind again\n",
        "x".repeat(20),
        "y".repeat(10)
    );
    let meta = metadata("a", ContentKind::Text, &content);
    let mut req = request();
    req.selection = ReadMode::Search {
        queries: vec!["find".into()],
        ignore_case: false,
        before_context: 1,
        after_context: 1,
    };
    req.limit = 1;
    req.max_bytes = 32;
    let pages = read_all(&meta, &content, req);
    let lines = pages
        .iter()
        .flat_map(|page| &page.lines)
        .filter(|line| line.byte_offset_in_line == 0)
        .map(|line| (line.line, line.context))
        .collect::<Vec<_>>();
    assert_eq!(lines, vec![(1, true), (2, false), (3, true), (4, false)]);
    // The hit line was not split across the first page boundary.
    assert!(
        pages
            .iter()
            .flat_map(|page| &page.lines)
            .all(|line| line.line_complete)
    );
}
