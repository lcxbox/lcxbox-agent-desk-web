//! Approval exemption of exact command plans and the authority of one call.
use super::tests::{draft_input, policy_with, shell_input};
use super::*;
use crate::exec_classify::approval_exemption;
use desk_agent_protocol::exec::{
    ExecExecutionBasis, ExecSandboxSupport, ExecSandboxUnsupportedReason,
};

const TEMPLATE: ApprovalExemption = ApprovalExemption::CommandTemplate;

fn net_stop() -> SyncedCommandTemplate {
    SyncedCommandTemplate {
        template_id: "net_stop".into(),
        argv: vec!["net".into(), "stop".into(), "spooler".into()],
        effect: ExecEffect::Mutating,
        containment: Default::default(),
    }
}

fn with_platform_template(grants: &[&str], support: ExecSandboxSupport) -> CommandPolicyContext {
    let mut policy = policy_with(grants);
    policy.operator_templates = vec![net_stop()];
    policy.exec_sandbox = DeviceExecSandbox::for_test(
        support,
        desk_agent_protocol::exec::ExecIdentity {
            elevated: false,
            system: false,
            root: false,
        },
        "linux",
    );
    policy
}

fn net_stop_input(cwd: Option<&str>, sandbox: Option<bool>) -> String {
    draft_input(
        "bash",
        "net stop spooler",
        cwd,
        CommandIoMode::NonInteractive,
        sandbox,
    )
}

fn judged(
    policy: &CommandPolicyContext,
    canonical: &str,
) -> (Option<ApprovalExemption>, ExecPlanDraft) {
    let confirmation = policy.prepare(canonical, 1).unwrap();
    (approval_exemption(&confirmation.plan), confirmation.plan)
}

#[test]
fn built_in_and_platform_templates_are_exempt() {
    let policy = with_platform_template(&[], ExecSandboxSupport::Supported);
    for canonical in [
        shell_input("powershell", "Get-Service -Name Spooler", None),
        shell_input("bash", "docker ps", None),
        net_stop_input(None, None),
    ] {
        let (exemption, plan) = judged(&policy, &canonical);
        assert_eq!(exemption, Some(TEMPLATE), "{canonical}");
        assert_eq!(plan.execution_basis, ExecExecutionBasis::Template);
        // Without approved directories nothing is writable: it runs plainly.
        assert!(plan.snapshot_roots.is_empty());
        assert_eq!(plan.sandbox_mode, ExecSandboxMode::Unrestricted);
    }
}

#[test]
fn free_form_pty_elevation_and_cwd_plans_follow_the_approval_mode() {
    let policy = with_platform_template(&[], ExecSandboxSupport::Supported);
    let free = judged(&policy, &shell_input("bash", "df -h", None));
    assert_eq!(
        free.1.execution_basis,
        ExecExecutionBasis::OwnerBlocklistOnly
    );
    assert_eq!(free.0, None);
    let pty = judged(
        &policy,
        &draft_input("bash", "docker ps", None, CommandIoMode::Pty, None),
    );
    assert_eq!(pty.1.execution_basis, ExecExecutionBasis::Template);
    assert!(pty.1.io_mode.is_pty());
    assert_eq!(pty.0, None);
    // A kept read-only template inside an elevation wrapper still needs
    // approval.
    let elevated = judged(
        &policy,
        &draft_input("bash", "sudo docker ps", None, CommandIoMode::Pty, None),
    );
    assert!(elevated.1.template_id.starts_with("interactive_elevation:"));
    assert_eq!(elevated.0, None);
    // An elevation of a removed built-in template is refused outright.
    assert!(
        policy
            .prepare(
                &draft_input(
                    "bash",
                    "sudo docker restart web1",
                    None,
                    CommandIoMode::Pty,
                    None
                ),
                1,
            )
            .is_err()
    );
    for canonical in [
        shell_input("powershell", "Get-Service -Name Spooler", Some("/repo")),
        net_stop_input(Some("/repo"), None),
    ] {
        let (exemption, plan) = judged(&policy, &canonical);
        assert!(plan.cwd.is_some());
        assert_eq!(exemption, None, "{canonical}");
    }
}

#[test]
fn inherited_write_roots_are_exempt_only_inside_the_sandbox() {
    // Omitted sandbox on a supporting device: sandboxed to the approved
    // directories, exempt.
    let supported = with_platform_template(&["r1"], ExecSandboxSupport::Supported);
    let (exemption, plan) = judged(&supported, &net_stop_input(None, None));
    assert_eq!(plan.snapshot_roots.len(), 1);
    assert_eq!(plan.sandbox_mode, ExecSandboxMode::Sandboxed);
    assert_eq!(exemption, Some(TEMPLATE));
    // The model turning the sandbox off keeps the roots writable outside it.
    let (exemption, plan) = judged(&supported, &net_stop_input(None, Some(false)));
    assert_eq!(plan.snapshot_roots.len(), 1);
    assert_eq!(plan.sandbox_mode, ExecSandboxMode::Unrestricted);
    assert_eq!(exemption, None);
    // A device without the sandbox runs it outside too.
    let unsupported = with_platform_template(
        &["r1"],
        ExecSandboxSupport::Unsupported(ExecSandboxUnsupportedReason::NotImplemented),
    );
    let (exemption, plan) = judged(&unsupported, &net_stop_input(None, None));
    assert_eq!(plan.snapshot_roots.len(), 1);
    assert_eq!(plan.sandbox_mode, ExecSandboxMode::Unrestricted);
    assert_eq!(exemption, None);
    // A read-only template never gets roots and stays exempt.
    let (exemption, plan) = judged(
        &unsupported,
        &shell_input("powershell", "Get-Service -Name Spooler", None),
    );
    assert!(plan.snapshot_roots.is_empty());
    assert_eq!(exemption, Some(TEMPLATE));
}

pub(crate) fn command_session() -> crate::session::PersistedAgentSession {
    let mut session = crate::session::PersistedAgentSession::new(
        "conv",
        "1",
        "device-1",
        1,
        desk_agent_protocol::AgentScope {
            granted: vec![],
            expires_at: None,
            policy_name: None,
        },
        "now",
    );
    session.input_revision = 1;
    session
}

fn call(id: &str, canonical: &str) -> crate::chat::ToolCall {
    crate::chat::ToolCall {
        id: id.into(),
        name: COMMAND_TOOL.into(),
        arguments_json: canonical.into(),
    }
}

fn issue(
    session: &mut crate::session::PersistedAgentSession,
    message: &str,
    call: &crate::chat::ToolCall,
) {
    session
        .conversation
        .push(crate::chat::ChatMessage::agent_tool_calls(
            message,
            "",
            vec![crate::chat::ToolCallRef {
                id: call.id.clone(),
                name: call.name.clone(),
                arguments_json: call.arguments_json.clone(),
            }],
        ));
}

fn approve(
    session: &mut crate::session::PersistedAgentSession,
    confirmation: &CommandConfirmation,
) {
    use crate::dynamic_run::{GrantRequestItem, PermissionRequest, PermissionRequestState};
    session.permission_requests.push(PermissionRequest {
        input_source: None,
        schema_version: crate::dynamic_run::PERMISSION_REQUEST_SCHEMA_VERSION,
        request_id: "approval".into(),
        input_revision: 1,
        state: PermissionRequestState::Approved,
        created_at: "now".into(),
        items: vec![GrantRequestItem {
            command_confirmation: Some(confirmation.clone()),
            selected_device_target: None,
            launch_confirmation: None,
            skill_materialize_confirmation: None,
            item_id: "command".into(),
            provider_id: "system.command".into(),
            tool_name: COMMAND_TOOL.into(),
            expected_effect:
                desk_agent_protocol::capability_provider::CapabilityEffect::ExecuteCommand,
            resource_scope: confirmation.resource_scope().unwrap(),
            operation_scope: vec![COMMAND_TOOL.into()],
            export_destinations: vec![],
            canonical_input_json: None,
            canonical_input_digest_sha256: Some(confirmation.canonical_input_digest_sha256.clone()),
            suggested_ttl_seconds: 300,
            suggested_max_uses: 1,
            reason: "approved".into(),
        }],
        group: None,
    });
}

#[test]
fn an_exempt_plan_never_reads_or_needs_an_approval() {
    let policy = crate::command_confirmation::test_policy();
    let canonical = shell_input("bash", "docker ps", None);
    let mut session = command_session();
    let call = call("c1", &canonical);
    issue(&mut session, "m1", &call);
    let fresh = || policy.prepare(&canonical, 1);
    let exempt =
        command_authority_for_call(&session, &call, "device-1", &canonical, fresh).unwrap();
    assert_eq!(exempt.exemption(), Some(TEMPLATE));
    assert_eq!(
        exempt.confirmation(),
        &policy.prepare(&canonical, 1).unwrap()
    );
    // An equivalent approval does not turn an exempt plan into an approved one.
    approve(&mut session, &policy.prepare(&canonical, 1).unwrap());
    let still = command_authority_for_call(&session, &call, "device-1", &canonical, fresh).unwrap();
    assert!(matches!(still, CommandAuthority::Exempt { .. }));
}

#[test]
fn a_recorded_exemption_is_reused_without_preparing_the_plan() {
    let policy = crate::command_confirmation::test_policy();
    let canonical = shell_input("bash", "docker ps", None);
    let frozen = policy.prepare(&canonical, 1).unwrap();
    let mut session = command_session();
    let call = call("c1", &canonical);
    issue(&mut session, "m1", &call);
    session.record_command_exemption(&call.id, TEMPLATE, &frozen);
    // The template may be gone by now: the frozen plan still applies and no
    // approval is involved.
    let authority = command_authority_for_call(&session, &call, "device-1", &canonical, || {
        panic!("a recorded call is not prepared again")
    })
    .unwrap();
    assert_eq!(
        authority,
        CommandAuthority::Exempt {
            confirmation: Box::new(frozen.clone()),
            exemption: TEMPLATE,
        }
    );
    // A record for another device is not this call's authority.
    assert!(
        command_authority_for_call(&session, &call, "device-2", &canonical, || {
            panic!("not prepared")
        })
        .is_err()
    );
}

#[test]
fn other_plans_keep_the_unchanged_approved_path() {
    let policy = crate::command_confirmation::test_policy();
    let canonical = shell_input("bash", "df -h", None);
    let mut session = command_session();
    let call = call("c1", &canonical);
    issue(&mut session, "m1", &call);
    let fresh = || policy.prepare(&canonical, 1);
    // No approval yet: the call needs a proposal.
    let error =
        command_authority_for_call(&session, &call, "device-1", &canonical, fresh).unwrap_err();
    assert!(
        error.message.contains("no approved exact plan"),
        "{}",
        error.message
    );
    approve(&mut session, &policy.prepare(&canonical, 1).unwrap());
    let approved =
        command_authority_for_call(&session, &call, "device-1", &canonical, fresh).unwrap();
    assert!(matches!(
        &approved,
        CommandAuthority::Approved { request_id, .. } if request_id == "approval"
    ));
    assert_eq!(approved.exemption(), None);
    // A fresh plan that differs from the frozen one (here: newly approved
    // directories add write roots) closes the approved call.
    let rooted = policy_with(&["r1"]);
    let error = command_authority_for_call(&session, &call, "device-1", &canonical, || {
        rooted.prepare(&canonical, 1)
    })
    .unwrap_err();
    assert!(error.message.contains("changed"), "{}", error.message);
}

#[test]
fn the_session_must_admit_the_device_and_allow_commands() {
    let policy = crate::command_confirmation::test_policy();
    let canonical = shell_input("bash", "docker ps", None);
    let mut session = command_session();
    let call = call("c1", &canonical);
    issue(&mut session, "m1", &call);
    let fresh = || policy.prepare(&canonical, 1);
    assert!(command_authority_for_call(&session, &call, "device-2", &canonical, fresh).is_err());
    session.agent_role = crate::subagent::AgentRole::Coordinator {
        issue_source: None,
        workbench_id: "workbench".into(),
        request_id: None,
    };
    assert!(command_authority_for_call(&session, &call, "device-1", &canonical, fresh).is_err());
}
