//! Output limits use wire bytes and projected objects, not input JSON bytes.

use super::*;
use crate::seam::ToolRunOutput;
use desk_agent_protocol::{
    ContextKind, OperationOutput, ReadContextOutput, capability_grant::CapabilityGrantLimits,
};
use serde::Deserialize;

#[cfg(test)]
mod tests;
mod ui_context;

pub fn descriptor_limits(capability: &CapabilityDescriptor) -> CapabilityGrantLimits {
    CapabilityGrantLimits {
        max_bytes_per_call: capability.wire.limits.max_output_bytes,
        max_items_per_call: capability.wire.limits.max_objects,
        max_calls: 1,
    }
}

fn valid_wait_report(
    params: &desk_agent_protocol::computer_use::UiInspectParams,
    report: &desk_agent_protocol::computer_use::UiWaitReport,
    limits: &CapabilityGrantLimits,
) -> bool {
    params.wait.as_ref().is_some_and(|wait| {
        // The first sample starts immediately and each further start is
        // strictly before the deadline, after a 250 ms quiet interval.
        report.samples <= wait.timeout_ms.div_ceil(250).min(9)
    }) && report.visited_nodes <= params.max_nodes.min(limits.max_items_per_call)
        && report.read_bytes <= params.max_bytes
        && u64::from(report.read_bytes) <= limits.max_bytes_per_call
}

fn valid_exact_read(
    params: &desk_agent_protocol::computer_use::UiInspectParams,
    ui: &desk_agent_protocol::computer_use::UiInspectOutput,
) -> bool {
    use desk_agent_protocol::computer_use::{ObjectKind, UiInspectScope};
    let [node] = ui.nodes.as_slice() else {
        return ui.nodes.is_empty()
            && (ui.truncated
                || params.query.as_ref().is_some_and(|q| !q.roles.is_empty())
                || params.scope == UiInspectScope::Menus);
    };
    let id = params
        .query
        .as_ref()
        .and_then(|q| q.element_id.as_deref())
        .or_else(|| {
            params
                .root
                .as_ref()
                .filter(|r| r.object_kind == ObjectKind::UiElement)
                .map(|r| r.token.as_str())
        });
    exact_node(node, id)
}

fn exact_node(
    node: &desk_agent_protocol::computer_use::UiNodeProjection,
    id: Option<&str>,
) -> bool {
    node.parent_index.is_none()
        && node.object_ref.object_kind == desk_agent_protocol::computer_use::ObjectKind::UiElement
        && node.element_id.as_deref() == Some(node.object_ref.token.as_str())
        && id.is_none_or(|id| id == node.object_ref.token)
}

fn matches_wait_target(
    params: &desk_agent_protocol::computer_use::UiInspectParams,
    node: &desk_agent_protocol::computer_use::UiNodeProjection,
) -> bool {
    use desk_agent_protocol::computer_use::UiWaitCondition;
    let Some(wait) = &params.wait else {
        return false;
    };
    match wait.condition {
        UiWaitCondition::Appeared => params.query.as_ref().is_some_and(|q| {
            crate::search_matcher::SearchMatcher::device(
                q.query.as_deref(),
                q.regex,
                q.case_sensitive,
                false,
            )
            .is_ok_and(|m| {
                m.is_some_and(|m| {
                    m.ui_fields(node.name.as_deref(), node.native_id.as_deref(), &node.role)
                })
            })
        }),
        UiWaitCondition::Enabled | UiWaitCondition::ToggleIs => {
            let Some(selected) = params
                .query
                .as_ref()
                .and_then(|query| query.element_id.as_ref())
            else {
                return false;
            };
            exact_node(node, Some(selected))
                && (if wait.condition == UiWaitCondition::Enabled {
                    node.enabled == desk_agent_protocol::computer_use::UiEnabledState::Enabled
                } else {
                    node.toggle_state == wait.desired
                })
        }
    }
}

fn effective(
    registry: &ProviderRegistry,
    call: &ToolCall,
    grant: &CapabilityGrantLimits,
) -> Result<CapabilityGrantLimits, AgentError> {
    let descriptor = descriptor_limits(
        registry
            .capability_for_tool(&call.name)
            .ok_or_else(unavailable)?,
    );
    if grant.max_bytes_per_call == 0 || grant.max_items_per_call == 0 || grant.max_calls == 0 {
        return Err(unavailable());
    }
    Ok(CapabilityGrantLimits {
        max_bytes_per_call: grant.max_bytes_per_call.min(descriptor.max_bytes_per_call),
        max_items_per_call: grant.max_items_per_call.min(descriptor.max_items_per_call),
        max_calls: grant.max_calls,
    })
}

/// UTF-8 overhead of a successful RemoteToolOutput without image or document parts.
pub const UI_REMOTE_ENVELOPE_BYTES: u32 = br#"{"outcome":{"status":"Ok","data":}}"#.len() as u32;

/// Apply after binding original references. Never drop selected roots silently.
pub fn bind(
    registry: &ProviderRegistry,
    call: &ToolCall,
    input: &mut OperationInput,
    grant: &CapabilityGrantLimits,
    ui_envelope_bytes: u32,
) -> Result<(), AgentError> {
    let limits = effective(registry, call, grant)?;
    let bytes = limits.max_bytes_per_call.min(u32::MAX as u64) as u32;
    let items = limits.max_items_per_call;
    let OperationInput::ReadContext(input) = input else {
        return Err(unavailable());
    };
    let roots = match &mut input.kind {
        ContextKind::DesktopUiInspect(p) => {
            // The device counts OperationOutput. The host also charges the success
            // envelope against the grant, but never against a smaller caller limit.
            let available = bytes
                .checked_sub(ui_envelope_bytes)
                .filter(|n| *n > 0)
                .ok_or_else(unavailable)?;
            p.max_bytes = p.max_bytes.min(available);
            p.max_nodes = p.max_nodes.min(items);
            p.retirement_candidates
                .truncate(items.saturating_sub(1) as usize);
            1 + p.retirement_candidates.len()
        }
        ContextKind::SpreadsheetLiveInspect(p)
        | ContextKind::DocumentLiveInspect(p)
        | ContextKind::PresentationLiveInspect(p) => {
            p.max_bytes = p.max_bytes.min(bytes);
            1
        }
        ContextKind::DocumentCopyInspect(p) | ContextKind::PresentationCopyInspect(p) => {
            p.max_bytes = p.max_bytes.min(bytes);
            1
        }
        ContextKind::SpreadsheetCopyInspect(p) => {
            p.max_bytes = p.max_bytes.min(bytes);
            1
        }
        ContextKind::FileMetadataInspect(p) => {
            p.max_bytes = p.max_bytes.min(bytes);
            p.max_entries = p.max_entries.min(items);
            p.roots.len()
        }
        ContextKind::FileContentRead(p) => {
            p.max_bytes = p.max_bytes.min(bytes);
            1
        }
        ContextKind::FileContentSearch(p) => {
            p.max_bytes = p.max_bytes.min(bytes);
            p.max_matches = p.max_matches.min(items);
            1
        }
        ContextKind::SpreadsheetFileInspect(p) => {
            p.max_bytes = p.max_bytes.min(bytes);
            p.max_workbooks = p.max_workbooks.min(items);
            p.files.len()
        }
        ContextKind::SpreadsheetMergePreview(p) => {
            p.max_bytes = p.max_bytes.min(bytes);
            p.files.len()
        }
        ContextKind::TerminalOutputInspect(p) => {
            p.max_bytes = p.max_bytes.min(bytes);
            p.roots.len()
        }
        ContextKind::ApplicationList(p) => {
            p.limit = p.limit.min(items);
            1
        }
        _ => 1,
    };
    if roots > items as usize {
        return Err(unavailable());
    }
    Ok(())
}

/// Validate before shared retention and again before model use. Image transport
/// bytes are conservatively counted including the data-URL/base64 overhead.
pub fn validate_output(
    registry: &ProviderRegistry,
    call: &ToolCall,
    output: &ToolRunOutput,
    grant: &CapabilityGrantLimits,
) -> Result<(), AgentError> {
    let limits = effective(registry, call, grant)?;
    let bytes = output
        .content
        .len()
        .checked_add(output.image_data_url.as_ref().map_or(0, String::len))
        .ok_or_else(unavailable)?;
    if bytes as u64 > limits.max_bytes_per_call {
        return Err(unavailable());
    }
    if matches!(
        call.name.as_str(),
        crate::web_research::WEB_FETCH_TOOL_NAME | crate::web_research::WEB_SEARCH_TOOL_NAME
    ) {
        return validate_web_output(registry, call, output, &limits);
    }
    if !requires_objects(&call.name)
        && !crate::file_model_input::is_read(&call.name)
        && !matches!(
            call.name.as_str(),
            crate::tool_names::INSPECT_DESKTOP_UI | "list_applications"
        )
    {
        return Ok(());
    }
    if output.image_data_url.is_some() {
        return Err(unavailable());
    }
    let typed: OperationOutput =
        serde_json::from_str(&output.content).map_err(|_| unavailable())?;
    let OperationOutput::ReadContext(read) = &typed else {
        return Err(unavailable());
    };
    let (_, OperationInput::ReadContext(expected)) = build_read_operation(call)? else {
        return Err(unavailable());
    };
    let items = match (expected.kind, read) {
        (ContextKind::ApplicationList(_), ReadContextOutput::ApplicationList(p)) => p.entries.len(),
        (ContextKind::DesktopUiInspect(params), ReadContextOutput::DesktopUiInspect(p)) => {
            let count = p.nodes.len()
                + p.retirements.len()
                + usize::from(p.focus_node.is_some())
                + p.context_ancestors.len();
            if count > params.max_nodes as usize
                || !ui_context::valid(&params, p)
                || (params.element_only && params.wait.is_none() && !valid_exact_read(&params, p))
                || p.nodes.iter().any(|node| {
                    (node.text_selection.is_some() || node.editable.is_some())
                        && (node.is_protected || node.focused != Some(true))
                        || node.is_protected && (node.range.is_some() || node.expansion.is_some())
                })
                || p.wait.is_some() != params.wait.is_some()
                || p.wait.as_ref().is_some_and(|report| {
                    report.status != desk_agent_protocol::computer_use::UiWaitStatus::Matched
                        || !valid_wait_report(&params, report, &limits)
                        || report.samples == 0
                        || report.visited_nodes == 0
                        || p.truncated
                        || p.nodes.len() != 1
                        || p.nodes[0].is_protected
                        || !matches_wait_target(&params, &p.nodes[0])
                })
            {
                return Err(unavailable());
            }
            if p.retirements.len() > desk_agent_protocol::computer_use::MAX_UI_RETIREMENT_CANDIDATES
                || (!p.retirements.is_empty() && params.wait.is_some())
                || bytes > params.max_bytes as usize
            {
                return Err(unavailable());
            }
            count
        }
        (
            ContextKind::DesktopUiInspect(params),
            ReadContextOutput::DesktopUiWaitUnmatched(report),
        ) if params.wait.is_some()
            && bytes <= params.max_bytes as usize
            && valid_wait_report(&params, report, &limits)
            && report.status != desk_agent_protocol::computer_use::UiWaitStatus::Matched =>
        {
            0
        }
        (ContextKind::FileMetadataInspect(_), ReadContextOutput::FileMetadataInspect(p)) => {
            p.entries.len().saturating_add(p.directory_entries.len())
        }
        (ContextKind::FileContentSearch(_), ReadContextOutput::FileContentSearch(p)) => {
            p.files.iter().map(|group| group.matches.len()).sum()
        }
        (ContextKind::SpreadsheetFileInspect(_), ReadContextOutput::SpreadsheetFileInspect(p)) => {
            p.workbooks.len()
        }
        (ContextKind::DocumentPreview(_), ReadContextOutput::DocumentPreview(p))
            if p.first_page.is_none() && p.page_count > 0 =>
        {
            1
        }
        (
            ContextKind::SpreadsheetMergePreview(_),
            ReadContextOutput::SpreadsheetMergePreview(p),
        ) => p.input_digests_sha256.len(),
        (ContextKind::TerminalOutputInspect(_), ReadContextOutput::TerminalOutputInspect(p)) => {
            p.entries.len()
        }
        (ContextKind::FileContentRead(params), ReadContextOutput::FileContentRead(read)) => {
            let effective_budget = params
                .max_bytes
                .min(u32::try_from(limits.max_bytes_per_call).unwrap_or(u32::MAX))
                .min(desk_agent_protocol::computer_use::MAX_TEXT_READ_OUTPUT_BYTES);
            if crate::provider_preflight::text_file::read_window::validate_output(
                &params.selection,
                effective_budget,
                read,
            )
            .is_err()
            {
                return Err(unavailable());
            }
            1
        }
        (ContextKind::SpreadsheetLiveInspect(_), ReadContextOutput::SpreadsheetLiveInspect(_))
        | (ContextKind::SpreadsheetCopyInspect(_), ReadContextOutput::SpreadsheetCopyInspect(_))
        | (ContextKind::DocumentCopyInspect(_), ReadContextOutput::DocumentCopyInspect(_))
        | (
            ContextKind::PresentationCopyInspect(_),
            ReadContextOutput::PresentationCopyInspect(_),
        )
        | (ContextKind::DocumentLiveInspect(_), ReadContextOutput::DocumentLiveInspect(_))
        | (
            ContextKind::PresentationLiveInspect(_),
            ReadContextOutput::PresentationLiveInspect(_),
        ) => 1,
        _ => return Err(unavailable()),
    };
    if items > limits.max_items_per_call as usize {
        return Err(unavailable());
    }
    Ok(())
}

/// Extract the verified `UiWaitStatus` from a validated `inspect_desktop_ui(wait=...)`
/// tool output before model-view projection rewrites the content.
pub fn verified_ui_wait_status(
    call: &ToolCall,
    output: &ToolRunOutput,
) -> Option<desk_agent_protocol::computer_use::UiWaitStatus> {
    if call.name != crate::tool_names::INSPECT_DESKTOP_UI || output.image_data_url.is_some() {
        return None;
    }
    let OperationOutput::ReadContext(typed) = serde_json::from_str(&output.content).ok()? else {
        return None;
    };
    let (_, OperationInput::ReadContext(expected)) = build_read_operation(call).ok()? else {
        return None;
    };
    let ContextKind::DesktopUiInspect(params) = expected.kind else {
        return None;
    };
    let wait = params.wait.as_ref()?;
    match typed {
        ReadContextOutput::DesktopUiInspect(p) => {
            let report = p.wait.as_ref()?;
            if report.status != desk_agent_protocol::computer_use::UiWaitStatus::Matched
                || report.samples > wait.timeout_ms.div_ceil(250).min(9)
                || report.visited_nodes > params.max_nodes
                || report.read_bytes > params.max_bytes
                || report.samples == 0
                || report.visited_nodes == 0
                || p.truncated
                || p.nodes.len() != 1
                || p.nodes[0].is_protected
                || !matches_wait_target(&params, &p.nodes[0])
            {
                return None;
            }
            Some(desk_agent_protocol::computer_use::UiWaitStatus::Matched)
        }
        ReadContextOutput::DesktopUiWaitUnmatched(report) => {
            if report.status == desk_agent_protocol::computer_use::UiWaitStatus::Matched
                || report.samples > wait.timeout_ms.div_ceil(250).min(9)
                || report.visited_nodes > params.max_nodes
                || report.read_bytes > params.max_bytes
            {
                return None;
            }
            Some(report.status)
        }
        _ => None,
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FetchOutput {
    schema_version: u32,
    untrusted_external_content: bool,
    requested_url: String,
    final_url: String,
    title: Option<String>,
    published_at: Option<String>,
    fetched_at: String,
    content_type: String,
    body_bytes: usize,
    sha256: String,
    // The remaining fields are part of the strict result shape; the encoded
    // result length already bounds the excerpt.
    #[allow(dead_code)]
    truncated: bool,
    /// The server's declared length, reported only.
    #[serde(default)]
    #[allow(dead_code)]
    content_length: Option<u64>,
    /// Page counts of a PDF read; absent for other media types.
    #[serde(default)]
    document: Option<FetchDocument>,
    #[allow(dead_code)]
    excerpt: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FetchDocument {
    source_pages: u32,
    converted_pages: u32,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SearchOutput {
    schema_version: u32,
    configuration_revision: u64,
    web_search_call_id: String,
    untrusted_external_content: bool,
    connector: SearchConnector,
    query_sha256: String,
    searched_at: String,
    response_sha256: String,
    response_bytes: usize,
    result_count: usize,
    results: Vec<SearchResult>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SearchConnector {
    connector_id: String,
    display_name: String,
    requires_api_key: bool,
    experimental: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SearchResult {
    title: String,
    url: String,
    snippet: String,
    published_at: Option<String>,
}

fn validate_web_output(
    registry: &ProviderRegistry,
    call: &ToolCall,
    output: &ToolRunOutput,
    limits: &CapabilityGrantLimits,
) -> Result<(), AgentError> {
    if output.image_data_url.is_some() {
        return Err(unavailable());
    }
    match call.name.as_str() {
        crate::web_research::WEB_FETCH_TOOL_NAME => {
            let expected = crate::web_research::validate_fetch_arguments(call)?;
            let value: FetchOutput =
                serde_json::from_str(&output.content).map_err(|_| unavailable())?;
            let final_url = crate::web_research::validate_public_url(&value.final_url, false)?;
            if value.schema_version != 1
                || !value.untrusted_external_content
                || value.requested_url != expected.initial_url().as_str()
                || !expected.same_approved_host(&final_url)
                || value
                    .title
                    .as_ref()
                    .is_some_and(|title| title.chars().count() > 2_000)
                || value
                    .published_at
                    .as_ref()
                    .is_some_and(|date| date.len() > 256 || date.chars().any(char::is_control))
                || value.fetched_at.len() > 64
                || !crate::web_research::READABLE_MEDIA_TYPES.contains(&value.content_type.as_str())
                || value.body_bytes > crate::web_research::max_download_bytes(&value.content_type)
                || (value.content_type == "application/pdf") != value.document.is_some()
                || value.document.as_ref().is_some_and(|document| {
                    document.converted_pages > document.source_pages
                        || document.source_pages > crate::web_research::MAX_FETCH_DOCUMENT_PAGES
                })
                || !is_sha256(&value.sha256)
                || limits.max_items_per_call < 1
            {
                return Err(unavailable());
            }
        }
        crate::web_research::WEB_SEARCH_TOOL_NAME => {
            let expected = crate::web_research::validate_search_arguments(call)?;
            let value: SearchOutput =
                serde_json::from_str(&output.content).map_err(|_| unavailable())?;
            let expected_query_sha256 =
                format!("{:x}", sha2::Sha256::digest(expected.query().as_bytes()));
            if value.schema_version != 1
                || value.web_search_call_id != call.id
                || !value.untrusted_external_content
                || crate::web_research::search_connector_metadata(&value.connector.connector_id)
                    != Some((
                        value.connector.display_name.as_str(),
                        value.connector.requires_api_key,
                    ))
                || value.connector.experimental
                || value.query_sha256 != expected_query_sha256
                || value.searched_at.len() > 64
                || !is_sha256(&value.response_sha256)
                || value.response_bytes > 256 * 1024
                || value.result_count != value.results.len()
                || value.results.len() > usize::from(expected.max_results())
                || value.results.len() > limits.max_items_per_call as usize
            {
                return Err(unavailable());
            }
            if registry.web_search_binding().is_some_and(|binding| {
                binding.connector_id != value.connector.connector_id
                    || binding.revision != value.configuration_revision
            }) {
                return Err(unavailable());
            }
            for item in value.results {
                if item.title.trim().is_empty()
                    || item.title.chars().count() > 512
                    || item.url.len() > 2_048
                    || item.snippet.chars().count() > 2_000
                    || item
                        .published_at
                        .as_ref()
                        .is_some_and(|date| date.len() > 128 || date.chars().any(char::is_control))
                    || crate::web_research::validate_public_url(&item.url, false).is_err()
                {
                    return Err(unavailable());
                }
            }
        }
        _ => return Err(unavailable()),
    }
    Ok(())
}

fn is_sha256(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}
