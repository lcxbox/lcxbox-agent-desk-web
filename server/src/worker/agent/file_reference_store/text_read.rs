//! Bounded windows of a UTF-8 text file: whole-line ranges, continuation
//! inside a long line, and line search with context lines.
//!
//! Lines are counted by `\n`; a final line feed adds no line, and a CRLF
//! line keeps its `\r`. A window ends at a line boundary when it can; a line
//! longer than the budget is cut at a character boundary and the read reports
//! where to continue.
use desk_agent_protocol::computer_use::{
    TextLineRange, TextReadMatch, TextReadSegment, TextReadSelection, TextSegmentEnd,
};
use desk_agent_protocol::{AgentError, AgentErrorKind};
use desk_diagnose_core::search_matcher::SearchMatcher;

use super::error;

/// Most context lines a search returns around a match.
pub(super) const MAX_CONTEXT_LINES: u32 = 10;

#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct TextWindow {
    pub content: String,
    pub start_line: u64,
    pub end_line: u64,
    pub truncated: bool,
    pub next_start_byte: Option<u64>,
    pub matches: Vec<TextReadMatch>,
    pub segments: Vec<TextReadSegment>,
}

pub(super) fn total_lines(text: &str) -> u64 {
    let breaks = memchr::memchr_iter(b'\n', text.as_bytes()).count() as u64;
    breaks + u64::from(!text.is_empty() && !text.ends_with('\n'))
}

pub(super) fn select(
    text: &str,
    selection: &TextReadSelection,
    budget: usize,
) -> Result<TextWindow, AgentError> {
    match selection {
        TextReadSelection::Ranges { ranges } => select_ranges(text, ranges, budget),
        TextReadSelection::Whole => lines(text, 1, u64::MAX, budget),
        TextReadSelection::Lines {
            start_line,
            max_lines,
        } => {
            let max_lines = max_lines.unwrap_or(u64::MAX);
            if *start_line == 0 || max_lines == 0 {
                return Err(invalid("start_line and max_lines start at 1"));
            }
            let total = total_lines(text);
            if *start_line > total.max(1) {
                return Err(invalid(format!(
                    "start_line {start_line} is past the end of the file, which has {total} lines"
                )));
            }
            lines(text, *start_line, max_lines, budget)
        }
        TextReadSelection::Bytes { start_byte } => {
            let start = usize::try_from(*start_byte).unwrap_or(usize::MAX);
            if start >= text.len() || !text.is_char_boundary(start) {
                return Err(invalid(
                    "start_byte must be a next_start_byte returned by an earlier read of this file version",
                ));
            }
            let line = line_of(text, start);
            let mut window = from_offset(text, start, line, u64::MAX, budget);
            window.start_line = line;
            Ok(window)
        }
        TextReadSelection::Search {
            query,
            regex,
            case_sensitive,
            context_lines,
            max_matches,
        } => search(
            text,
            &SearchMatcher::build(query, *regex, *case_sensitive)?,
            (*context_lines).min(MAX_CONTEXT_LINES),
            *max_matches,
            budget,
        ),
    }
}

fn select_ranges(
    text: &str,
    ranges: &[TextLineRange],
    budget: usize,
) -> Result<TextWindow, AgentError> {
    if !(1..=8).contains(&ranges.len())
        || ranges
            .iter()
            .any(|r| r.start_line == 0 || r.start_line > r.end_line)
        || ranges
            .windows(2)
            .any(|p| p[0].end_line.saturating_add(1) >= p[1].start_line)
    {
        return Err(invalid("Expected ordered, disjoint line ranges"));
    }
    let mut lines = text.split_inclusive('\n');
    let mut offset = 0;
    let mut number = 1;
    let mut spans = Vec::with_capacity(ranges.len());
    for range in ranges {
        let mut start = None;
        while number <= range.end_line {
            let Some(line) = lines.next() else { break };
            if number == range.start_line {
                start = Some(offset);
            }
            number += 1;
            offset += line.len();
        }
        spans.push((start.unwrap_or(offset), offset, number - 1));
    }
    let mut remaining = budget;
    let mut shares = vec![0; spans.len()];
    let mut order: Vec<_> = (0..spans.len()).collect();
    order.sort_by_key(|&i| spans[i].1 - spans[i].0);
    for (n, i) in order.into_iter().enumerate() {
        let equal = remaining / (spans.len() - n);
        if spans[i].1 - spans[i].0 > equal {
            for (slot, (start, end, _)) in shares.iter_mut().zip(&spans) {
                if *slot == 0 && start < end {
                    *slot = equal;
                    remaining -= equal;
                }
            }
            break;
        }
        let share = spans[i].1 - spans[i].0;
        shares[i] = share;
        remaining -= share;
    }
    let mut result = TextWindow::default();
    for ((&requested, (start, end, last)), share) in ranges.iter().zip(spans).zip(shares) {
        let mut segment = TextReadSegment {
            requested,
            returned: None,
            text: String::new(),
            reason: TextSegmentEnd::OutOfRange,
            next_start_byte: None,
        };
        if start < end {
            let window = from_offset(
                &text[..end],
                start,
                requested.start_line,
                u64::MAX,
                share + remaining,
            );
            remaining = remaining + share - window.content.len();
            result.truncated |= window.truncated;
            segment.reason = if window.content.is_empty() {
                TextSegmentEnd::Budget
            } else if window.next_start_byte.is_some() {
                TextSegmentEnd::PartialLine
            } else if window.truncated {
                TextSegmentEnd::Budget
            } else if last < requested.end_line {
                TextSegmentEnd::Eof
            } else {
                TextSegmentEnd::Complete
            };
            if !window.content.is_empty() {
                segment.text = window.content;
                segment.returned = Some(TextLineRange {
                    start_line: requested.start_line,
                    end_line: window.end_line,
                });
                segment.next_start_byte = window.next_start_byte;
            }
        }
        result.segments.push(segment);
    }
    Ok(result)
}

#[test]
fn file_evidence_selection_one_budget_real_offsets_and_eof() {
    let selection = TextReadSelection::Ranges {
        ranges: [(1, 1), (3, 4), (9, 10)]
            .map(|(start_line, end_line)| TextLineRange {
                start_line,
                end_line,
            })
            .to_vec(),
    };
    let window = select("中文测试\nskip\nok", &selection, 9).unwrap();
    assert_eq!(window.segments[0].text, "中文");
    assert_eq!(window.segments[0].next_start_byte, Some(6));
    assert_eq!(window.segments[1].text, "ok");
    assert_eq!(window.segments[1].reason, TextSegmentEnd::Eof);
    assert_eq!(window.segments[2].reason, TextSegmentEnd::OutOfRange);
    assert!(window.truncated && window.content.is_empty());
    let empty = select("", &selection, 1024).unwrap();
    assert!(!empty.truncated && empty.segments.iter().all(|s| s.returned.is_none()));
}

/// Lines from `start_line`, at most `max_lines` of them.
fn lines(
    text: &str,
    start_line: u64,
    max_lines: u64,
    budget: usize,
) -> Result<TextWindow, AgentError> {
    if text.is_empty() {
        return Ok(TextWindow::default());
    }
    let offset = if start_line == 1 {
        0
    } else {
        memchr::memchr_iter(b'\n', text.as_bytes())
            .nth(usize::try_from(start_line - 2).unwrap_or(usize::MAX))
            .map(|position| position + 1)
            .ok_or_else(|| invalid("start_line is past the end of the file"))?
    };
    Ok(from_offset(text, offset, start_line, max_lines, budget))
}

/// Whole lines from `offset`, the first of which is line `line`; a first
/// line longer than the budget is cut at a character boundary.
fn from_offset(text: &str, offset: usize, line: u64, max_lines: u64, budget: usize) -> TextWindow {
    let mut window = TextWindow {
        start_line: line,
        end_line: line,
        ..TextWindow::default()
    };
    let mut cursor = offset;
    let mut taken = 0_u64;
    while cursor < text.len() && taken < max_lines {
        let end = memchr::memchr(b'\n', &text.as_bytes()[cursor..])
            .map_or(text.len(), |position| cursor + position + 1);
        let room = budget - window.content.len();
        if end - cursor > room {
            window.truncated = true;
            if taken == 0 {
                let mut cut = cursor + room;
                while !text.is_char_boundary(cut) {
                    cut -= 1;
                }
                window.content.push_str(&text[cursor..cut]);
                window.next_start_byte = Some(cut as u64);
                taken = 1;
            }
            break;
        }
        window.content.push_str(&text[cursor..end]);
        cursor = end;
        taken += 1;
    }
    window.end_line = line + taken.saturating_sub(1);
    if taken == 0 {
        window.start_line = 0;
        window.end_line = 0;
    }
    window
}

/// 1-based line of a byte offset.
fn line_of(text: &str, offset: usize) -> u64 {
    memchr::memchr_iter(b'\n', &text.as_bytes()[..offset]).count() as u64 + 1
}

/// Byte range of the line containing `offset`, without its line feed.
fn line_bounds(text: &str, offset: usize) -> (usize, usize) {
    let bytes = text.as_bytes();
    let start = memchr::memrchr(b'\n', &bytes[..offset]).map_or(0, |position| position + 1);
    let end =
        memchr::memchr(b'\n', &bytes[offset..]).map_or(text.len(), |position| offset + position);
    (start, end)
}

fn search(
    text: &str,
    matcher: &SearchMatcher,
    context_lines: u32,
    max_matches: u32,
    budget: usize,
) -> Result<TextWindow, AgentError> {
    if max_matches == 0 {
        return Err(invalid("max_matches starts at 1"));
    }
    let mut window = TextWindow::default();
    let mut room = budget;
    let mut cursor = 0;
    for (index, raw) in text.split_inclusive('\n').enumerate() {
        let base = cursor;
        cursor += raw.len();
        let row = raw
            .strip_suffix("\r\n")
            .or_else(|| raw.strip_suffix('\n'))
            .unwrap_or(raw);
        let Some(found) = matcher.find(row) else {
            continue;
        };
        if window.matches.len() == max_matches as usize || room == 0 {
            window.truncated = true;
            break;
        }
        let position = base + found.start;
        let mut start = base;
        let mut end = base + raw.trim_end_matches('\n').len();
        for _ in 0..context_lines {
            if start == 0 {
                break;
            }
            start = line_bounds(text, start - 1).0;
        }
        for _ in 0..context_lines {
            if end + 1 >= text.len() {
                break;
            }
            end = line_bounds(text, end + 1).1;
        }
        let snippet = if end - start <= room {
            &text[start..end]
        } else {
            window.truncated = true;
            if row.len() <= room {
                row
            } else if position == text.len() {
                break;
            } else {
                ""
            }
        };
        room -= snippet.len();
        window.matches.push(TextReadMatch {
            line: index as u64 + 1,
            byte_offset: position as u64,
            text: snippet.to_owned(),
        });
    }
    Ok(window)
}

fn invalid(message: impl Into<String>) -> AgentError {
    error(AgentErrorKind::InvalidInput, message, false)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(text: &str, selection: TextReadSelection, budget: usize) -> TextWindow {
        select(text, &selection, budget).unwrap()
    }

    #[test]
    fn line_counts_ignore_a_final_line_feed_and_keep_carriage_returns() {
        assert_eq!(total_lines(""), 0);
        assert_eq!(total_lines("one"), 1);
        assert_eq!(total_lines("one\n"), 1);
        assert_eq!(total_lines("one\r\ntwo"), 2);
        let window = read("one\r\ntwo", TextReadSelection::Whole, 1024);
        assert_eq!(window.content, "one\r\ntwo");
        assert_eq!((window.start_line, window.end_line), (1, 2));
    }

    #[test]
    fn line_ranges_stop_at_line_boundaries() {
        let text = (1..=10).map(|n| format!("line {n}\n")).collect::<String>();
        let window = read(
            &text,
            TextReadSelection::Lines {
                start_line: 3,
                max_lines: Some(2),
            },
            1024,
        );
        assert_eq!(window.content, "line 3\nline 4\n");
        assert_eq!(
            (window.start_line, window.end_line, window.truncated),
            (3, 4, false)
        );
        // A budget that holds two lines truncates at the line boundary.
        let window = read(&text, TextReadSelection::Whole, 15);
        assert_eq!(window.content, "line 1\nline 2\n");
        assert!(window.truncated && window.next_start_byte.is_none());
        assert_eq!(window.end_line, 2);
        assert!(
            select(
                &text,
                &TextReadSelection::Lines {
                    start_line: 11,
                    max_lines: Some(1)
                },
                1024
            )
            .is_err()
        );
    }

    #[test]
    fn a_long_line_continues_by_byte_at_a_character_boundary() {
        let text = format!("short\n{}\nafter\n", "界".repeat(100));
        let window = read(
            &text,
            TextReadSelection::Lines {
                start_line: 2,
                max_lines: Some(1),
            },
            100,
        );
        assert!(window.truncated);
        let next = window.next_start_byte.unwrap();
        assert_eq!(window.content.len(), 99);
        assert!(text.is_char_boundary(next as usize));
        let rest = read(&text, TextReadSelection::Bytes { start_byte: next }, 1024);
        assert_eq!(rest.start_line, 2);
        assert_eq!(
            format!("{}{}", window.content, rest.content),
            text["short\n".len()..]
        );
        assert!(
            select(
                &text,
                &TextReadSelection::Bytes {
                    start_byte: next + 1
                },
                1024
            )
            .is_err()
        );
    }

    #[test]
    fn search_returns_lines_with_context_and_stops_at_its_limits() {
        let text = (1..=20)
            .map(|n| format!("row {n} {}\n", if n % 5 == 0 { "Needle" } else { "hay" }))
            .collect::<String>();
        let search = |case_sensitive, max_matches, budget| {
            read(
                &text,
                TextReadSelection::Search {
                    query: "needle".into(),
                    regex: true,
                    case_sensitive,
                    context_lines: 1,
                    max_matches,
                },
                budget,
            )
        };
        assert!(search(true, 50, 4096).matches.is_empty());
        let window = search(false, 50, 4096);
        assert_eq!(
            window.matches.iter().map(|m| m.line).collect::<Vec<_>>(),
            vec![5, 10, 15, 20]
        );
        assert_eq!(window.matches[0].text, "row 4 hay\nrow 5 Needle\nrow 6 hay");
        assert_eq!(
            &text[window.matches[1].byte_offset as usize..][..6],
            "Needle"
        );
        assert!(window.content.is_empty() && !window.truncated);
        let limited = search(false, 2, 4096);
        assert_eq!(limited.matches.len(), 2);
        assert!(limited.truncated);
        let cut = search(false, 50, 20);
        assert!(cut.truncated);
        assert!(cut.matches.iter().map(|m| m.text.len()).sum::<usize>() <= 20);
    }

    #[test]
    fn search_preserves_hits_before_context_and_uses_original_offsets() {
        let select = |text, query: &str, regex, budget| {
            read(
                text,
                TextReadSelection::Search {
                    query: query.into(),
                    regex,
                    case_sensitive: false,
                    context_lines: 1,
                    max_matches: 20,
                },
                budget,
            )
        };
        let hits = select("aaa\r\n中Ky\r\nend", "kY|abc", true, 7);
        assert_eq!(hits.matches[0].byte_offset, 8);
        assert_eq!(hits.matches[0].text, "中Ky");
        assert!(hits.truncated);
        assert!(select("abc", "a|b", false, 16).matches.is_empty());
        assert_eq!(select("abc", "$", true, 3).matches[0].byte_offset, 3);
        let cut = select("abc", "$", true, 2);
        assert!(cut.truncated && cut.matches.is_empty());
        assert!(select("", "^", true, 2).matches.is_empty());
        assert_eq!(select("\n", "^", true, 2).matches.len(), 1);
    }

    #[test]
    fn a_large_file_reads_its_first_window() {
        let text = "0123456789\n".repeat(16 * 1024 * 1024 / 11);
        let window = read(&text, TextReadSelection::Whole, 64 * 1024);
        assert!(window.truncated);
        assert!(window.content.len() <= 64 * 1024);
        assert!(window.content.ends_with('\n'));
        assert_eq!(total_lines(&text), (16 * 1024 * 1024 / 11) as u64);
    }
}
