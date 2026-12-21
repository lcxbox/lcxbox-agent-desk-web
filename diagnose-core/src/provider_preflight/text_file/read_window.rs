//! `read_text_file` windows: line ranges, byte continuation inside a long line
//! and pattern search. The window never takes part in read authorization: a
//! grant binds the file source, and paging one source counts as one use.
use super::*;
use desk_agent_protocol::computer_use::{
    DEFAULT_TEXT_READ_OUTPUT_BYTES, MAX_TEXT_READ_OUTPUT_BYTES, TextLineRange, TextReadSelection,
    TextSegmentEnd,
};

/// Window parameters of `read_text_file`, excluded from authorization binding.
pub const SELECTION_FIELDS: [&str; 10] = [
    "ranges",
    "start_line",
    "max_lines",
    "start_byte",
    "max_bytes",
    "query",
    "regex",
    "case_sensitive",
    "context_lines",
    "max_matches",
];
const MIN_MAX_BYTES: u32 = 1024;
const DEFAULT_CONTEXT_LINES: u32 = 2;
const MAX_CONTEXT_LINES: u32 = 10;
const DEFAULT_MAX_MATCHES: u32 = 50;
const MAX_MATCHES: u32 = 200;
const MAX_QUERY_BYTES: usize = 1024;

/// Only the information needed to present a verified result. Never retain the query.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReadMode {
    Body,
    Continuation,
    Search { context_lines: u64 },
}

impl ReadMode {
    pub(crate) fn from_call(call: &crate::chat::ToolCallRef) -> Option<Self> {
        if call.name != crate::tool_names::READ_TEXT_FILE {
            return None;
        }
        let input: serde_json::Value = serde_json::from_str(&call.arguments_json).ok()?;
        Some(if input["query"].is_string() {
            Self::Search {
                context_lines: input["context_lines"]
                    .as_u64()
                    .unwrap_or(u64::from(DEFAULT_CONTEXT_LINES)),
            }
        } else if input["start_byte"].as_u64().unwrap_or(0) > 0 {
            Self::Continuation
        } else {
            Self::Body
        })
    }
}

/// Schema properties added to `read_text_file`. Every default is declared so
/// omitted and explicit default values compare equal.
pub fn schema_properties() -> serde_json::Value {
    serde_json::json!({
        "ranges":{"type":"array","minItems":1,"maxItems":8,"description":"Disjoint line ranges in this file only. Share max_bytes. Omit all other selectors.","items":{"type":"object","properties":{"start_line":{"type":"integer","minimum":1},"end_line":{"type":"integer","minimum":1}},"required":["start_line","end_line"],"additionalProperties":false}},
        "start_line": {"type":"integer","minimum":1,"description":"First line (1-based) of a line window."},
        "max_lines": {"type":["integer","null"],"minimum":1,"default":null,"description":"Most lines in the window; null returns as many as fit max_bytes."},
        "start_byte": {"type":["integer","null"],"minimum":0,"maximum":MAX_TEXT_FILE_BYTES,"default":null,"description":"Continue a line longer than the output budget from the returned next_start_byte."},
        "max_bytes": {"type":"integer","minimum":MIN_MAX_BYTES,"maximum":MAX_TEXT_READ_OUTPUT_BYTES,"default":DEFAULT_TEXT_READ_OUTPUT_BYTES,"x-canonical-omit-default":true,"description":"Maximum UTF-8 bytes returned for this read window (default 16 KiB, max 32 KiB)."},
        "query": {"type":["string","null"],"minLength":1,"maxLength":MAX_QUERY_BYTES,"default":null,"description":"Single-line Rust regex (regex=false for literal text); returns matches with surrounding lines instead of content."},
        "regex":{"type":"boolean","default":true,"x-canonical-omit-default":true},
        "case_sensitive": {"type":"boolean","default":true,"description":"false uses Unicode simple case folding."},
        "context_lines": {"type":"integer","minimum":0,"maximum":MAX_CONTEXT_LINES,"default":DEFAULT_CONTEXT_LINES},
        "max_matches": {"type":"integer","minimum":1,"maximum":MAX_MATCHES,"default":DEFAULT_MAX_MATCHES}
    })
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ReadArgs {
    #[serde(default)]
    pub file_result_call_id: Option<String>,
    #[serde(default)]
    pub entry_name: Option<String>,
    #[serde(default)]
    pub directory_request_id: Option<String>,
    #[serde(default)]
    pub relative_path: Option<String>,
    #[serde(default)]
    start_line: Option<u64>,
    #[serde(default, deserialize_with = "parse_ranges")]
    ranges: Option<Vec<TextLineRange>>,
    #[serde(default)]
    max_lines: Option<u64>,
    #[serde(default)]
    start_byte: Option<u64>,
    #[serde(default)]
    max_bytes: Option<u32>,
    #[serde(default)]
    query: Option<String>,
    #[serde(default)]
    regex: Option<bool>,
    #[serde(default)]
    case_sensitive: Option<bool>,
    #[serde(default)]
    context_lines: Option<u32>,
    #[serde(default)]
    max_matches: Option<u32>,
}

fn parse_ranges<'de, D: serde::Deserializer<'de>>(
    input: D,
) -> Result<Option<Vec<TextLineRange>>, D::Error> {
    serde::Deserialize::deserialize(input).map(Some)
}

fn invalid(message: &str) -> AgentError {
    error(AgentErrorKind::InvalidInput, message, false, true)
}

impl ReadArgs {
    pub(super) fn parse(call: &ToolCall) -> Result<Self, AgentError> {
        serde_json::from_str(&call.arguments_json).map_err(|_| unavailable())
    }

    pub(super) fn requested_max_bytes(&self) -> Result<u32, AgentError> {
        let value = self.max_bytes.unwrap_or(DEFAULT_TEXT_READ_OUTPUT_BYTES);
        if !(MIN_MAX_BYTES..=MAX_TEXT_READ_OUTPUT_BYTES).contains(&value) {
            return Err(invalid(
                "max_bytes must be between 1024 and 32768. No file was read.",
            ));
        }
        Ok(value)
    }

    /// Line range, byte continuation and search are mutually exclusive.
    /// Search options at their defaults are ignored without a query.
    pub(super) fn selection(&self) -> Result<TextReadSelection, AgentError> {
        let start_line = self.start_line.unwrap_or(1);
        let lines = start_line != 1 || self.max_lines.is_some();
        let search_options = self.regex == Some(false)
            || self.case_sensitive.is_some_and(|value| !value)
            || self
                .context_lines
                .is_some_and(|value| value != DEFAULT_CONTEXT_LINES)
            || self
                .max_matches
                .is_some_and(|value| value != DEFAULT_MAX_MATCHES);
        if let Some(ranges) = &self.ranges {
            if self.start_line.is_some()
                || self.max_lines.is_some()
                || self.start_byte.is_some()
                || self.query.is_some()
                || search_options
                || !(1..=8).contains(&ranges.len())
                || ranges
                    .iter()
                    .any(|r| r.start_line == 0 || r.end_line < r.start_line)
            {
                return Err(invalid(
                    "Use ranges alone with 1 to 8 inclusive line pairs (1 <= start_line <= end_line), and one shared max_bytes.",
                ));
            }
            let mut ordered = ranges.clone();
            ordered.sort_unstable_by_key(|r| (r.start_line, r.end_line));
            let mut normalized: Vec<TextLineRange> = Vec::new();
            for range in ordered {
                if let Some(last) = normalized.last_mut()
                    && range.start_line <= last.end_line.saturating_add(1)
                {
                    last.end_line = last.end_line.max(range.end_line);
                } else {
                    normalized.push(range);
                }
            }
            return Ok(TextReadSelection::Ranges { ranges: normalized });
        }
        let modes = [lines, self.start_byte.is_some(), self.query.is_some()];
        if modes.iter().filter(|mode| **mode).count() > 1
            || (search_options && self.query.is_none())
        {
            return Err(invalid(
                "Use one read window: start_line/max_lines, start_byte, or query with its regex/case_sensitive/context_lines/max_matches options. No file was read.",
            ));
        }
        if start_line == 0
            || self.max_lines == Some(0)
            || self
                .start_byte
                .is_some_and(|byte| byte > MAX_TEXT_FILE_BYTES)
            || self.context_lines.unwrap_or(0) > MAX_CONTEXT_LINES
            || self
                .max_matches
                .is_some_and(|value| value == 0 || value > MAX_MATCHES)
            || self
                .query
                .as_ref()
                .is_some_and(|query| !crate::search_matcher::valid_query(query, MAX_QUERY_BYTES))
        {
            return Err(invalid(
                "A read window parameter is out of range. No file was read.",
            ));
        }
        Ok(if let Some(query) = &self.query {
            TextReadSelection::Search {
                query: query.clone(),
                regex: self.regex.unwrap_or(true),
                case_sensitive: self.case_sensitive.unwrap_or(true),
                context_lines: self.context_lines.unwrap_or(DEFAULT_CONTEXT_LINES),
                max_matches: self.max_matches.unwrap_or(DEFAULT_MAX_MATCHES),
            }
        } else if let Some(start_byte) = self.start_byte {
            TextReadSelection::Bytes { start_byte }
        } else if lines {
            TextReadSelection::Lines {
                start_line,
                max_lines: self.max_lines,
            }
        } else {
            TextReadSelection::Whole
        })
    }
}

/// The model still uses file aliases at the repeat guard, before native resolution.
pub(crate) fn model_selection(mut input: serde_json::Value) -> Option<TextReadSelection> {
    input
        .as_object_mut()?
        .retain(|key, _| SELECTION_FIELDS.contains(&key.as_str()));
    serde_json::from_value::<ReadArgs>(input)
        .ok()?
        .selection()
        .ok()
}

/// The window and requested byte budget a `read_text_file` call asks for.
pub fn selection_with_max_bytes(call: &ToolCall) -> Result<(TextReadSelection, u32), AgentError> {
    let args = ReadArgs::parse(call)?;
    Ok((args.selection()?, args.requested_max_bytes()?))
}

/// The window a `read_text_file` call asks for.
pub fn selection(call: &ToolCall) -> Result<TextReadSelection, AgentError> {
    ReadArgs::parse(call)?.selection()
}

/// Drop the window from a read's binding input: grants bind the source only.
pub(crate) fn strip_selection(tool: &str, value: &mut serde_json::Value) {
    if tool == crate::tool_names::READ_TEXT_FILE
        && let Some(object) = value.as_object_mut()
    {
        for field in SELECTION_FIELDS {
            object.remove(field);
        }
    }
}

fn is_sha256(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Shape of a read result as version evidence. The digest is checked here
/// only when the content is the whole file.
pub(super) fn validate_version(output: &FileContentReadOutput) -> Result<(), ()> {
    let content = output.content_utf8.len() as u64
        + output
            .segments
            .iter()
            .map(|s| s.text.len() as u64)
            .sum::<u64>();
    if !is_sha256(&output.sha256)
        || output.byte_len > MAX_TEXT_FILE_BYTES
        || content > u64::from(MAX_TEXT_READ_OUTPUT_BYTES)
        || content > output.byte_len
        || output.content_utf8.contains('\0')
        || output.segments.iter().any(|s| s.text.contains('\0'))
        || (content == output.byte_len && {
            let mut digest = Sha256::new();
            digest.update(output.content_utf8.as_bytes());
            for segment in &output.segments {
                digest.update(segment.text.as_bytes());
            }
            format!("{:x}", digest.finalize()) != output.sha256
        })
    {
        return Err(());
    }
    Ok(())
}

/// Device output for one requested window and effective byte budget.
pub(crate) fn validate_output(
    selection: &TextReadSelection,
    effective_max_bytes: u32,
    output: &FileContentReadOutput,
) -> Result<(), ()> {
    let budget = effective_max_bytes.min(MAX_TEXT_READ_OUTPUT_BYTES);
    validate_version(output)?;
    let empty = output.content_utf8.is_empty();
    let lines_ok = if empty {
        output.start_line == 0 && output.end_line == 0
    } else {
        output.start_line >= 1
            && output.start_line <= output.end_line
            && output.end_line <= output.total_lines
    };
    if (!output.segments.is_empty() && !matches!(selection, TextReadSelection::Ranges { .. }))
        || !lines_ok
        || output.content_utf8.len() > budget as usize
        || output
            .next_start_byte
            .is_some_and(|byte| !output.truncated || byte > output.byte_len)
    {
        return Err(());
    }
    match selection {
        TextReadSelection::Ranges { ranges } => {
            if !empty
                || !output.matches.is_empty()
                || output.next_start_byte.is_some()
                || output.segments.len() != ranges.len()
                || output.total_lines > output.byte_len
                || (output.total_lines == 0) != (output.byte_len == 0)
            {
                return Err(());
            }
            let mut used = 0;
            let mut truncated = false;
            for (r, s) in ranges.iter().zip(&output.segments) {
                if s.requested != *r {
                    return Err(());
                }
                let last = r.end_line.min(output.total_lines);
                let reason = if let Some(actual) = s.returned {
                    let count = s.text.split_inclusive('\n').count() as u64;
                    if count == 0
                        || actual.start_line != r.start_line
                        || actual.end_line > last
                        || actual.start_line.checked_add(count - 1) != Some(actual.end_line)
                    {
                        return Err(());
                    }
                    used += s.text.len();
                    if let Some(next) = s.next_start_byte {
                        if count != 1
                            || s.text.ends_with('\n')
                            || next >= output.byte_len
                            || next < used as u64
                            || (r.start_line == 1 && next != s.text.len() as u64)
                        {
                            return Err(());
                        }
                        TextSegmentEnd::PartialLine
                    } else {
                        if actual.end_line < output.total_lines && !s.text.ends_with('\n') {
                            return Err(());
                        }
                        if actual.end_line < last {
                            TextSegmentEnd::Budget
                        } else if last < r.end_line {
                            TextSegmentEnd::Eof
                        } else {
                            TextSegmentEnd::Complete
                        }
                    }
                } else {
                    if !s.text.is_empty() || s.next_start_byte.is_some() {
                        return Err(());
                    }
                    if r.start_line > last {
                        TextSegmentEnd::OutOfRange
                    } else {
                        TextSegmentEnd::Budget
                    }
                };
                if reason != s.reason {
                    return Err(());
                }
                truncated |= matches!(reason, TextSegmentEnd::PartialLine | TextSegmentEnd::Budget);
            }
            if used > budget as usize
                || truncated != output.truncated
                || (truncated && used == 0 && budget >= 4)
                || (!truncated
                    && ranges[0].start_line == 1
                    && ranges[0].end_line >= output.total_lines
                    && used as u64 != output.byte_len)
            {
                return Err(());
            }
        }
        TextReadSelection::Search {
            max_matches,
            query,
            regex,
            case_sensitive,
            ..
        } => {
            let eof_valid = |m: &desk_agent_protocol::computer_use::TextReadMatch| {
                let last = m.text.rsplit('\n').next().unwrap_or_default();
                *regex
                    && m.line == output.total_lines
                    && !last.is_empty()
                    && m.byte_offset == output.byte_len
                    && output.byte_len >= last.len() as u64
                    && crate::search_matcher::SearchMatcher::build(query, true, *case_sensitive)
                        .is_ok_and(|matcher| matcher.find(last) == Some(last.len()..last.len()))
            };
            let text: usize = output.matches.iter().map(|m| m.text.len()).sum();
            if !empty
                || output.matches.len() > *max_matches as usize
                || text > budget as usize
                || output.matches.iter().any(|m| {
                    m.line == 0
                        || m.line > output.total_lines
                        || (m.byte_offset >= output.byte_len && !eof_valid(m))
                })
            {
                return Err(());
            }
        }
        _ if !output.matches.is_empty() => return Err(()),
        TextReadSelection::Whole => {
            if output.byte_len <= u64::from(budget)
                && (output.truncated || output.content_utf8.len() as u64 != output.byte_len)
            {
                return Err(());
            }
        }
        TextReadSelection::Lines {
            start_line,
            max_lines,
        } => {
            if !empty
                && (output.start_line != *start_line
                    || max_lines.is_some_and(|max| output.end_line - output.start_line >= max))
            {
                return Err(());
            }
        }
        TextReadSelection::Bytes { start_byte } => {
            if *start_byte > output.byte_len {
                return Err(());
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use desk_agent_protocol::computer_use::TextReadMatch;

    fn call(args: serde_json::Value) -> ToolCall {
        let mut args = args;
        crate::model_input::fill_versions(crate::tool_names::READ_TEXT_FILE, &mut args);
        ToolCall {
            id: "read".into(),
            name: crate::tool_names::READ_TEXT_FILE.into(),
            arguments_json: args.to_string(),
        }
    }

    #[test]
    fn file_evidence_selection_normalizes_and_rejects_ambiguous_windows() {
        let range =
            |start_line, end_line| serde_json::json!({"start_line":start_line,"end_line":end_line});
        let args = serde_json::json!({"ranges":[range(5,8),range(1,4),range(2,4),range(10,11)],"regex":true});
        assert_eq!(
            model_selection(args),
            Some(TextReadSelection::Ranges {
                ranges: vec![
                    TextLineRange {
                        start_line: 1,
                        end_line: 8
                    },
                    TextLineRange {
                        start_line: 10,
                        end_line: 11
                    }
                ]
            })
        );
        for invalid in [
            serde_json::json!({"ranges":null}),
            serde_json::json!({"ranges":[]}),
            serde_json::json!({"ranges":[range(9,1)]}),
            serde_json::json!({"ranges":[range(1,2)],"start_line":1}),
            serde_json::json!({"ranges":[range(1,2)],"regex":false}),
            serde_json::json!({"ranges":[{"start_line":1,"end_line":2,"file":"f2"}]}),
        ] {
            assert!(model_selection(invalid).is_none());
        }
    }

    #[test]
    fn window_parameters_map_to_one_exclusive_selection() {
        let base = serde_json::json!({"file_result_call_id":"r"});
        assert_eq!(
            selection(&call(base.clone())).unwrap(),
            TextReadSelection::Whole
        );
        // Declared defaults are the same request as omission.
        assert_eq!(
            selection(&call(serde_json::json!({"file_result_call_id":"r","start_line":1,"case_sensitive":true,"context_lines":2,"max_matches":50}))).unwrap(),
            TextReadSelection::Whole
        );
        assert_eq!(
            selection(&call(
                serde_json::json!({"file_result_call_id":"r","start_line":40,"max_lines":20})
            ))
            .unwrap(),
            TextReadSelection::Lines {
                start_line: 40,
                max_lines: Some(20)
            }
        );
        assert_eq!(
            selection(&call(
                serde_json::json!({"file_result_call_id":"r","start_byte":65536})
            ))
            .unwrap(),
            TextReadSelection::Bytes { start_byte: 65_536 }
        );
        assert_eq!(
            selection(&call(
                serde_json::json!({"file_result_call_id":"r","query":"TODO","case_sensitive":false})
            ))
            .unwrap(),
            TextReadSelection::Search {
                query: "TODO".into(),
                regex: true,
                case_sensitive: false,
                context_lines: 2,
                max_matches: 50
            }
        );
        for conflicting in [
            serde_json::json!({"file_result_call_id":"r","regex":false}),
            serde_json::json!({"file_result_call_id":"r","query":"a\nb"}),
            serde_json::json!({"file_result_call_id":"r","start_line":3,"query":"x"}),
            serde_json::json!({"file_result_call_id":"r","start_byte":3,"max_lines":2}),
            serde_json::json!({"file_result_call_id":"r","context_lines":5}),
            serde_json::json!({"file_result_call_id":"r","query":"x","context_lines":11}),
            serde_json::json!({"file_result_call_id":"r","start_byte":MAX_TEXT_FILE_BYTES + 1}),
        ] {
            assert!(
                selection(&call(conflicting.clone())).is_err(),
                "{conflicting}"
            );
        }
    }

    #[test]
    fn window_is_not_part_of_read_binding() {
        let digest = |args: serde_json::Value| {
            crate::permission_tools::canonical_tool_permission_input_json(
                crate::tool_names::READ_TEXT_FILE,
                args,
            )
            .unwrap()
        };
        let whole = digest(serde_json::json!({"file_result_call_id":"r"}));
        assert_eq!(
            digest(serde_json::json!({"file_result_call_id":"r","start_line":9,"max_lines":5})),
            whole
        );
        assert_eq!(
            digest(serde_json::json!({"file_result_call_id":"r","query":"x"})),
            whole
        );
        assert_ne!(
            digest(serde_json::json!({"file_result_call_id":"other"})),
            whole
        );
    }

    fn output(content: &str, byte_len: u64, sha256: String) -> FileContentReadOutput {
        FileContentReadOutput {
            segments: vec![],
            file: ObjectRef {
                token: "file".into(),
                snapshot_id: "snapshot".into(),
                object_kind: ObjectKind::File,
                expires_at: "2099-01-01T00:00:00Z".into(),
            },
            relative_path: None,
            display_name: "notes.txt".into(),
            content_utf8: content.into(),
            byte_len,
            sha256,
            total_lines: 1,
            start_line: u64::from(!content.is_empty()),
            end_line: u64::from(!content.is_empty()),
            truncated: false,
            next_start_byte: None,
            matches: vec![],
        }
    }

    #[test]
    fn whole_file_digest_is_checked_only_for_a_complete_read() {
        let sha = |text: &str| format!("{:x}", Sha256::digest(text.as_bytes()));
        let complete = output("abc", 3, sha("abc"));
        assert!(validate_output(&TextReadSelection::Whole, 16_384, &complete).is_ok());
        let forged = output("abc", 3, "a".repeat(64));
        assert!(validate_version(&forged).is_err());
        // A window of a 16 MiB file carries the device digest as a version.
        let mut window = output("abc", MAX_TEXT_FILE_BYTES, "a".repeat(64));
        window.truncated = true;
        assert!(validate_output(&TextReadSelection::Whole, 16_384, &window).is_ok());
        // A small file must be returned whole when no window was asked for.
        let mut partial = output("ab", 3, "a".repeat(64));
        partial.truncated = true;
        assert!(validate_output(&TextReadSelection::Whole, 16_384, &partial).is_err());
        assert!(
            validate_output(
                &TextReadSelection::Bytes { start_byte: 1 },
                16_384,
                &partial
            )
            .is_ok()
        );
        let oversized = output(&"x".repeat(65_537), MAX_TEXT_FILE_BYTES, "a".repeat(64));
        assert!(validate_version(&oversized).is_err());
        let too_large = output("abc", MAX_TEXT_FILE_BYTES + 1, "a".repeat(64));
        assert!(validate_version(&too_large).is_err());
    }

    #[test]
    fn search_output_respects_requested_match_count_and_budget() {
        let search = TextReadSelection::Search {
            query: "x".into(),
            regex: true,
            case_sensitive: true,
            context_lines: 0,
            max_matches: 1,
        };
        let mut found = output("", 1_000, "a".repeat(64));
        found.total_lines = 10;
        found.matches = vec![TextReadMatch {
            line: 2,
            byte_offset: 5,
            text: "x".into(),
        }];
        assert!(validate_output(&search, 16_384, &found).is_ok());
        found.matches.push(TextReadMatch {
            line: 3,
            byte_offset: 9,
            text: "x".into(),
        });
        assert!(validate_output(&search, 16_384, &found).is_err());
        found.matches.truncate(1);
        found.matches[0].text = "x".repeat(65_537);
        assert!(validate_output(&search, 16_384, &found).is_err());
        let mut lines = output("abc", 1_000, "a".repeat(64));
        lines.total_lines = 10;
        lines.matches = vec![TextReadMatch {
            line: 1,
            byte_offset: 0,
            text: "a".into(),
        }];
        assert!(validate_output(&TextReadSelection::Whole, 16_384, &lines).is_err());
    }

    #[test]
    fn validate_output_enforces_effective_max_bytes_across_all_modes() {
        let sha = |text: &str| format!("{:x}", Sha256::digest(text.as_bytes()));
        let text = "a".repeat(2_000);
        let mut whole = output(&text, 2_000, sha(&text));
        assert!(validate_output(&TextReadSelection::Whole, 1_024, &whole).is_err());
        whole.truncated = true;
        whole.content_utf8 = "a".repeat(1_024);
        assert!(validate_output(&TextReadSelection::Whole, 1_024, &whole).is_ok());

        let mut lines = output(&"b".repeat(1_025), 5_000, "a".repeat(64));
        lines.start_line = 1;
        lines.end_line = 2;
        assert!(
            validate_output(
                &TextReadSelection::Lines {
                    start_line: 1,
                    max_lines: Some(2),
                },
                1_024,
                &lines
            )
            .is_err()
        );
        assert!(
            validate_output(&TextReadSelection::Bytes { start_byte: 0 }, 1_024, &lines).is_err()
        );

        let search = TextReadSelection::Search {
            query: "z".into(),
            regex: true,
            case_sensitive: true,
            context_lines: 0,
            max_matches: 10,
        };
        let mut found = output("", 5_000, "a".repeat(64));
        found.matches = vec![
            TextReadMatch {
                line: 1,
                byte_offset: 0,
                text: "z".repeat(600),
            },
            TextReadMatch {
                line: 2,
                byte_offset: 700,
                text: "z".repeat(500),
            },
        ];
        assert!(validate_output(&search, 1_024, &found).is_err());
    }
}
