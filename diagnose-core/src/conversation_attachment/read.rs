//! Bounded reads over an already-authorized immutable model-visible attachment.
use super::{AttachmentMetadata, ContentKind, MAX_PAGE_BYTES, digest, invalid, utf8_end};
use crate::model_observability::{InputIssue, Stage, StageOutcome, tool::ToolObservation};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use desk_agent_protocol::AgentError;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

pub const MAX_PAGE_METADATA_BYTES: usize = 8 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case", deny_unknown_fields)]
pub enum ReadMode {
    Read {
        start_line: Option<usize>,
        end_line: Option<usize>,
    },
    Pattern {
        query: String,
        regex: bool,
        case_sensitive: bool,
        context_lines: usize,
    },
    Search {
        queries: Vec<String>,
        ignore_case: bool,
        before_context: usize,
        after_context: usize,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReadRequest {
    pub attachment_id: String,
    pub selection: ReadMode,
    /// Matching lines per search page; a line-range page is bounded by bytes only.
    pub limit: usize,
    pub max_bytes: usize,
    pub cursor: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReadLine {
    pub line: usize,
    pub byte_offset_in_line: usize,
    pub text: String,
    /// Zero-based indices into ReadPage::queries.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub matched_queries: Vec<usize>,
    pub context: bool,
    pub line_complete: bool,
}

/// The contiguous text of a line-range page.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReadText {
    pub start_line: usize,
    /// Non-zero when the page continues a line split by the previous page.
    pub byte_offset_in_line: usize,
    pub text: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReadPage {
    pub attachment_id: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub queries: Vec<String>,
    /// Line-range reads; absent when the range selects nothing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<ReadText>,
    /// Search hits and their context lines.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub lines: Vec<ReadLine>,
    pub body_bytes: usize,
    pub has_more: bool,
    pub cursor: Option<String>,
    /// Lines in the stored attachment, so an empty page of a line range past
    /// the end is told apart from an unreadable attachment.
    pub total_lines: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_truncated: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skipped_partial_line: Option<usize>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub omitted_context_lines: Vec<usize>,
    pub storage_truncated: bool,
    pub json_fragment: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Cursor {
    binding: String,
    index: usize,
    byte_offset: usize,
}

pub fn read_page(
    metadata: &AttachmentMetadata,
    bytes: &[u8],
    request: &ReadRequest,
) -> Result<ReadPage, AgentError> {
    read_page_observed(metadata, bytes, request, &ToolObservation::default())
}

/// Only model reads provide a handle; owner UI reads do not create model samples.
pub fn read_page_observed(
    metadata: &AttachmentMetadata,
    bytes: &[u8],
    request: &ReadRequest,
    observation: &ToolObservation,
) -> Result<ReadPage, AgentError> {
    verify_observed(metadata, bytes, observation)?;
    prepare_page(metadata, bytes, request, observation)?(request.max_bytes)
}

pub(crate) fn verify_observed(
    metadata: &AttachmentMetadata,
    bytes: &[u8],
    observation: &ToolObservation,
) -> Result<(), AgentError> {
    metadata.verify(bytes).inspect_err(|_| {
        observation.reject(Stage::Reference, InputIssue::ReferenceUnavailable);
    })
}

/// Page `bytes` that are the verified attachment or a view derived from it.
/// A derived view is bounded by the page budget, not by storage limits.
pub(crate) fn prepare_page<'a>(
    metadata: &'a AttachmentMetadata,
    bytes: &'a [u8],
    request: &'a ReadRequest,
    observation: &'a ToolObservation,
) -> Result<impl Fn(usize) -> Result<ReadPage, AgentError> + 'a, AgentError> {
    if request.attachment_id != metadata.attachment_id
        || request.max_bytes < 4
        || request.max_bytes > MAX_PAGE_BYTES
        || request.limit == 0
        || request.limit > 1000
    {
        observation.reject(Stage::Preflight, InputIssue::Semantic);
        return Err(invalid("Invalid attachment read budget or identity"));
    }
    match metadata.kind {
        ContentKind::Image => {
            observation.reject(Stage::Reference, InputIssue::ReferenceType);
            return Err(invalid("Image attachments require image reading"));
        }
        ContentKind::Json => {
            if !matches!(request.selection, ReadMode::Read { .. }) {
                observation.reject(Stage::Preflight, InputIssue::Combination);
                return Err(invalid(
                    "JSON attachments cannot be searched; narrow the source tool's query instead",
                ));
            }
        }
        ContentKind::Text => {}
    }
    let content = std::str::from_utf8(bytes).map_err(|_| invalid("Invalid attachment encoding"))?;
    // Keep terminators so concatenating a complete range reproduces its bytes.
    let lines = content.split_inclusive('\n').collect::<Vec<_>>();
    let pattern = matches!(request.selection, ReadMode::Pattern { .. });
    let skipped_partial_line = (matches!(request.selection, ReadMode::Pattern { regex: true, .. })
        && (metadata.source_truncated || metadata.storage_truncated)
        && lines.last().is_some_and(|s| !s.ends_with('\n')))
    .then_some(lines.len());
    let (selected, hits) = select_lines(&lines, &request.selection, skipped_partial_line)
        .inspect_err(|error| {
            observation.input_error(error);
        })?;
    // Both JSON projections (whose aliases may change) and redacted text views
    // (whose custom redaction rules or owner secrets may change) bind their
    // active view bytes into the cursor.
    let view = Some(digest(bytes));
    let binding = digest(
        &serde_json::to_vec(&(
            &metadata.attachment_id,
            view,
            &request.selection,
            request.limit,
        ))
        .map_err(|_| invalid("Cannot encode attachment query"))?,
    );
    let initial = match &request.cursor {
        None => Cursor {
            binding: binding.clone(),
            index: 0,
            byte_offset: 0,
        },
        Some(encoded) => {
            if encoded.len() > 1024 {
                observation.reject(Stage::Reference, InputIssue::UnknownReference);
                return Err(invalid("Invalid attachment cursor"));
            }
            let decoded = URL_SAFE_NO_PAD.decode(encoded).map_err(|_| {
                observation.reject(Stage::Reference, InputIssue::UnknownReference);
                invalid("Invalid attachment cursor")
            })?;
            let cursor: Cursor = serde_json::from_slice(&decoded).map_err(|_| {
                observation.reject(Stage::Reference, InputIssue::UnknownReference);
                invalid("Invalid attachment cursor")
            })?;
            if cursor.binding != binding || cursor.index >= selected.len() {
                observation.reject(Stage::Reference, InputIssue::ReferenceExpired);
                return Err(invalid("Attachment cursor does not match this query"));
            }
            cursor
        }
    };
    Ok(move |max_bytes: usize| {
        let mut position = initial.clone();
        let mut page = ReadPage {
            source_truncated: pattern.then_some(metadata.source_truncated),
            omitted_context_lines: vec![],
            skipped_partial_line,
            attachment_id: metadata.attachment_id.clone(),
            queries: match &request.selection {
                ReadMode::Read { .. } | ReadMode::Pattern { .. } => vec![],
                ReadMode::Search { queries, .. } => queries.clone(),
            },
            content: None,
            lines: Vec::new(),
            body_bytes: 0,
            has_more: false,
            cursor: None,
            total_lines: lines.len(),
            storage_truncated: metadata.storage_truncated,
            json_fragment: metadata.kind == ContentKind::Json,
        };
        // Reserve the cursor and outer fields independently of encoded body bytes.
        let mut metadata_bytes = serde_json::to_vec(&page)
            .map_err(|_| invalid("Cannot encode attachment page"))?
            .len()
            + 1024;
        let search = pattern || matches!(request.selection, ReadMode::Search { .. });
        let mut matched_lines = 0;
        while let Some(&line_index) = selected.get(position.index) {
            let line = lines[line_index];
            if position.byte_offset >= line.len() || !line.is_char_boundary(position.byte_offset) {
                observation.reject(Stage::Reference, InputIssue::UnknownReference);
                return Err(invalid("Invalid attachment cursor offset"));
            }
            let hit = !hits[line_index].is_empty();
            if search && matched_lines >= request.limit && hit && position.byte_offset == 0 {
                break;
            }
            // Keep room for the next matching row before spending bytes on its context.
            if pattern
                && !hit
                && position.byte_offset == 0
                && let Some(next) = selected[position.index..]
                    .iter()
                    .take(21)
                    .position(|&idx| !hits[idx].is_empty())
                && selected[position.index..=position.index + next]
                    .iter()
                    .map(|&idx| lines[idx].len())
                    .sum::<usize>()
                    > max_bytes - page.body_bytes
            {
                if page.body_bytes > 0 {
                    break;
                }
                page.omitted_context_lines.push(line_index + 1);
                metadata_bytes += 24;
                position.index += 1;
                continue;
            }
            let rest = &line[position.byte_offset..];
            // A line that fits an empty page is never split at the end of a
            // non-empty one, so a token on it reaches the model in one piece.
            if position.byte_offset == 0
                && page.body_bytes > 0
                && rest.len() <= max_bytes
                && rest.len() > max_bytes - page.body_bytes
            {
                break;
            }
            let take = utf8_end(rest, max_bytes - page.body_bytes);
            if take == 0 {
                break;
            }
            let complete = take == rest.len();
            if search {
                let row = ReadLine {
                    line: line_index + 1,
                    byte_offset_in_line: position.byte_offset,
                    text: rest[..take].into(),
                    matched_queries: if pattern {
                        Vec::new()
                    } else {
                        hits[line_index].clone()
                    },
                    context: !hit,
                    line_complete: complete,
                };
                let row_bytes = serde_json::to_vec(&row)
                    .map_err(|_| invalid("Cannot encode attachment row"))?
                    .len();
                let text_bytes = serde_json::to_vec(&row.text)
                    .map_err(|_| invalid("Cannot encode attachment text"))?
                    .len();
                let overhead = row_bytes - text_bytes + 1;
                if metadata_bytes + overhead > MAX_PAGE_METADATA_BYTES {
                    break;
                }
                metadata_bytes += overhead;
                if position.byte_offset == 0 && hit {
                    matched_lines += 1;
                }
                page.lines.push(row);
            } else {
                // A line range is contiguous, so one block carries the page.
                page.content
                    .get_or_insert_with(|| ReadText {
                        start_line: line_index + 1,
                        byte_offset_in_line: position.byte_offset,
                        text: String::new(),
                    })
                    .text
                    .push_str(&rest[..take]);
            }
            page.body_bytes += take;
            if complete {
                position.index += 1;
                position.byte_offset = 0;
            } else {
                position.byte_offset += take;
            }
            if page.body_bytes == max_bytes || page.lines.len() >= 1000 {
                break;
            }
        }
        page.has_more = position.index < selected.len();
        if page.has_more {
            page.cursor = Some(
                URL_SAFE_NO_PAD.encode(
                    serde_json::to_vec(&position)
                        .map_err(|_| invalid("Cannot encode attachment cursor"))?,
                ),
            );
        }
        page.json_fragment = metadata.kind == ContentKind::Json
            && (request.cursor.is_some() || page.body_bytes != bytes.len());
        observation.stage(Stage::Reference, StageOutcome::Passed);
        observation.stage(Stage::Preflight, StageOutcome::Passed);
        Ok(page)
    })
}

fn select_lines(
    lines: &[&str],
    selection: &ReadMode,
    skipped_partial_line: Option<usize>,
) -> Result<(Vec<usize>, Vec<Vec<usize>>), AgentError> {
    let mut selected = BTreeSet::new();
    let mut hits = vec![Vec::new(); lines.len()];
    match selection {
        ReadMode::Read {
            start_line,
            end_line,
        } => {
            let start = start_line.unwrap_or(1);
            let end = end_line.unwrap_or(lines.len());
            if start == 0 || (end_line.is_some() && end < start) {
                return Err(invalid("Invalid attachment line range"));
            }
            selected.extend(start.saturating_sub(1).min(lines.len())..end.min(lines.len()));
        }
        ReadMode::Pattern {
            query,
            regex,
            case_sensitive,
            context_lines,
        } => {
            if *context_lines > 10 || !crate::search_matcher::valid_query(query, 1024) {
                return Err(invalid("Invalid attachment query or context_lines"));
            }
            let matcher =
                crate::search_matcher::SearchMatcher::build(query, *regex, *case_sensitive)?;
            for (index, raw) in lines.iter().enumerate() {
                let row = raw
                    .strip_suffix("\r\n")
                    .or_else(|| raw.strip_suffix('\n'))
                    .unwrap_or(raw);
                if skipped_partial_line != Some(index + 1) && matcher.matches_line(row) {
                    hits[index].push(0);
                    selected.extend(
                        index.saturating_sub(*context_lines)
                            ..(index + 1 + context_lines).min(lines.len()),
                    );
                }
            }
        }
        ReadMode::Search {
            queries,
            ignore_case,
            before_context,
            after_context,
        } => {
            if queries.is_empty()
                || queries.len() > 16
                || serde_json::to_vec(queries)
                    .map_err(|_| invalid("Invalid attachment text search"))?
                    .len()
                    > 4096
                || queries.iter().any(|query| {
                    query.trim().is_empty() || query.len() > 256 || query.contains(['\r', '\n'])
                })
                || *before_context > 20
                || *after_context > 20
            {
                return Err(invalid("Invalid attachment text search"));
            }
            let needles = queries
                .iter()
                .map(|q| {
                    if *ignore_case {
                        q.to_lowercase()
                    } else {
                        q.clone()
                    }
                })
                .collect::<Vec<_>>();
            for (index, line) in lines.iter().enumerate() {
                let haystack = if *ignore_case {
                    line.to_lowercase()
                } else {
                    (*line).into()
                };
                for (query_index, needle) in needles.iter().enumerate() {
                    if haystack.contains(needle) {
                        hits[index].push(query_index);
                    }
                }
                if !hits[index].is_empty() {
                    selected.extend(
                        index.saturating_sub(*before_context)
                            ..index
                                .saturating_add(*after_context)
                                .saturating_add(1)
                                .min(lines.len()),
                    );
                }
            }
        }
    }
    Ok((selected.into_iter().collect(), hits))
}
