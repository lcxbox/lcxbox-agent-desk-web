//! Host-enforced execution scope for collaboration root conversations.

use desk_agent_protocol::desktop_assistance::CollaborationExecutionScope;

fn is_mutating_or_action_tool(tool_name: &str) -> bool {
    matches!(
        tool_name,
        crate::tool_names::COMMAND_RUN
            | crate::tool_names::APP_LAUNCH
            | crate::tool_names::DESKTOP_RUN_UI_ACTIONS
            | crate::tool_names::DESKTOP_SEND_BACKGROUND_INPUT
            | crate::tool_names::DESKTOP_SEND_RAW_INPUT
            | crate::tool_names::DESKTOP_SEND_OUTPUT_INPUT
            | crate::tool_names::DIRECTORY_CREATE
            | crate::tool_names::FILE_CREATE_TEXT
            | crate::tool_names::FILE_UPDATE_TEXT
            | crate::tool_names::FILE_DELETE_TEXT
            | crate::tool_names::FILE_RESTORE_CHANGES
            | crate::tool_names::SKILL_MATERIALIZE_BUNDLE
    )
}

/// Returns whether a tool may be exposed/dispatched under the given scope.
pub fn is_tool_allowed(
    scope: CollaborationExecutionScope,
    tool_name: &str,
    is_read_only_tool: bool,
) -> bool {
    match scope {
        CollaborationExecutionScope::Executable => true,
        CollaborationExecutionScope::ExplainOnly => {
            // Owner questions collect clarification without authorizing a device action.
            tool_name == crate::tool_names::ASK_USER
                || (is_read_only_tool && !is_mutating_or_action_tool(tool_name))
        }
    }
}

/// Core desktop collaboration tools proactively promoted into the model's
/// advertised definitions (intersected with callable tools) so common actions
/// do not require a `describe_tools` round-trip.
pub fn proactive_tools(scope: CollaborationExecutionScope) -> &'static [&'static str] {
    match scope {
        CollaborationExecutionScope::Executable => &[
            crate::tool_names::COMMAND_RUN,
            crate::tool_names::APP_LIST,
            crate::tool_names::APP_LAUNCH,
            crate::tool_names::DESKTOP_INSPECT_SESSION,
            crate::tool_names::DESKTOP_INSPECT_UI,
            crate::tool_names::DESKTOP_RUN_UI_ACTIONS,
            crate::tool_names::DESKTOP_CAPTURE_SCREEN,
            crate::tool_names::SYSTEM_LIST_PROCESSES,
        ],
        CollaborationExecutionScope::ExplainOnly => &[
            crate::tool_names::DESKTOP_INSPECT_SESSION,
            crate::tool_names::DESKTOP_INSPECT_UI,
            crate::tool_names::DESKTOP_CAPTURE_SCREEN,
            crate::tool_names::APP_LIST,
            crate::tool_names::SYSTEM_LIST_PROCESSES,
        ],
    }
}

/// Returns whether the model may propose permission candidates under `scope`.
pub fn allows_permission_candidates(scope: CollaborationExecutionScope) -> bool {
    matches!(scope, CollaborationExecutionScope::Executable)
}

/// Indirect delegation (subagents and scheduled tasks) is disabled for
/// collaboration roots so work stays bound to the live observation session.
pub fn allows_indirect_delegation(_scope: CollaborationExecutionScope) -> bool {
    false
}

/// Command-template exemption applies only to `Executable` collaboration roots
/// when the host/device command policy currently allows commands.
pub fn allows_command_template_exemption(
    scope: CollaborationExecutionScope,
    commands_enabled: bool,
) -> bool {
    matches!(scope, CollaborationExecutionScope::Executable) && commands_enabled
}

/// Verifies a queued or pending item still matches the root's mode revision.
pub fn can_dispatch_for_mode_revision(current_mode_revision: i64, item_mode_revision: i64) -> bool {
    current_mode_revision >= 1 && current_mode_revision == item_mode_revision
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explain_only_blocks_mutations_permissions_delegation_and_exemptions() {
        let explain = CollaborationExecutionScope::ExplainOnly;
        assert!(is_tool_allowed(explain, crate::tool_names::ASK_USER, false));
        assert!(is_tool_allowed(
            explain,
            crate::tool_names::DESKTOP_INSPECT_UI,
            true
        ));
        assert!(!is_tool_allowed(
            explain,
            crate::tool_names::COMMAND_RUN,
            true
        ));
        assert!(!is_tool_allowed(
            explain,
            crate::tool_names::DESKTOP_RUN_UI_ACTIONS,
            false
        ));
        assert!(!is_tool_allowed(explain, "custom_mutating", false));
        assert!(!allows_permission_candidates(explain));
        assert!(!allows_indirect_delegation(explain));
        assert!(!allows_command_template_exemption(explain, true));
    }

    #[test]
    fn executable_allows_tools_permissions_and_gated_exemptions_only_on_matching_revision() {
        let exec = CollaborationExecutionScope::Executable;
        assert!(is_tool_allowed(exec, crate::tool_names::COMMAND_RUN, false));
        assert!(allows_permission_candidates(exec));
        assert!(!allows_indirect_delegation(exec));
        assert!(allows_command_template_exemption(exec, true));
        assert!(!allows_command_template_exemption(exec, false));

        assert!(can_dispatch_for_mode_revision(3, 3));
        assert!(!can_dispatch_for_mode_revision(3, 2));
        assert!(!can_dispatch_for_mode_revision(0, 0));
    }

    #[test]
    fn proactive_tools_respect_execution_scope() {
        let explain = CollaborationExecutionScope::ExplainOnly;
        for name in proactive_tools(explain) {
            assert!(
                is_tool_allowed(explain, name, true),
                "ExplainOnly proactive tool must be allowed: {name}"
            );
        }
        let exec = proactive_tools(CollaborationExecutionScope::Executable);
        assert!(exec.contains(&crate::tool_names::COMMAND_RUN));
        assert!(exec.contains(&crate::tool_names::APP_LAUNCH));
        assert!(exec.contains(&crate::tool_names::DESKTOP_INSPECT_UI));
        assert!(exec.contains(&crate::tool_names::DESKTOP_RUN_UI_ACTIONS));
    }

    #[test]
    fn collaboration_root_meta_round_trips_through_persisted_session_wire() {
        let mut session = crate::session::PersistedAgentSession::new(
            "root-collab",
            "owner-1",
            "dev-1",
            1,
            desk_agent_protocol::AgentScope {
                granted: Vec::new(),
                expires_at: None,
                policy_name: None,
            },
            "2026-12-30T00:00:00Z",
        );
        assert!(!session.is_collaboration_root());
        assert_eq!(session.collaboration_execution_scope(), None);

        session.collaboration_root = Some(crate::session::CollaborationRootMeta {
            device_id: "dev-1".into(),
            execution_scope: CollaborationExecutionScope::ExplainOnly,
            mode_revision: 2,
            start_generation: 3,
            confirmed_no_review_id: Some("conf-1".into()),
        });
        assert!(session.is_collaboration_root());
        assert_eq!(
            session.collaboration_execution_scope(),
            Some(CollaborationExecutionScope::ExplainOnly)
        );
        let encoded = serde_json::to_string(&session).unwrap();
        let decoded = crate::session::PersistedAgentSession::decode_boxed_json(&encoded).unwrap();
        assert_eq!(decoded.collaboration_root, session.collaboration_root);
        assert_eq!(
            decoded.collaboration_execution_scope(),
            Some(CollaborationExecutionScope::ExplainOnly)
        );
    }
    #[test]
    fn desktop_claim_and_resume_preserve_origin_but_consume_media() {
        use desk_agent_protocol::desktop_assistance::{DesktopInput, DesktopScope};
        let mut session = crate::session::PersistedAgentSession::new(
            "root-collab",
            "owner-1",
            "dev-1",
            1,
            desk_agent_protocol::AgentScope {
                granted: Vec::new(),
                expires_at: None,
                policy_name: None,
            },
            "2026-12-30T00:00:00Z",
        );

        let mut input = DesktopInput {
            controller_connection_id: "controller".into(),
            connection_epoch: "epoch".into(),
            execution_scope: CollaborationExecutionScope::Executable,
            mode_revision: 5,
            control_revision: 3,
            frame_ref_id: Some("frame".into()),
            utterance_id: Some("asr".into()),
        };
        session.desktop = Some(input.clone());
        session.desktop_scope = Some(DesktopScope {
            execution_scope: input.execution_scope,
            mode_revision: 5,
        });
        let raw = session.encode_json_for_storage_with_version(3).unwrap();
        let mut session = crate::session::PersistedAgentSession::decode_boxed_json(&raw).unwrap();
        assert_eq!(session.desktop.as_ref(), Some(&input));
        assert!(!session.can_join_desktop_input(Some(&input)));
        session.record_step(Default::default());
        let raw = session.encode_json_for_storage_with_version(4).unwrap();
        let mut session = crate::session::PersistedAgentSession::decode_boxed_json(&raw).unwrap();
        input.frame_ref_id = None;
        input.utterance_id = None;
        assert_eq!(session.desktop.as_ref(), Some(&input));
        assert!(session.can_join_desktop_input(Some(&input)));
        input.connection_epoch = "new".into();
        assert!(!session.can_join_desktop_input(Some(&input)));
        assert!(!session.can_join_desktop_input(None));
        session.desktop_scope.as_mut().unwrap().mode_revision += 2;
        assert_eq!(
            session.collaboration_execution_scope(),
            Some(CollaborationExecutionScope::ExplainOnly)
        );
    }
}
