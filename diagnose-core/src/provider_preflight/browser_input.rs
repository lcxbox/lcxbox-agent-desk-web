//! Strict model-call decoding for the closed browser action vocabulary.

use super::error;
use crate::chat::ToolCall;
use desk_agent_protocol::browser_control::{
    BROWSER_CONTROL_SCHEMA_VERSION, BrowserAction, BrowserActionRequest, BrowserElementRef,
    BrowserFormField, BrowserNavigationTarget, BrowserPageRef, BrowserWaitState,
};
use desk_agent_protocol::computer_use::ObjectRef;
use desk_agent_protocol::{AgentError, AgentErrorKind};

pub fn browser_action_from_call(
    call: &ToolCall,
    server_call_id: &str,
) -> Result<BrowserActionRequest, AgentError> {
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct OpenArgs {
        target: BrowserNavigationTarget,
    }
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct NavigateArgs {
        page: BrowserPageRef,
        target: BrowserNavigationTarget,
    }
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct SnapshotArgs {
        page: BrowserPageRef,
        max_elements: u16,
    }
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct WaitArgs {
        page: BrowserPageRef,
        element: BrowserElementRef,
        state: BrowserWaitState,
        timeout_ms: u32,
    }
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct FillArgs {
        page: BrowserPageRef,
        fields: Vec<BrowserFormField>,
    }
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct UploadArgs {
        page: BrowserPageRef,
        element: BrowserElementRef,
        file: ObjectRef,
        file_name: String,
        media_type: String,
        size_bytes: u64,
        digest_sha256: Option<String>,
        source_message_id: String,
    }
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct ActivateArgs {
        page: BrowserPageRef,
        element: BrowserElementRef,
    }
    let decode = |message: &str| {
        error(
            AgentErrorKind::InvalidInput,
            format!("invalid browser Provider input: {message}"),
            false,
            true,
        )
    };
    let action = match call.name.as_str() {
        "browser_open_page" => {
            let args: OpenArgs = serde_json::from_str(&call.arguments_json)
                .map_err(|error| decode(&error.to_string()))?;
            BrowserAction::OpenPage {
                target: args.target,
            }
        }
        "browser_navigate_page" => {
            let args: NavigateArgs = serde_json::from_str(&call.arguments_json)
                .map_err(|error| decode(&error.to_string()))?;
            BrowserAction::NavigatePage {
                page: args.page,
                target: args.target,
            }
        }
        "browser_take_snapshot" => {
            let args: SnapshotArgs = serde_json::from_str(&call.arguments_json)
                .map_err(|error| decode(&error.to_string()))?;
            BrowserAction::TakeSnapshot {
                page: args.page,
                max_elements: args.max_elements,
            }
        }
        "browser_wait_for" => {
            let args: WaitArgs = serde_json::from_str(&call.arguments_json)
                .map_err(|error| decode(&error.to_string()))?;
            BrowserAction::WaitFor {
                page: args.page,
                element: args.element,
                state: args.state,
                timeout_ms: args.timeout_ms,
            }
        }
        "browser_fill_form" => {
            let args: FillArgs = serde_json::from_str(&call.arguments_json)
                .map_err(|error| decode(&error.to_string()))?;
            BrowserAction::FillForm {
                page: args.page,
                fields: args.fields,
            }
        }
        "browser_upload_file" => {
            let args: UploadArgs = serde_json::from_str(&call.arguments_json)
                .map_err(|error| decode(&error.to_string()))?;
            if args.source_message_id.trim().is_empty() {
                return Err(decode("source_message_id must not be empty"));
            }
            BrowserAction::UploadFile {
                page: args.page,
                element: args.element,
                file: args.file,
                file_name: args.file_name,
                media_type: args.media_type,
                size_bytes: args.size_bytes,
                digest_sha256: args.digest_sha256,
            }
        }
        "browser_activate_element" => {
            let args: ActivateArgs = serde_json::from_str(&call.arguments_json)
                .map_err(|error| decode(&error.to_string()))?;
            BrowserAction::ActivateElement {
                page: args.page,
                element: args.element,
            }
        }
        _ => {
            return Err(error(
                AgentErrorKind::UnsupportedCapability,
                "browser Provider is not registered",
                false,
                true,
            ));
        }
    };
    let request = BrowserActionRequest {
        schema_version: BROWSER_CONTROL_SCHEMA_VERSION,
        call_id: server_call_id.into(),
        action,
    };
    request.validate().map_err(|validation_error| {
        error(
            AgentErrorKind::InvalidInput,
            format!("invalid browser Provider input: {validation_error}"),
            false,
            true,
        )
    })?;
    Ok(request)
}
