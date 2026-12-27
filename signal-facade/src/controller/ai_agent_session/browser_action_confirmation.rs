//! Owner-visible lightweight browser action confirmation. This projection grants no authority.
use desk_agent_protocol::browser_control::{
    BrowserAction, BrowserElementRef, BrowserOrigin, BrowserOriginKind,
};
use desk_diagnose_core::{ai_agent, chat::ToolCall, dynamic_run::GrantRequestItem};
use serde::Serialize;
use utoipa::ToSchema;

const MAX_CONFIRMATION_ELEMENTS: usize = 8;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct BrowserActionConfirmationElementDto {
    pub role: String,
    pub accessible_name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct BrowserActionConfirmationDto {
    pub origin: String,
    pub action: String,
    pub target_url: Option<String>,
    pub elements: Vec<BrowserActionConfirmationElementDto>,
    pub omitted_element_count: u32,
    pub file_name: Option<String>,
    pub file_size_bytes: Option<u64>,
}

fn format_origin(origin: &BrowserOrigin) -> String {
    let scheme = match origin.kind {
        BrowserOriginKind::Https => "https",
        BrowserOriginKind::Http | BrowserOriginKind::HttpLoopback => "http",
    };
    let host = if origin.host_ascii.contains(':') {
        format!("[{}]", origin.host_ascii)
    } else {
        origin.host_ascii.clone()
    };
    let is_default_port = matches!(
        (origin.kind, origin.port),
        (BrowserOriginKind::Https, 443)
            | (
                BrowserOriginKind::Http | BrowserOriginKind::HttpLoopback,
                80
            )
    );
    if is_default_port {
        format!("{scheme}://{host}")
    } else {
        format!("{scheme}://{host}:{port}", port = origin.port)
    }
}

fn project_element(element: &BrowserElementRef) -> BrowserActionConfirmationElementDto {
    let role = serde_json::to_value(element.role)
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_else(|| "generic".into());
    BrowserActionConfirmationElementDto {
        role,
        accessible_name: element.accessible_name.clone(),
    }
}

fn project_elements<'a>(
    elements: impl IntoIterator<Item = &'a BrowserElementRef>,
) -> (Vec<BrowserActionConfirmationElementDto>, u32) {
    let mut projected = Vec::new();
    let mut omitted = 0u32;
    for element in elements {
        if projected.len() < MAX_CONFIRMATION_ELEMENTS {
            projected.push(project_element(element));
        } else {
            omitted = omitted.saturating_add(1);
        }
    }
    (projected, omitted)
}

pub(super) fn project(item: &GrantRequestItem) -> Option<BrowserActionConfirmationDto> {
    let expected_provider = match item.tool_name.as_str() {
        desk_agent_protocol::tool_names::BROWSER_NAVIGATE => ai_agent::BROWSER_NAVIGATE_PROVIDER_ID,
        desk_agent_protocol::tool_names::BROWSER_FILL_FORM => ai_agent::BROWSER_FILL_PROVIDER_ID,
        desk_agent_protocol::tool_names::BROWSER_UPLOAD_FILE => {
            ai_agent::BROWSER_UPLOAD_PROVIDER_ID
        }
        desk_agent_protocol::tool_names::BROWSER_ACTIVATE_ELEMENT => {
            ai_agent::BROWSER_ACTIVATE_PROVIDER_ID
        }
        _ => return None,
    };
    if item.provider_id != expected_provider
        || item.suggested_max_uses != 1
        || item.validate().is_err()
    {
        return None;
    }
    let call = ToolCall {
        id: item.item_id.clone(),
        name: item.tool_name.clone(),
        arguments_json: item.canonical_input_json.clone()?,
    };
    let request =
        desk_diagnose_core::provider_preflight::browser_action_from_call(&call, &item.item_id)
            .ok()?;

    let dto = match &request.action {
        BrowserAction::OpenPage { target } => BrowserActionConfirmationDto {
            origin: format_origin(&target.origin),
            action: "open_page".into(),
            target_url: Some(target.url.clone()),
            elements: Vec::new(),
            omitted_element_count: 0,
            file_name: None,
            file_size_bytes: None,
        },
        BrowserAction::NavigatePage { target, .. } => BrowserActionConfirmationDto {
            origin: format_origin(&target.origin),
            action: "navigate_page".into(),
            target_url: Some(target.url.clone()),
            elements: Vec::new(),
            omitted_element_count: 0,
            file_name: None,
            file_size_bytes: None,
        },
        BrowserAction::FillForm { page, fields } => {
            let (elements, omitted_element_count) =
                project_elements(fields.iter().map(|field| &field.element));
            BrowserActionConfirmationDto {
                origin: format_origin(&page.origin),
                action: "fill_form".into(),
                target_url: None,
                elements,
                omitted_element_count,
                file_name: None,
                file_size_bytes: None,
            }
        }
        BrowserAction::UploadFile {
            page,
            element,
            file_name,
            size_bytes,
            ..
        } => BrowserActionConfirmationDto {
            origin: format_origin(&page.origin),
            action: "upload_file".into(),
            target_url: None,
            elements: vec![project_element(element)],
            omitted_element_count: 0,
            file_name: Some(file_name.clone()),
            file_size_bytes: Some(*size_bytes),
        },
        BrowserAction::ActivateElement { page, element } => BrowserActionConfirmationDto {
            origin: format_origin(&page.origin),
            action: "activate_element".into(),
            target_url: None,
            elements: vec![project_element(element)],
            omitted_element_count: 0,
            file_name: None,
            file_size_bytes: None,
        },
        BrowserAction::TakeSnapshot { .. } | BrowserAction::WaitFor { .. } => return None,
    };
    Some(dto)
}
