//! Lifecycle of command exemption records in the persisted session.
use super::*;
use crate::chat::{ChatMessage, ToolCallRef};
use crate::command_confirmation::{COMMAND_TOOL, CommandConfirmation, test_policy};
use desk_agent_protocol::exec::ApprovalExemption;

const TEMPLATE: ApprovalExemption = ApprovalExemption::CommandTemplate;

fn confirmation() -> CommandConfirmation {
    test_policy()
        .prepare(
            &serde_json::to_string(&desk_agent_protocol::exec::CommandDraft {
                schema_version: desk_agent_protocol::exec::COMMAND_DRAFT_SCHEMA_VERSION,
                shell: "bash".into(),
                command: "docker ps".into(),
                cwd: None,
                timeout_ms: Some(30_000),
                run_in_background: false,
                io_mode: desk_agent_protocol::exec::CommandIoMode::NonInteractive,
                sandbox: None,
            })
            .unwrap(),
            1,
        )
        .unwrap()
}

fn session() -> PersistedAgentSession {
    let mut session = PersistedAgentSession::new(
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

fn issue(session: &mut PersistedAgentSession, message: &str, calls: &[&str]) {
    session.conversation.push(ChatMessage::agent_tool_calls(
        message,
        "",
        calls
            .iter()
            .map(|id| ToolCallRef {
                id: (*id).into(),
                name: COMMAND_TOOL.into(),
                arguments_json: "{}".into(),
            })
            .collect(),
    ));
}

fn answer(session: &mut PersistedAgentSession, call: &str) {
    session.conversation.push(ChatMessage::tool_result(
        format!("result-{call}"),
        call,
        String::from("done"),
    ));
}

fn reopened(session: &PersistedAgentSession) -> PersistedAgentSession {
    PersistedAgentSession::decode_json(&session.encode_json_for_storage().unwrap()).unwrap()
}

#[test]
fn a_record_is_keyed_by_its_issuing_message_and_written_once() {
    let mut session = session();
    issue(&mut session, "m1", &["c1"]);
    let frozen = confirmation();
    session.record_command_exemption("c1", TEMPLATE, &frozen);
    let mut changed = frozen.clone();
    changed.policy_version.push('2');
    session.record_command_exemption("c1", TEMPLATE, &changed);
    assert_eq!(session.command_exemptions.len(), 1);
    let record = session.command_exemption("c1").unwrap();
    assert_eq!(record.issuing_message_id, "m1");
    assert_eq!(record.confirmation, frozen);
    // A call of no assistant message gets no record.
    session.record_command_exemption("missing", TEMPLATE, &frozen);
    assert_eq!(session.command_exemptions.len(), 1);
    // The open record survives storage.
    let stored = reopened(&session);
    assert_eq!(stored.command_exemptions, session.command_exemptions);
}

#[test]
fn the_save_that_records_a_result_drops_the_record() {
    let mut session = session();
    issue(&mut session, "m1", &["c1", "c2"]);
    issue(&mut session, "m2", &["c3"]);
    for call in ["c1", "c2", "c3"] {
        session.record_command_exemption(call, TEMPLATE, &confirmation());
    }
    // A host error before any result keeps every record.
    assert_eq!(reopened(&session).command_exemptions.len(), 3);
    answer(&mut session, "c1");
    answer(&mut session, "c3");
    let stored = reopened(&session);
    assert_eq!(
        stored
            .command_exemptions
            .iter()
            .map(|record| record.tool_call_id.as_str())
            .collect::<Vec<_>>(),
        ["c2"]
    );
    answer(&mut session, "c2");
    assert!(reopened(&session).command_exemptions.is_empty());
}

#[test]
fn a_call_id_reused_by_a_later_message_is_not_covered_by_the_old_record() {
    let mut session = session();
    issue(&mut session, "m1", &["c1"]);
    session.record_command_exemption("c1", TEMPLATE, &confirmation());
    issue(&mut session, "m2", &["c1"]);
    assert!(session.command_exemption("c1").is_none());
    // The old record no longer belongs to the call's issuing message.
    assert!(reopened(&session).command_exemptions.is_empty());
}

#[test]
fn decode_rejects_duplicate_and_dangling_records() {
    let mut session = session();
    issue(&mut session, "m1", &["c1"]);
    session.record_command_exemption("c1", TEMPLATE, &confirmation());
    let mut duplicate = session.clone();
    duplicate
        .command_exemptions
        .push(duplicate.command_exemptions[0].clone());
    let mut dangling = session.clone();
    answer(&mut dangling, "c1");
    let mut unknown = session.clone();
    unknown.command_exemptions[0].issuing_message_id = "other".into();
    for invalid in [duplicate, dangling, unknown] {
        let error = PersistedAgentSession::decode_json(&serde_json::to_string(&invalid).unwrap())
            .unwrap_err();
        assert!(error.to_string().contains("command exemption"), "{error}");
    }
    PersistedAgentSession::decode_json(&serde_json::to_string(&session).unwrap()).unwrap();
}
