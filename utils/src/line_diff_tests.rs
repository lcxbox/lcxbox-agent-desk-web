use super::*;

const LIMIT: usize = 128 * 1024;

fn split_lines() -> usize {
    SPLIT_LINES.with(std::cell::Cell::get)
}
fn accepted_bytes() -> usize {
    ACCEPTED_BYTES.with(|max| max.replace(0))
}
fn diff(old: &str, new: &str) -> Vec<DiffHunk<'static>> {
    let (old, new): (&'static str, &'static str) = (old.to_owned().leak(), new.to_owned().leak());
    bounded_text_diff(Some(old), Some(new), 0, usize::MAX).unwrap()
}
fn render(hunks: &[DiffHunk<'_>]) -> Vec<String> {
    hunks
        .iter()
        .flat_map(|hunk| {
            hunk.lines.iter().map(|line| {
                let sign = match line.op {
                    DiffOp::Context => ' ',
                    DiffOp::Add => '+',
                    DiffOp::Remove => '-',
                };
                let ending = match line.ending {
                    LineEnding::Lf => "",
                    LineEnding::Crlf => "\\r\\n",
                    LineEnding::None => "\\ no newline",
                };
                format!("{sign}{}{ending}", line.text)
            })
        })
        .collect()
}
fn starts(hunks: &[DiffHunk<'_>]) -> Vec<(u32, u32)> {
    hunks
        .iter()
        .map(|hunk| (hunk.old_start, hunk.new_start))
        .collect()
}
/// `n` lines `{prefix}{i}`.
fn numbered(prefix: &str, n: usize) -> String {
    (0..n).map(|i| format!("{prefix}{i}\n")).collect()
}

#[test]
fn the_edit_script_matches_lines_and_replaces_regions_above_the_lcs_bound() {
    let old = ["a", "b", "c", "d"];
    let new = ["a", "x", "c", "d", "e"];
    assert_eq!(
        edit_script(&old, &new),
        vec![
            Edit::Same(0),
            Edit::Remove(1),
            Edit::Add(1),
            Edit::Same(2),
            Edit::Same(3),
            Edit::Add(4),
        ]
    );
    // 1200 x 1200 distinct-but-interleaved lines exceed MAX_LCS_CELLS: the
    // shared "c" lines are not matched inside the replaced region.
    let lines = |side: &str| -> Vec<String> {
        (0..1200)
            .map(|i| {
                if i % 2 == 0 {
                    "c".into()
                } else {
                    format!("{side}{i}")
                }
            })
            .collect()
    };
    let (old, new) = (lines("a"), lines("b"));
    let edits = edit_script(&old[1..], &new[1..]);
    let same = edits
        .iter()
        .filter(|edit| matches!(edit, Edit::Same(_)))
        .count();
    assert_eq!(same, 0);
    assert_eq!(edits.len(), 2 * 1199);
    // A small region keeps the shared lines.
    let edits = edit_script(&old[1..20], &new[1..20]);
    assert_eq!(
        edits
            .iter()
            .filter(|edit| matches!(edit, Edit::Same(_)))
            .count(),
        9
    );
}

#[test]
fn changes_are_shown_with_two_lines_of_context_and_line_numbers() {
    let old = numbered("l", 10);
    // Modification.
    let hunks = diff(&old, &old.replace("l5\n", "L5\n"));
    assert_eq!(starts(&hunks), [(4, 4)]);
    assert_eq!(render(&hunks), [" l3", " l4", "-l5", "+L5", " l6", " l7"]);
    // Insertion and deletion.
    let hunks = diff(&old, &old.replace("l5\n", "l5\nnew\n"));
    assert_eq!(starts(&hunks), [(5, 5)]);
    assert_eq!(render(&hunks), [" l4", " l5", "+new", " l6", " l7"]);
    let hunks = diff(&old, &old.replace("l5\n", ""));
    assert_eq!(render(&hunks), [" l3", " l4", "-l5", " l6", " l7"]);
    // Changes at the first and last lines.
    let hunks = diff(&old, &format!("first\n{old}"));
    assert_eq!(starts(&hunks), [(1, 1)]);
    assert_eq!(render(&hunks), ["+first", " l0", " l1"]);
    let hunks = diff(&old, &old.replace("l0\n", ""));
    assert_eq!(render(&hunks), ["-l0", " l1", " l2"]);
    let hunks = diff(&old, &format!("{old}last\n"));
    assert_eq!(starts(&hunks), [(9, 9)]);
    assert_eq!(render(&hunks), [" l8", " l9", "+last"]);
    let hunks = diff(&old, &old.replace("l9\n", ""));
    assert_eq!(render(&hunks), [" l7", " l8", "-l9"]);
    // Distant changes form separate hunks; equal texts have none.
    let hunks = diff(&old, &old.replace("l1\n", "x\n").replace("l8\n", "y\n"));
    assert_eq!(starts(&hunks), [(1, 1), (7, 7)]);
    assert!(diff(&old, &old).is_empty());
}

#[test]
fn a_missing_side_starts_at_zero() {
    let added = bounded_text_diff(None, Some("a\nb"), 0, LIMIT).unwrap();
    assert_eq!(starts(&added), [(0, 1)]);
    assert_eq!(render(&added), ["+a", "+b\\ no newline"]);
    let deleted = bounded_text_diff(Some("a\n"), None, 0, LIMIT).unwrap();
    assert_eq!(starts(&deleted), [(1, 0)]);
    assert_eq!(render(&deleted), ["-a"]);
    // An existing empty file is a side that exists.
    let emptied = bounded_text_diff(Some("a\n"), Some(""), 0, LIMIT).unwrap();
    assert_eq!(starts(&emptied), [(1, 1)]);
    assert_eq!(render(&emptied), ["-a"]);
}

#[test]
fn line_ending_changes_are_differences() {
    let hunks = diff("a", "a\n");
    assert_eq!(render(&hunks), ["-a\\ no newline", "+a"]);
    let hunks = diff("x\r\ny\r\n", "x\ny\r\n");
    assert_eq!(render(&hunks), ["-x\\r\\n", "+x", " y\\r\\n"]);
    assert_eq!(hunks[0].lines[0].ending, LineEnding::Crlf);
    assert_eq!(hunks[0].lines[1].ending, LineEnding::Lf);
    // A suffix that is not a whole line of both texts is not trimmed.
    let hunks = diff("p\nb\n", "p\nab\n");
    assert_eq!(render(&hunks), [" p", "-b", "+ab"]);
}

#[test]
fn a_change_in_the_middle_of_a_large_file_splits_only_its_region() {
    let line = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcde\n";
    let count = 16 * 1024 * 1024 / line.len() - 1;
    let old = line.repeat(count);
    let changed = count / 2;
    let new = format!(
        "{}{}\n{}",
        line.repeat(changed),
        "changed",
        line.repeat(count - changed - 1)
    );
    let start = split_lines();
    let hunks = bounded_text_diff(Some(&old), Some(&new), 0, LIMIT).unwrap();
    // One line per side plus two context lines on each side.
    assert_eq!(split_lines() - start, 6);
    let first = u32::try_from(changed - 1).unwrap();
    assert_eq!(starts(&hunks), [(first, first)]);
    assert_eq!(hunks[0].lines.len(), 6);
    assert_eq!(hunks[0].lines[2].op, DiffOp::Remove);
    assert_eq!(hunks[0].lines[3].text, "changed");
}

#[test]
fn oversized_regions_are_refused_before_splitting_lines() {
    let start = split_lines();
    // More than 64 KiB on one side.
    let wide = "w".repeat(700) + "\n";
    let old = format!("head\n{}tail\n", wide.repeat(100));
    assert_eq!(
        bounded_text_diff(Some(&old), Some("head\ntail\n"), 0, LIMIT),
        Err(TooLarge)
    );
    // More than 2048 lines on one side.
    let many = format!("head\n{}tail\n", "x\n".repeat(MAX_DIFF_MIDDLE_LINES + 1));
    assert_eq!(
        bounded_text_diff(Some("head\ntail\n"), Some(&many), 0, LIMIT),
        Err(TooLarge)
    );
    // A shared 300 KiB first line that ends differently is one changed line.
    let long = "s".repeat(300 * 1024);
    assert_eq!(
        bounded_text_diff(
            Some(&format!("{long}A")),
            Some(&format!("{long}B")),
            0,
            LIMIT
        ),
        Err(TooLarge)
    );
    assert_eq!(split_lines() - start, 0);
    // At the bounds the region is compared.
    let at_bound = format!("head\n{}tail\n", "x\n".repeat(MAX_DIFF_MIDDLE_LINES));
    assert!(bounded_text_diff(Some("head\ntail\n"), Some(&at_bound), 0, LIMIT).is_ok());
}

#[test]
fn the_encoded_output_is_bounded_without_partial_hunks() {
    // Each side is only 4 KiB, but the replacement encodes 4096 lines.
    let old = "a\n".repeat(2048);
    let new = "b\n".repeat(2048);
    accepted_bytes();
    assert_eq!(
        bounded_text_diff(Some(&old), Some(&new), 0, LIMIT),
        Err(TooLarge)
    );
    assert!(accepted_bytes() <= LIMIT);
    assert_eq!(
        bounded_text_diff(Some(&old), Some(&new), 0, usize::MAX)
            .unwrap()
            .iter()
            .map(|hunk| hunk.lines.len())
            .sum::<usize>(),
        4096
    );
    // A long unchanged context line counts, and is never buffered.
    let context = "c".repeat(4 * 1024 * 1024);
    let old = format!("{context}\nx\n");
    let new = format!("{context}\ny\n");
    accepted_bytes();
    let start = split_lines();
    assert_eq!(
        bounded_text_diff(Some(&old), Some(&new), 0, LIMIT),
        Err(TooLarge)
    );
    assert!(accepted_bytes() <= LIMIT);
    assert_eq!(split_lines() - start, 3);
}

#[test]
fn the_enclosing_value_counts_toward_the_limit() {
    let old = numbered("line ", 40);
    let new = old.replace("line 20\n", "line \"20\"\n");
    let hunks = bounded_text_diff(Some(&old), Some(&new), 0, LIMIT).unwrap();
    // The hunk list as it appears inside the enclosing JSON value.
    let hunk_bytes = serde_json::to_vec(&hunks).unwrap().len() - 2;
    let path = "dir/\"quoted\"\\".repeat(300);
    let enclosing = serde_json::to_vec(&serde_json::json!({
        "entry": 0, "root": 0, "path": path, "change": "modified",
        "result": {"kind": "hunks", "hunks": []}
    }))
    .unwrap()
    .len();
    assert!(enclosing + hunk_bytes < LIMIT);
    let limit = enclosing + hunk_bytes;
    assert!(bounded_text_diff(Some(&old), Some(&new), enclosing, limit).is_ok());
    assert_eq!(
        bounded_text_diff(Some(&old), Some(&new), enclosing + 1, limit),
        Err(TooLarge)
    );
    assert_eq!(
        bounded_text_diff(Some(&old), Some(&new), 0, hunk_bytes - 1),
        Err(TooLarge)
    );
}

#[test]
fn hunks_encode_with_the_protocol_field_names() {
    let hunks = diff("a\n", "b");
    assert_eq!(
        serde_json::to_string(&hunks[0]).unwrap(),
        r#"{"old_start":1,"new_start":1,"lines":[{"op":"remove","text":"a","ending":"lf"},{"op":"add","text":"b","ending":"none"}]}"#
    );
}
