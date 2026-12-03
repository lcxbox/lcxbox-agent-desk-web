use super::exec_confirm::authz_block;
use super::exec_edge::{owner_agentic_plan_from_input, read_edge_result};
use super::*;

use desk_agent_protocol::authz::ExecAdmissionPolicy;
use desk_agent_protocol::edge_exec::SecretValues;
use desk_agent_protocol::exec::{ApprovalExemption, ExecAuthorization, ExecIoMode, ExecShellKind};

const REF: &str = "abcdefghijklmnop";
const OTHER: &str = "qrstuvwxyz234567";
const VALUE: &str = "sk-private-value";

fn secrets(refs: &[&str]) -> SecretValues {
    SecretValues(
        refs.iter()
            .map(|reference| (reference.to_string(), VALUE.to_owned()))
            .collect(),
    )
}

fn input(shell: &str, command: &str) -> desk_agent_protocol::ExecInput {
    desk_agent_protocol::ExecInput {
        target: desk_agent_protocol::ExecTarget::Shell {
            shell: shell.into(),
        },
        command: command.into(),
        cwd: None,
        io_mode: ExecIoMode::NonInteractive,
        timeout_ms: 5_000,
        max_stdout_bytes: 0,
        max_stderr_bytes: 0,
        snapshot_roots: Vec::new(),
        sandbox_mode: desk_agent_protocol::exec::ExecSandboxMode::Unrestricted,
        run_mode: desk_agent_protocol::exec::ExecRunMode::Foreground,
    }
}

fn bash_command() -> String {
    format!("curl -H \"Authorization: Bearer <secret:{REF}>\" https://api.example")
}

/// A sealed owner-approved bash plan referencing [`REF`] in its script.
fn bash_plan(request_id: &str) -> ExecPlan {
    owner_agentic_plan_from_input(&input("bash", &bash_command()), request_id)
}

#[test]
fn a_plan_without_secrets_passes_untouched() {
    let plan = owner_agentic_plan_from_input(&input("bash", "echo plain"), "a1");
    assert_eq!(
        pep_secret_checks(&plan, &SecretValues::default(), false),
        None
    );
}

#[test]
fn an_admitted_script_with_its_released_values_passes() {
    let plan = bash_plan("a1");
    assert_eq!(plan.shell, ExecShellKind::Bash);
    assert_eq!(pep_secret_checks(&plan, &secrets(&[REF]), true), None);
    let mut reviewed = plan.clone();
    reviewed.authorization = ExecAuthorization::AiReviewed;
    assert_eq!(pep_secret_checks(&reviewed, &secrets(&[REF]), true), None);

    let powershell = owner_agentic_plan_from_input(
        &input(
            "powershell",
            &format!("Write-Output -InputObject <secret:{REF}>"),
        ),
        "a1",
    );
    assert_eq!(powershell.shell, ExecShellKind::Powershell);
    assert_eq!(pep_secret_checks(&powershell, &secrets(&[REF]), true), None);
}

#[test]
fn the_referenced_and_released_sets_must_be_equal() {
    let plan = bash_plan("a1");
    for released in [secrets(&[]), secrets(&[REF, OTHER]), secrets(&[OTHER])] {
        assert_eq!(
            pep_secret_checks(&plan, &released, true).as_deref(),
            Some("pep_rejected:secret_set_mismatch"),
            "{released:?}"
        );
    }
    // Values released for a script that references none.
    let plain = owner_agentic_plan_from_input(&input("bash", "echo plain"), "a1");
    assert_eq!(
        pep_secret_checks(&plain, &secrets(&[REF]), true).as_deref(),
        Some("pep_rejected:secret_set_mismatch")
    );
}

#[test]
fn a_placeholder_outside_the_script_is_refused() {
    let base = bash_plan("a1");
    let mut in_cwd = base.clone();
    in_cwd.cwd = Some(format!("/home/<secret:{REF}>"));
    let mut in_program = base.clone();
    in_program.program = format!("<secret:{REF}>");
    let mut in_flag = base.clone();
    in_flag.argv.insert(0, format!("--rcfile=<secret:{REF}>"));
    for plan in [in_cwd, in_program, in_flag] {
        assert_eq!(
            pep_secret_checks(&plan, &secrets(&[REF]), true).as_deref(),
            Some("pep_rejected:secret_outside_script")
        );
    }
}

#[test]
fn interactive_native_and_unaccepted_authorizations_are_refused() {
    let base = bash_plan("a1");
    let mut pty = base.clone();
    pty.io_mode = ExecIoMode::Pty {
        initial_rows: 24,
        initial_cols: 80,
    };
    assert_eq!(
        pep_secret_checks(&pty, &secrets(&[REF]), true).as_deref(),
        Some("pep_rejected:secret_interactive")
    );
    let mut native = base.clone();
    native.shell = ExecShellKind::Native;
    assert_eq!(
        pep_secret_checks(&native, &secrets(&[REF]), true).as_deref(),
        Some("pep_rejected:secret_native_command")
    );
    for authorization in [
        ExecAuthorization::ApprovalExemption(ApprovalExemption::CommandTemplate),
        ExecAuthorization::OwnerNoReview(
            desk_agent_protocol::capability_grant::NoReviewGrantProvenance {
                root_conversation_id: "conversation".into(),
                mode_revision: 1,
                confirmation_id: "confirmation".into(),
                decision_event_id: "decision".into(),
            },
        ),
    ] {
        let mut plan = base.clone();
        plan.authorization = authorization;
        assert_eq!(
            pep_secret_checks(&plan, &secrets(&[REF]), true).as_deref(),
            Some("pep_rejected:secret_authorization")
        );
    }
}

#[test]
fn a_script_breaking_the_center_quoting_rules_is_refused() {
    let p = format!("<secret:{REF}>");
    for command in [
        format!("curl -H Authorization:{p} https://api.example"),
        format!("curl -H \"{p}\" https://api.example # note"),
        format!("curl -H \"{p}\" \"$(cat url)\""),
        format!("curl -H \"\\{p}\" https://api.example"),
        format!("cat <<EOF\n\"{p}\"\nEOF"),
    ] {
        let mut plan = bash_plan("a1");
        *plan.argv.last_mut().unwrap() = command.clone();
        assert_eq!(
            pep_secret_checks(&plan, &secrets(&[REF]), true).as_deref(),
            Some("pep_rejected:secret_shell_syntax"),
            "{command}"
        );
    }
}

#[test]
fn a_connection_that_did_not_declare_secrets_is_refused() {
    assert_eq!(
        pep_secret_checks(&bash_plan("a1"), &secrets(&[REF]), false).as_deref(),
        Some("pep_rejected:secrets_not_receivable")
    );
}

fn frame(
    request_id: &str,
    plan: &ExecPlan,
    input: &desk_agent_protocol::ExecInput,
) -> SignalingModel {
    let payload = EdgeExecRequestPayload::Agentic {
        plan: plan.clone(),
        validation_input: input.clone(),
        session_connection_id: None,
        carrier_id: None,
        secrets: secrets(&[REF]),
    };
    SignalingModel::new(
        request_id,
        SignalingType::ExecuteEdgePlan,
        None,
        None,
        Some(serde_json::to_value(&payload).unwrap()),
        None,
    )
}

async fn owner_ctx(
    receives_secrets: bool,
) -> (
    RouterContext,
    broadcast::Receiver<String>,
    tokio::sync::mpsc::UnboundedReceiver<ServiceToWorker>,
) {
    let (mut ctx, rx, ipc_rx) = super::make_ctx_with_attached_supervisor().await;
    ctx.exec_supported = true;
    ctx.receives_secrets = receives_secrets;
    ctx.settings.write().await.ai_policy.exec_enabled = true;
    let mut authz = authz_block(
        vec![desk_agent_protocol::Capability::ShellExecConfirmed],
        vec![],
        desk_agent_protocol::RiskLevel::Critical,
    );
    authz.exec_admission_policy = ExecAdmissionPolicy::OwnerInteractive;
    ctx.inbound_authz = Some(authz);
    (ctx, rx, ipc_rx)
}

/// An admitted plan reaches the worker with its released values beside it;
/// the same frame on a connection that did not declare secrets never does.
#[tokio::test]
async fn released_values_travel_to_the_worker_only_on_a_declared_connection() {
    let input = input("bash", &bash_command());
    let plan = bash_plan("s1");

    let (ctx, _rx, mut ipc_rx) = owner_ctx(true).await;
    handle_edge_exec_request_inbound(&ctx, &frame("s1", &plan, &input))
        .await
        .unwrap();
    match ipc_rx.try_recv().expect("ExecPlan IPC") {
        ServiceToWorker::ExecPlan(payload) => {
            assert_eq!(payload.secrets, secrets(&[REF]));
            assert_eq!(payload.plan.argv.last().unwrap(), &bash_command());
            assert!(!format!("{payload:?}").contains(VALUE));
        }
        other => panic!("expected ExecPlan IPC, got {other:?}"),
    }

    let (ctx, mut rx, mut ipc_rx) = owner_ctx(false).await;
    handle_edge_exec_request_inbound(&ctx, &frame("s2", &bash_plan("s2"), &input))
        .await
        .unwrap();
    assert!(ipc_rx.try_recv().is_err());
    assert!(matches!(
        read_edge_result(&mut rx).disposition,
        EdgeExecDisposition::RejectedBeforeDispatch { error }
            if error.message == "pep_rejected:secrets_not_receivable"
    ));
}

/// A template exemption never releases a value: the device refuses it even
/// for the owner's own command.
#[tokio::test]
async fn an_exempt_plan_with_secrets_is_refused_on_the_device() {
    let input = input("bash", &bash_command());
    let mut plan = bash_plan("s3");
    plan.authorization = ExecAuthorization::ApprovalExemption(ApprovalExemption::CommandTemplate);
    let (ctx, mut rx, mut ipc_rx) = owner_ctx(true).await;
    handle_edge_exec_request_inbound(&ctx, &frame("s3", &plan, &input))
        .await
        .unwrap();
    assert!(ipc_rx.try_recv().is_err());
    assert!(matches!(
        read_edge_result(&mut rx).disposition,
        EdgeExecDisposition::RejectedBeforeDispatch { error }
            if error.message == "pep_rejected:secret_authorization"
    ));
}

/// A malformed frame's receipt names the decode failure, never a value.
#[tokio::test]
async fn a_malformed_frame_receipt_carries_no_value() {
    let input = input("bash", &bash_command());
    let plan = bash_plan("s4");
    let mut data = serde_json::to_value(EdgeExecRequestPayload::Agentic {
        plan,
        validation_input: input,
        session_connection_id: None,
        carrier_id: None,
        secrets: SecretValues::default(),
    })
    .unwrap();
    data["secrets"] = serde_json::Value::from(VALUE);
    let model = SignalingModel::new(
        "s4",
        SignalingType::ExecuteEdgePlan,
        None,
        None,
        Some(data),
        None,
    );
    let (ctx, mut rx, mut ipc_rx) = owner_ctx(true).await;
    handle_edge_exec_request_inbound(&ctx, &model)
        .await
        .unwrap();
    assert!(ipc_rx.try_recv().is_err());
    match read_edge_result(&mut rx).disposition {
        EdgeExecDisposition::RejectedBeforeDispatch { error } => {
            assert!(
                error
                    .message
                    .starts_with("pep_rejected:malformed_plan:data error"),
                "{}",
                error.message
            );
            assert!(!error.message.contains(VALUE), "{}", error.message);
        }
        other => panic!("expected a rejection, got {other:?}"),
    }
}
