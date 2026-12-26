//! Proactively supersede earlier large non-interactive foreground
//! `exec_command` outputs when the same device reruns the exact same
//! normalized command and produces a newer settled result.

use std::collections::{HashMap, HashSet};

use serde_json::Value;

use super::{
    ContextProtectionSet, ModelContextView, PinnedContextPolicy,
    file_latest::ActiveReplacement,
    group_messages_for_policy,
    tool_history::{ACTIVE_LIMIT, Delivery, Replay, SupersededReason, eligible, facts, name},
};
use crate::{
    chat::{ChatMessage, ChatRole, ToolCallRef},
    exec_tools::canonical_exec_shell,
    seam::ModelRequest,
    ui_references::UiReferenceState,
    ui_retirement::device,
};

pub(crate) const MIN_EXEC_SUPERSEDE_BYTES: usize = 2048;

type CommandKey = (
    String,
    &'static str,
    Option<String>,
    String,
    &'static str,
    Option<bool>,
);

fn command_key(message: &ChatMessage, call: &ToolCallRef) -> Option<CommandKey> {
    if message.background_task_id.is_some() {
        return None;
    }
    let dev = device(message)?;
    if dev.is_empty() {
        return None;
    }
    let args: Value = serde_json::from_str(&call.arguments_json).ok()?;
    if args.get("run_in_background").and_then(Value::as_bool) == Some(true) {
        return None;
    }
    let io_mode = match args.get("io_mode").and_then(Value::as_str) {
        None | Some("non_interactive") => "non_interactive",
        _ => return None,
    };
    let shell = match args.get("shell").and_then(Value::as_str) {
        None | Some("auto") => "auto",
        Some(raw) => canonical_exec_shell(raw)?,
    };
    let cwd = args
        .get("cwd")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    let command = args
        .get("command")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())?
        .to_owned();
    let sandbox = args.get("sandbox").and_then(Value::as_bool);
    Some((dev.to_owned(), shell, cwd, command, io_mode, sandbox))
}

#[inline(never)]
pub(crate) fn select(
    view: &mut ModelContextView,
    template: &ModelRequest,
    policy: &PinnedContextPolicy,
    protection: &ContextProtectionSet,
    refs: &UiReferenceState,
    allow_retirement: bool,
) -> Vec<ActiveReplacement> {
    let mut changes = Vec::new();
    if !allow_retirement
        || !view
            .messages
            .iter()
            .any(|m| name(m) == Some("exec_command"))
    {
        return changes;
    }
    let Ok(groups) = group_messages_for_policy(&view.messages, policy) else {
        return changes;
    };
    let locator_ids: HashSet<&str> = template
        .result_locators
        .iter()
        .map(|l| l.message_id.as_str())
        .collect();
    let mut calls: HashMap<&str, &ToolCallRef> = HashMap::new();
    let mut normalized_call_ids: HashSet<&str> = HashSet::new();
    for m in &view.messages {
        if m.role == ChatRole::Assistant {
            for c in &m.tool_calls {
                if c.name == "exec_command" {
                    calls.insert(c.id.as_str(), c);
                }
            }
            for id in m.normalized_inputs.keys() {
                normalized_call_ids.insert(id.as_str());
            }
        }
    }

    let mut latest_by_key: HashMap<CommandKey, &str> = HashMap::new();

    for g in groups.iter().rev() {
        let batch = &view.messages[g.start..g.end];
        let protected = protection.protects_group(batch);
        let mut batch_additions = Vec::new();
        for m in batch
            .iter()
            .rev()
            .filter(|m| name(m) == Some("exec_command"))
        {
            if !eligible(m) || !locator_ids.contains(m.message_id.as_str()) {
                continue;
            }
            let Some(call_id) = m.tool_call_id.as_deref() else {
                continue;
            };
            if normalized_call_ids.contains(call_id) {
                continue;
            }
            let Some(&call) = calls.get(call_id) else {
                continue;
            };
            let Some(key) = command_key(m, call) else {
                continue;
            };
            let delivered = m.sent_model_output.as_ref().is_some_and(|o| o.is_frozen())
                && view.tools.active.contains_key(&m.message_id);
            let previous = view.tools.active.get(&m.message_id).map(|d| &d.replay);

            if !protected
                && delivered
                && m.text.len() >= MIN_EXEC_SUPERSEDE_BYTES
                && !matches!(
                    previous,
                    Some(Replay::Receipt | Replay::UiReceipt(_) | Replay::Superseded(_))
                )
                && let Some(&successor_id) = latest_by_key.get(&key)
            {
                let next = Replay::Superseded(SupersededReason::CommandRerun);
                if facts(m, refs, &next).is_some() {
                    let original = previous.cloned().unwrap_or_default();
                    let can_insert = previous.is_some() || view.tools.active.len() < ACTIVE_LIMIT;
                    if can_insert {
                        view.tools.active.insert(
                            m.message_id.clone(),
                            Delivery {
                                replay: next.clone(),
                                lines: vec![],
                            },
                        );
                        changes.push(ActiveReplacement {
                            old: m.message_id.clone(),
                            successor: successor_id.to_owned(),
                            expanded: false,
                            original,
                            next,
                        });
                        continue;
                    }
                }
            }

            let still_visible = !matches!(
                view.tools.active.get(&m.message_id).map(|d| &d.replay),
                Some(
                    Replay::Receipt
                        | Replay::Prefix(_)
                        | Replay::UiReceipt(_)
                        | Replay::Superseded(_)
                )
            );
            if still_visible {
                batch_additions.push((key, m.message_id.as_str()));
            }
        }
        // Register after finishing the batch so parallel commands do not supersede each other.
        for (key, id) in batch_additions {
            latest_by_key.entry(key).or_insert(id);
        }
    }
    changes
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat::ToolCallRef;

    #[test]
    fn command_key_distinguishes_sandbox_and_excludes_pty_background_and_missing_device() {
        let mut msg = ChatMessage::tool_result("m1", "c1", "{}");
        msg.data_envelope = Some(desk_agent_protocol::data_lineage::DataEnvelope {
            schema_version: desk_agent_protocol::data_lineage::DATA_ENVELOPE_SCHEMA_VERSION,
            envelope_id: "e1".into(),
            content: desk_agent_protocol::data_lineage::ContentRef::ImmutableBlob {
                blob_id: "b1".into(),
                sha256: "0".repeat(64),
                size_bytes: 2,
                media_type: "application/json".into(),
            },
            provenance: desk_agent_protocol::data_lineage::DataProvenance {
                source_provider_id: "p".into(),
                source_tool_name: "exec_command".into(),
                source_object_id: Some("dev1:c1".into()),
                source_envelope_ids: vec![],
            },
            sensitivity: desk_agent_protocol::data_lineage::Sensitivity::Sensitive,
            retention: desk_agent_protocol::data_lineage::RetentionBoundary {
                expires_at_unix_ms: None,
                delete_with_run: true,
            },
            allowed_destinations: vec![],
        });
        let call = |args: &str| ToolCallRef {
            id: "c1".into(),
            name: "exec_command".into(),
            arguments_json: args.into(),
        };
        let k_none = command_key(&msg, &call(r#"{"command":"cargo test"}"#)).unwrap();
        let k_true =
            command_key(&msg, &call(r#"{"command":"cargo test","sandbox":true}"#)).unwrap();
        let k_false =
            command_key(&msg, &call(r#"{"command":"cargo test","sandbox":false}"#)).unwrap();
        assert_ne!(k_none, k_true);
        assert_ne!(k_none, k_false);
        assert_ne!(k_true, k_false);

        let k_reason = command_key(
            &msg,
            &call(r#"{"command":"cargo test","reason":"different","timeout_ms":999}"#),
        )
        .unwrap();
        assert_eq!(k_none, k_reason);

        assert!(command_key(&msg, &call(r#"{"command":"ls","io_mode":"pty"}"#)).is_none());
        assert!(command_key(&msg, &call(r#"{"command":"ls","run_in_background":true}"#)).is_none());

        msg.data_envelope
            .as_mut()
            .unwrap()
            .provenance
            .source_object_id = None;
        assert!(command_key(&msg, &call(r#"{"command":"cargo test"}"#)).is_none());
    }

    #[test]
    fn select_supersedes_older_reruns_and_skips_small_parallel_and_normalized() {
        use desk_agent_protocol::{ExecOutput, ExecOutputStreams, OperationOutput};
        let policy = crate::model_context::PinnedContextPolicy::new(
            crate::replay::SourceContextKey::derive(
                crate::model_profile::WireProtocol::OpenAiChatCompletions,
                "t",
                "m",
                "1",
            ),
            1,
            crate::MIN_MODEL_CONTEXT_TOKENS * 8,
        )
        .unwrap();
        let make_batch = |idx: &str, args: &str, out_len: usize, normalized: bool| {
            let cid = format!("c-{idx}");
            let mid = format!("m-{idx}");
            let mut a = ChatMessage::agent_tool_calls_with_replay(
                format!("a-{idx}"),
                "",
                vec![ToolCallRef {
                    id: cid.clone(),
                    name: "exec_command".into(),
                    arguments_json: args.into(),
                }],
                crate::replay::ReplayDisposition::NotRequired {
                    source_context_key: policy.source_context_key.clone(),
                },
            );
            if normalized {
                a.normalized_inputs.insert(
                    cid.clone(),
                    crate::model_input::lenient::NormalizedInput {
                        original: args.into(),
                        notice: "normalized".into(),
                    },
                );
            }
            let text = serde_json::to_string(&OperationOutput::Exec(ExecOutput {
                started: true,
                exit_code: Some(0),
                termination_signal: None,
                failure: None,
                diagnostics: vec![],
                streams: ExecOutputStreams::Split {
                    stdout: "x".repeat(out_len),
                    stderr: String::new(),
                    stdout_truncated: false,
                    stderr_truncated: false,
                    stdout_total_bytes: out_len as u64,
                    stderr_total_bytes: 0,
                },
                duration_ms: 1,
                redactions: vec![],
                file_changes: None,
            }))
            .unwrap();
            let mut r = ChatMessage::tool_result(mid.clone(), cid.clone(), text.clone());
            r.tool_status = Some(desk_agent_protocol::agent_event::ToolStatus::Completed);
            r.tool_ok = Some(true);
            r.sent_model_output = Some(crate::chat::SentModelOutput::Identical);
            r.data_envelope = Some(desk_agent_protocol::data_lineage::DataEnvelope {
                schema_version: desk_agent_protocol::data_lineage::DATA_ENVELOPE_SCHEMA_VERSION,
                envelope_id: format!("env-{idx}"),
                content: desk_agent_protocol::data_lineage::ContentRef::ImmutableBlob {
                    blob_id: format!("b-{idx}"),
                    sha256: "0".repeat(64),
                    size_bytes: text.len() as u64,
                    media_type: "application/json".into(),
                },
                provenance: desk_agent_protocol::data_lineage::DataProvenance {
                    source_provider_id: "p".into(),
                    source_tool_name: "exec_command".into(),
                    source_object_id: Some(format!("dev1:{cid}")),
                    source_envelope_ids: vec![],
                },
                sensitivity: desk_agent_protocol::data_lineage::Sensitivity::Sensitive,
                retention: desk_agent_protocol::data_lineage::RetentionBoundary {
                    expires_at_unix_ms: None,
                    delete_with_run: true,
                },
                allowed_destinations: vec![],
            });
            (a, r)
        };
        let (a1, r1) = make_batch("1", r#"{"command":"cargo test"}"#, 2500, false);
        let (a2, r2) = make_batch("2", r#"{"command":"cargo test"}"#, 2500, false);
        let (a3, r3) = make_batch("3", r#"{"command":"cargo test"}"#, 512, false);
        let (a4, r4) = make_batch("4", r#"{"command":"cargo test"}"#, 2500, true);
        let (a5, r5) = make_batch("5", r#"{"command":"cargo test"}"#, 2500, false);
        let messages = vec![a1, r1, a2, r2, a3, r3, a4, r4, a5, r5];
        let mut active = std::collections::BTreeMap::new();
        for id in ["m-1", "m-2", "m-3", "m-4", "m-5"] {
            active.insert(
                id.to_owned(),
                Delivery {
                    replay: Replay::Full,
                    lines: vec![],
                },
            );
        }
        let mut view = ModelContextView {
            tools: crate::model_context::tool_history::ToolHistory {
                active,
                files: vec![],
                growth: vec![],
            },
            notice_kind: None,
            messages: messages.clone(),
            policy_key: policy.key(),
            floor_group_head_message_id: None,
            floor_advanced: false,
        };
        let mut template =
            ModelRequest::text_only(messages, crate::prompt::ResponseFormatSpec::None);
        template.result_locators = ["1", "2", "3", "4", "5"]
            .into_iter()
            .map(|i| crate::result_model_ids::ResultLocator {
                message_id: format!("m-{i}"),
                call_id: format!("c-{i}"),
                handoff_id: None,
                replay: Replay::Full,
                literal_pipe: false,
                search: None,
                text_read: None,
                review_evidence: None,
                web_source_ordinals: vec![],
            })
            .collect();
        let changes = select(
            &mut view,
            &template,
            &policy,
            &ContextProtectionSet::default(),
            &UiReferenceState::default(),
            true,
        );
        // m-1 and m-2 superseded by m-5; m-3 (<2048B) and m-4 (normalized) stay Full; m-5 is latest.
        let superseded: HashSet<&str> = changes.iter().map(|c| c.old.as_str()).collect();
        assert_eq!(superseded, HashSet::from(["m-1", "m-2"]));
        assert_eq!(
            view.tools.active["m-1"].replay,
            Replay::Superseded(SupersededReason::CommandRerun)
        );
        assert_eq!(view.tools.active["m-3"].replay, Replay::Full);
        assert_eq!(view.tools.active["m-4"].replay, Replay::Full);
        assert_eq!(view.tools.active["m-5"].replay, Replay::Full);
    }
}
