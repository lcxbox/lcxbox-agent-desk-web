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
    whole.finish(OutputStream::Stdout, true);
    let whole_final = whole.tail(TAIL_BYTES);

    for sizes in [&[1usize][..], &[3, 7, 2], &[16, 1, 64], &[5000]] {
        let split = ExecOutputBuffer::new(secrets());
        feed_in(&split, &bytes, sizes);
        assert_eq!(split.tail(TAIL_BYTES), whole_running, "{sizes:?}");
        split.finish(OutputStream::Stdout, true);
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
    open.finish(OutputStream::Stderr, true);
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
/// cut keeps whole lines only, so it never splits a multi-byte character.
#[test]
fn the_tail_is_bounded_and_cut_at_line_starts() {
    let buffer = ExecOutputBuffer::new(SecretValues::default());
    let line = "\u{4e2d}\u{6587}\u{65e5}\u{5fd7}0123456789\n";
    let mut written = 0u64;
    while written <= (TAIL_BYTES as u64) * 2 {
        buffer.push(OutputStream::Stdout, line.as_bytes());
        written += line.len() as u64;
    }
    let tail = buffer.tail(TAIL_BYTES);
    assert!(tail.stdout.len() <= TAIL_BYTES && tail.stdout.len() + line.len() > TAIL_BYTES);
    assert!(tail.stdout.starts_with(line));
    assert!(tail.stdout_truncated);
    assert_eq!(tail.stdout_total_bytes, written);
    assert_eq!(tail.stderr_total_bytes, 0);
    for max in [1, 2, 3, 4, 5, 100, 1001] {
        let small = buffer.tail(max);
        assert!(small.stdout.len() <= max && small.stdout.len() + line.len() > max);
        assert_eq!(small.stdout, line.repeat(max / line.len()));
        assert!(small.stdout_truncated);
        assert!(tail.stdout.ends_with(&small.stdout));
    }
}

/// A host redacts a field by its name on the same line. A cut that leaves
/// out a line's start would publish the field's value without its name, so
/// a cut tail, a snapshot or the final result alike, drops the cut line.
#[test]
fn a_cut_tail_never_keeps_a_value_without_its_field_name() {
    let buffer = ExecOutputBuffer::new(SecretValues::default());
    let value = "VALUE-0123456789abcdef";
    buffer.push(
        OutputStream::Stdout,
        format!("deploy_field={value}\nnext\n").as_bytes(),
    );
    buffer.finish(OutputStream::Stdout, true);
    let whole = buffer.tail(TAIL_BYTES).stdout;
    assert!(whole.contains(&format!("deploy_field={value}")), "{whole}");
    for max in 1..whole.len() {
        let cut = buffer.tail(max);
        assert!(cut.stdout_truncated);
        assert!(
            cut.stdout.is_empty() || whole.ends_with(&cut.stdout),
            "{max}: {:?}",
            cut.stdout
        );
        assert!(!cut.stdout.contains("VALUE"), "{max}: {:?}", cut.stdout);
    }
}

/// Reading that stops before EOF (a read error, or the drain deadline after
/// the command exited) drops the held bytes that may begin a known value;
/// EOF releases them as the command wrote them.
#[test]
fn an_interrupted_stream_drops_a_held_value_prefix() {
    let prefix = &known_value()[..10];
    for (eof, expected) in [
        (false, "line\n".to_owned()),
        (true, format!("line\n{prefix}")),
    ] {
        let buffer = ExecOutputBuffer::new(secrets());
        buffer.push(OutputStream::Stderr, format!("line\n{prefix}").as_bytes());
        buffer.finish(OutputStream::Stderr, eof);
        assert_eq!(buffer.tail(TAIL_BYTES).stderr, expected, "eof={eof}");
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
    buffer.finish(OutputStream::Stdout, true);
    assert_eq!(buffer.redaction_hits(), lines);
    let tail = buffer.tail(4096);
    let kinds = placeholder_kinds(&tail.stdout);
    assert!(!kinds.is_empty() && kinds.len() < 200, "{}", kinds.len());
    assert!(kinds.iter().all(|kind| kind == "password"));
}

/// A line or a JSON record just past the limit is omitted however its last
/// bytes and its line break are split into reads.
#[test]
fn the_length_limit_does_not_depend_on_reads() {
    let line = format!("{}\nnext\n", "x".repeat(PENDING_BYTES + 1));
    let mut record = String::from("{\"items\": [\n");
    while record.len() < PENDING_BYTES - 8 {
        record.push_str("  \"filler\",\n");
    }
    record.push_str(&format!("  \"{}\"]}}\nnext\n", "y".repeat(16)));
    // An omitted record's own line break still follows its omission.
    for (bytes, expected) in [
        (line, format!("{OMITTED_LONG_LINE}next\n")),
        (record, format!("{OMITTED_LONG_RECORD}\nnext\n")),
    ] {
        let bytes = bytes.as_bytes();
        let end = bytes.len() - "next\n".len();
        for split in end - 40..end {
            for tail in [&[1usize][..], &[2], &[64]] {
                let buffer = ExecOutputBuffer::new(SecretValues::default());
                buffer.push(OutputStream::Stdout, &bytes[..split]);
                feed_in(&buffer, &bytes[split..], tail);
                assert_eq!(
                    buffer.tail(TAIL_BYTES).stdout,
                    expected,
                    "split at {split} then reads of {tail:?}"
                );
            }
        }
    }
}

/// An omitted line still opens what a published line would: a PEM block
/// whose BEGIN ends a long log line, or a JSON record opened by one. The
/// key body and the record's field never show, however the reads split.
#[test]
fn an_omitted_line_still_opens_a_private_key_or_a_record() {
    let begin = "-----BEGIN RSA PRIVATE KEY-----";
    let key_line = format!("{}{begin}\n", "p".repeat(PENDING_BYTES + 1 - begin.len()));
    let key = format!("{key_line}{}", &private_key(3)[begin.len() + 1..]);
    let record = format!(
        "{{\"note\": \"{}\",\n\"password\":\n\"{}\"}}\n",
        "r".repeat(PENDING_BYTES),
        token()
    );
    for (opening, expected) in [
        (key, format!("{OMITTED_LONG_LINE}\nnext\n")),
        (record, format!("{OMITTED_LONG_RECORD}\nnext\n")),
    ] {
        let bytes = format!("{opening}next\n").into_bytes();
        let line_end = opening.find('\n').unwrap();
        for split in [line_end - 40, line_end - 1, line_end, line_end + 1] {
            for tail in [&[1usize][..], &[7], &[4096]] {
                let buffer = ExecOutputBuffer::new(SecretValues::default());
                buffer.push(OutputStream::Stdout, &bytes[..split]);
                feed_in(&buffer, &bytes[split..], tail);
                let text = buffer.tail(TAIL_BYTES).stdout;
                assert_clean(&text);
                assert_eq!(text, expected, "split at {split} then reads of {tail:?}");
            }
        }
    }
}
