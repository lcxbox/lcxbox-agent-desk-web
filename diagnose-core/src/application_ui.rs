//! Reusable application authority; native ownership is checked again at dispatch.

use desk_agent_protocol::background_input::ApplicationActionKind;
use desk_agent_protocol::computer_use::{
    ObjectKind, ObjectRef, UiApplicationScope, UiSemanticAction,
};
use desk_agent_protocol::{AgentError, AgentErrorKind};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PermissionInput {
    pub application_scope: UiApplicationScope,
}

pub fn invalid() -> AgentError {
    AgentError { kind: AgentErrorKind::InvalidInput, message: "Application scope requires an observed application and unique actions. UI allows 1–8 actions: invoke/select/focus/toggle/set_value/set_range_value/set_expanded/scroll. Background input allows 1–5: click/double_click/scroll/type_text/key_press. Scroll authority belongs only to the approved tool. Do not mix tool action sets. No permission or action was created.".into(), retryable: false, safe_for_model: true, error_code: None }
}

pub fn validate(scope: &UiApplicationScope) -> Result<(), AgentError> {
    let app = &scope.application;
    if app.object_kind != ObjectKind::Application
        || app.token.is_empty()
        || app.snapshot_id.is_empty()
        || scope.actions.is_empty()
        || scope.actions.len() > 8
        || scope
            .actions
            .iter()
            .enumerate()
            .any(|(i, action)| scope.actions[..i].contains(action))
    {
        return Err(invalid());
    }
    Ok(())
}

pub fn from_canonical(tool: &str, canonical: Option<&str>) -> Option<UiApplicationScope> {
    if !supports(tool) {
        return None;
    }
    let input: PermissionInput = serde_json::from_str(canonical?).ok()?;
    validate_for_tool(tool, &input.application_scope).ok()?;
    Some(input.application_scope)
}

pub fn supports(tool: &str) -> bool {
    matches!(
        tool,
        "desktop_run_ui_actions" | "desktop_send_background_input"
    )
}
pub fn validate_for_tool(tool: &str, scope: &UiApplicationScope) -> Result<(), AgentError> {
    validate(scope)?;
    if !supports(tool)
        || scope.actions.iter().any(|a| {
            if tool == "desktop_send_background_input" {
                !a.is_background()
            } else {
                a.is_background() && *a != ApplicationActionKind::Scroll
            }
        })
    {
        return Err(invalid());
    }
    Ok(())
}

pub fn resource(application: &ObjectRef) -> Vec<String> {
    vec![format!(
        "ui_application:sha256:{:x}",
        Sha256::digest(serde_json::to_vec(application).expect("reference serialization"))
    )]
}

pub fn operation(action: &UiSemanticAction) -> String {
    operation_for_tool("desktop_run_ui_actions", action_kind(action))
}

pub fn action_kind(action: &UiSemanticAction) -> ApplicationActionKind {
    match action {
        UiSemanticAction::Invoke => ApplicationActionKind::Invoke,
        UiSemanticAction::Select => ApplicationActionKind::Select,
        UiSemanticAction::Focus => ApplicationActionKind::Focus,
        UiSemanticAction::Toggle { .. } => ApplicationActionKind::Toggle,
        UiSemanticAction::SetValue { .. } => ApplicationActionKind::SetValue,
        UiSemanticAction::SetRangeValue { .. } => ApplicationActionKind::SetRangeValue,
        UiSemanticAction::SetExpanded { .. } => ApplicationActionKind::SetExpanded,
        UiSemanticAction::Scroll { .. } => ApplicationActionKind::Scroll,
    }
}

pub fn operation_for_tool(tool: &str, action: ApplicationActionKind) -> String {
    if tool == "desktop_run_ui_actions" && action == ApplicationActionKind::Scroll {
        "ui:scroll".into()
    } else {
        operation_kind(action)
    }
}

pub fn operation_kind(action: ApplicationActionKind) -> String {
    format!(
        "{}:{}",
        if action.is_background() {
            "background_input"
        } else {
            "ui"
        },
        serde_json::to_value(action).unwrap().as_str().unwrap()
    )
}

/// Resolve the application label from prior immutable observations before review.
pub fn bind_request(
    request: &mut crate::dynamic_run::PermissionRequest,
    messages: &[crate::chat::ChatMessage],
) -> Result<(), AgentError> {
    bind_observed_request(request, messages, &Default::default(), "")
}

pub(crate) fn bind_observed_request(
    request: &mut crate::dynamic_run::PermissionRequest,
    messages: &[crate::chat::ChatMessage],
    references: &crate::ui_references::UiReferenceState,
    device: &str,
) -> Result<(), AgentError> {
    for item in &mut request.items {
        let Some(mut scope) = from_canonical(&item.tool_name, item.canonical_input_json.as_deref())
        else {
            continue;
        };
        let name = if references.desktop_indexed(&scope.application) {
            references
                .application_label(&scope.application, device)
                .map(str::to_owned)
        } else {
            messages
                .iter()
                .rev()
                .filter(|m| m.role == crate::chat::ChatRole::Tool)
                .find_map(|message| {
                    let output = serde_json::from_str::<desk_agent_protocol::OperationOutput>(
                        &message.trusted_tool_result().text,
                    )
                    .ok()?;
                    match output {
                        desk_agent_protocol::OperationOutput::ReadContext(
                            desk_agent_protocol::ReadContextOutput::DesktopUiInspect(ui),
                        ) => ui
                            .nodes
                            .into_iter()
                            .find(|node| node.object_ref == scope.application)
                            .and_then(|node| node.name),
                        desk_agent_protocol::OperationOutput::ReadContext(
                            desk_agent_protocol::ReadContextOutput::DesktopSessionInspect(desktop),
                        ) if desktop.active_application.as_ref() == Some(&scope.application) => {
                            desktop.active_application_name
                        }
                        _ => None,
                    }
                })
        }
        .filter(|name|!name.trim().is_empty())
        .ok_or_else(|| AgentError{message:"Application scope needs an observed name for this exact application. Inspect the active application with desktop_inspect_session (include_active_application=true) or inspect the application list, then retry the original action only if the same application is identified. No permission or action was created.".into(),..invalid()})?;
        scope.application_name = Some(name);
        let canonical = crate::permission_tools::canonical_permission_input_json(
            serde_json::to_value(PermissionInput {
                application_scope: scope,
            })
            .unwrap(),
        )
        .map_err(|_| invalid())?;
        item.canonical_input_digest_sha256 =
            Some(format!("{:x}", Sha256::digest(canonical.as_bytes())));
        item.canonical_input_json = Some(canonical);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        chat::{ChatMessage, ToolCall},
        permission_tools::*,
    };
    use serde_json::json;

    #[test]
    fn scope_review_uses_observed_application_name_and_owner_expiry() {
        let app = json!({"token":"calendar","snapshot_id":"apps","object_kind":"application"});
        let call = ToolCall { id:"request".into(),name:REQUEST_CAPABILITY_GRANTS_TOOL_NAME.into(),arguments_json:json!({"items":[{"item_id":"app","tool_name":"desktop_run_ui_actions","reason":"Add meeting","suggested_max_uses":8,"application_scope":{"application":app,"application_name":"invented label","actions":["invoke","set_value"]}}]}).to_string() };
        let registry = crate::ai_agent::ai_agent_provider_registry();
        let mut request = build_permission_request(
            &call,
            &registry,
            "request-app".into(),
            1,
            "2026-09-11T03:09:00Z".into(),
        )
        .unwrap();
        let missing = bind_request(&mut request, &[]).unwrap_err();
        assert!(missing.message.contains("desktop_inspect_session"));
        let observation = ChatMessage::tool_result("result","inspect",json!({"ReadContext":{"DesktopSessionInspect":{"session":{"token":"session","snapshot_id":"apps","object_kind":"desktop_session"},"os":"macos","active_application":app,"active_application_name":"Calendar"}}}).to_string());
        bind_request(&mut request, &[observation]).unwrap();
        let scope = from_canonical(
            &request.items[0].tool_name,
            request.items[0].canonical_input_json.as_deref(),
        )
        .unwrap();
        assert_eq!(scope.application_name.as_deref(), Some("Calendar"));
        request.validate().unwrap();
        let mut duplicated = scope.clone();
        duplicated.actions.push(duplicated.actions[0]);
        assert!(validate(&duplicated).is_err());
        duplicated.actions = serde_json::from_value(json!([
            "invoke",
            "select",
            "focus",
            "toggle",
            "set_value",
            "scroll",
            "set_range_value",
            "set_expanded"
        ]))
        .unwrap();
        assert!(validate_for_tool("desktop_run_ui_actions", &duplicated).is_ok());
        for kind in [
            ApplicationActionKind::SetRangeValue,
            ApplicationActionKind::SetExpanded,
        ] {
            duplicated.actions = vec![kind];
            assert!(validate_for_tool("desktop_send_background_input", &duplicated).is_err());
        }
        duplicated.actions = vec![ApplicationActionKind::Scroll];
        assert!(validate_for_tool("desktop_run_ui_actions", &duplicated).is_ok());
        assert!(validate_for_tool("desktop_send_background_input", &duplicated).is_ok());
    }

    #[test]
    fn exact_approval_cannot_accidentally_use_application_scoped_call_arguments() {
        let registry = crate::ai_agent::ai_agent_provider_registry();
        let application = json!({"token":"app","snapshot_id":"apps","object_kind":"application"});
        let target = json!({"token":"control","snapshot_id":"ui","object_kind":"ui_element"});
        let call = ToolCall {
            id: "request".into(),
            name: REQUEST_CAPABILITY_GRANTS_TOOL_NAME.into(),
            arguments_json: json!({"items":[{"item_id":"click","tool_name":"desktop_run_ui_actions","reason":"Click","suggested_max_uses":1,"exact_input":{"application":application,"target":target,"action":{"kind":"invoke"}}}]}).to_string(),
        };
        let error = build_permission_request(
            &call,
            &registry,
            "request".into(),
            1,
            "2026-09-11T03:09:00Z".into(),
        )
        .unwrap_err();
        assert!(error.message.contains("requires application_scope"));
        assert!(error.message.contains("never exact_input"));
        assert!(error.message.contains("No approval card was created"));
    }

    #[test]
    fn invalid_batch_reports_no_card_and_prerequisite_recovery() {
        let registry = crate::ai_agent::ai_agent_provider_registry();
        let call = ToolCall { id:"batch".into(),name:REQUEST_CAPABILITY_GRANTS_TOOL_NAME.into(),arguments_json:json!({"items":[{"item_id":"read","tool_name":"desktop_inspect_ui","reason":"Inspect","suggested_max_uses":8},{"item_id":"click","tool_name":"desktop_run_ui_actions","reason":"Click unknown target","suggested_max_uses":1}]}).to_string() };
        let error = build_permission_request(
            &call,
            &registry,
            "request".into(),
            1,
            "2026-09-11T03:09:00Z".into(),
        )
        .unwrap_err();
        assert!(error.message.contains("item_id=click"));
        assert!(error.message.contains("No approval card was created"));
        assert!(error.message.contains("observe it first"));
        assert!(error.message.contains("application_id"));
        assert!(!error.message.contains("snapshot_id"));
    }
}
