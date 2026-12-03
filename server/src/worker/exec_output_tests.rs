use super::*;

const REF: &str = "abcdefghijklmnop";

/// Fake credentials are assembled at runtime so the source carries no literal
/// that looks like a real one.
fn token() -> String {
    format!("tok{}", "Q7".repeat(12))
}

fn known_value() -> String {
    format!("owner-{}-value", "s3".repeat(6))
}

fn private_key(body_lines: usize) -> String {
    let mut key = String::from("-----BEGIN RSA PRIVATE KEY-----\n");
    for index in 0..body_lines {
        key.push_str(&format!("{:0>64}\n", format!("MIIK{index}")));
    }
    key.push_str("-----END RSA PRIVATE KEY-----\n");
    key
}

fn secrets() -> SecretValues {
    SecretValues([(REF.to_owned(), known_value())].into_iter().collect())
}

/// Every shape the redactor has to handle across reads.
fn sample() -> Vec<u8> {
    let mut text = String::new();
    text.push_str("server starting\n");
    text.push_str("Authorization: Bearer\n");
    text.push_str(&format!("{}\n", token()));
    text.push_str(&format!("known {} here\n", known_value()));
    text.push_str(&private_key(4));
    text.push_str("{\"password\":\n\"");
    text.push_str(&token());
    text.push_str("\"\n}\n");
    text.push_str("ready on :5173 \u{4e2d}\u{6587}\n");
    text.push_str("unfinished line");
    text.into_bytes()
}

fn assert_clean(text: &str) {
    for secret in [token(), known_value(), "MIIK0".into()] {
        assert!(!text.contains(&secret), "{secret} leaked in {text:?}");
    }
}

fn feed_in(buffer: &ExecOutputBuffer, bytes: &[u8], sizes: &[usize]) {
    let mut offset = 0;
    let mut turn = 0;
    while offset < bytes.len() {
        let size = sizes[turn % sizes.len()].min(bytes.len() - offset);
        buffer.push(OutputStream::Stdout, &bytes[offset..offset + size]);
        offset += size;
        turn += 1;
    }
}

/// The same bytes give the same snapshot and final tail however they were
/// split into reads, and no secret survives in either.
#[test]
fn chunking_never_changes_what_is_published() {
    let bytes = sample();
    let whole = ExecOutputBuffer::new(secrets());
    whole.push(OutputStream::Stdout, &bytes);
    let whole_running = whole.tail(TAIL_BYTES);
    whole.finish(OutputStream::Stdout);
    let whole_final = whole.tail(TAIL_BYTES);

    for sizes in [&[1usize][..], &[3, 7, 2], &[16, 1, 64], &[5000]] {
        let split = ExecOutputBuffer::new(secrets());
        feed_in(&split, &bytes, sizes);
        assert_eq!(split.tail(TAIL_BYTES), whole_running, "{sizes:?}");
        split.finish(OutputStream::Stdout);
        assert_eq!(split.tail(TAIL_BYTES), whole_final, "{sizes:?}");
    }

    assert_clean(&whole_running.stdout);
    assert_clean(&whole_final.stdout);
    assert!(
        !whole_running.stdout.contains("unfinished line"),
        "an unfinished line is held until it ends"
    );
    let text = &whole_final.stdout;
    assert!(text.contains("<redacted:bearer>"), "{text}");
    assert!(
        text.contains(&format!("known <secret:{REF}> here")),
        "{text}"
    );
    assert!(text.contains("<redacted:private_key>"), "{text}");
    assert!(text.contains("<redacted:password>"), "{text}");
    assert!(text.ends_with("unfinished line"), "{text}");
    assert_eq!(whole_final.stdout_total_bytes, bytes.len() as u64);
    assert!(!whole_final.stdout_truncated);
    assert!(whole.redaction_hits() >= 3);
}

/// A key longer than the context: while its BEGIN line has left the context
/// and its END line has not arrived, no body line is published.
#[test]
fn a_private_key_hides_its_body_after_begin_leaves_the_context() {
    let key = private_key((CONTEXT_BYTES + CONTEXT_SLACK) / 65 + 40);
    let (open, end) = key.split_at(key.find("-----END").unwrap());
    let buffer = ExecOutputBuffer::new(SecretValues::default());
    buffer.push(OutputStream::Stdout, b"before\n");
    buffer.push(OutputStream::Stdout, open.as_bytes());
    let running = buffer.tail(TAIL_BYTES).stdout;
    assert!(!running.contains("MIIK"), "a body line leaked: {running}");
    assert_eq!(running, "before\n<redacted:private_key>");
    buffer.push(OutputStream::Stdout, end.as_bytes());
    buffer.push(OutputStream::Stdout, b"after\n");
    assert_eq!(
        buffer.tail(TAIL_BYTES).stdout,
        "before\n<redacted:private_key>\nafter\n"
    );
}

/// A JSON field whose value is on the next line is not visible while the
/// record is open; once it closes it reads as the record redacted whole.
#[test]
fn an_open_json_record_is_held_until_it_closes() {
    let buffer = ExecOutputBuffer::new(SecretValues::default());
    buffer.push(OutputStream::Stdout, b"{\"password\":\n");
    buffer.push(
        OutputStream::Stdout,
        format!("\"{}\"\n", token()).as_bytes(),
    );
    let running = buffer.tail(TAIL_BYTES).stdout;
    assert!(!running.contains(&token()), "{running}");
    assert!(running.is_empty(), "{running}");
    buffer.push(OutputStream::Stdout, b"}\nnext\n");
    let record = format!("{{\"password\":\n\"{}\"\n}}\n", token());
    let whole = RegexRedactor::new().redact(&record).unwrap().text;
    assert_eq!(buffer.tail(TAIL_BYTES).stdout, format!("{whole}next\n"));

    // A record that never closes is omitted at the end of the stream.
    let open = ExecOutputBuffer::new(SecretValues::default());
    open.push(OutputStream::Stderr, b"[\"a\",\n\"b\"");
    open.finish(OutputStream::Stderr);
    assert_eq!(open.tail(TAIL_BYTES).stderr, OMITTED_OPEN_RECORD);
}

/// Past the pending limit a record is omitted to its end: its sensitive
/// suffix never shows, and the next line reads normally.
#[test]
fn an_oversized_record_is_omitted_until_it_ends() {
    let mut record = String::from("{\"items\": [\n");
    while record.len() <= PENDING_BYTES {
        record.push_str("  \"filler ] } with brackets in strings\",\n");
    }
    record.push_str(&format!("  \"x\"], \"password\": \"{}\"\n}}\n", token()));
    for sizes in [&[record.len() + 64][..], &[1000, 17]] {
        let buffer = ExecOutputBuffer::new(SecretValues::default());
        let mut bytes = record.clone().into_bytes();
        bytes.extend_from_slice(b"next log line\n");
        feed_in(&buffer, &bytes, sizes);
        let text = buffer.tail(TAIL_BYTES).stdout;
        assert!(!text.contains(&token()), "{text}");
        assert!(!text.contains("filler"), "{text}");
        assert_eq!(text, format!("{OMITTED_LONG_RECORD}\nnext log line\n"));
    }
}

/// A line that never ends within the limit is replaced, and reading resumes
/// after its line break.
#[test]
fn an_overlong_line_is_omitted() {
    let buffer = ExecOutputBuffer::new(SecretValues::default());
    buffer.push(OutputStream::Stdout, &vec![b'x'; PENDING_BYTES + 1]);
    buffer.push(OutputStream::Stdout, b"xxxx\nshort\n");
    assert_eq!(
        buffer.tail(TAIL_BYTES).stdout,
        format!("{OMITTED_LONG_LINE}short\n")
    );
}

/// Only the last [`TAIL_BYTES`] stay, the raw total counts everything, and a
/// cut never splits a multi-byte character.
#[test]
fn the_tail_is_bounded_and_cut_at_character_boundaries() {
    let buffer = ExecOutputBuffer::new(SecretValues::default());
    let line = "\u{4e2d}\u{6587}\u{65e5}\u{5fd7}0123456789\n";
    let mut written = 0u64;
    while written <= (TAIL_BYTES as u64) * 2 {
        buffer.push(OutputStream::Stdout, line.as_bytes());
        written += line.len() as u64;
    }
    let tail = buffer.tail(TAIL_BYTES);
    assert!(tail.stdout.len() <= TAIL_BYTES);
    assert!(tail.stdout_truncated);
    assert_eq!(tail.stdout_total_bytes, written);
    assert_eq!(tail.stderr_total_bytes, 0);
    for max in [1, 2, 3, 4, 5, 100, 1001] {
        let small = buffer.tail(max);
        assert!(small.stdout.len() <= max && small.stdout.len() + 3 >= max);
        assert!(small.stdout_truncated);
        assert!(tail.stdout.ends_with(&small.stdout));
    }
}

/// Many hits keep the labels bounded by what the tail shows while the count
/// covers the whole run.
#[test]
fn labels_stay_bounded_and_the_hit_count_is_exact() {
    let buffer = ExecOutputBuffer::new(SecretValues::default());
    let lines = 5_000;
    for index in 0..lines {
        buffer.push(
            OutputStream::Stdout,
            format!("request {index} password=hunter{index}\n").as_bytes(),
        );
    }
    buffer.finish(OutputStream::Stdout);
    assert_eq!(buffer.redaction_hits(), lines);
    let tail = buffer.tail(4096);
    let kinds = placeholder_kinds(&tail.stdout);
    assert!(!kinds.is_empty() && kinds.len() < 200, "{}", kinds.len());
    assert!(kinds.iter().all(|kind| kind == "password"));
}
