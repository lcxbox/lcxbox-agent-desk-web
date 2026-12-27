//! A bounded owner-selected read before the first model exchange.
//! The host owns this step. Its durable call group lets the ordinary permission
//! pause and recovery machinery resume it without asking a model to repeat it.
use super::*;
use crate::chat::ToolCall;

pub(super) fn owns(deps: &LoopDeps<'_>, id: &str) -> bool {
    deps.tools.original_read_context().is_some_and(|selection| {
        selection
            .terminal_outputs
            .iter()
            .any(|item| item.attachment_id == id)
    })
}

// Permission status is also a successful tool result. Only the provider's
// receipt bound to this snapshot can satisfy a host-prepared read.
fn read_completed(
    message: &ChatMessage,
    snapshot: &crate::context_attachment::ContextAttachment,
) -> bool {
    let label = match &message.raw_result {
        Some(raw) if raw.restorable => raw.original_envelope.as_ref(),
        Some(_) => return false,
        None => message.data_envelope.as_ref(),
    };
    message.tool_ok == Some(true)
        && message.tool_call_id.as_deref() == Some(&snapshot.attachment_id)
        && label.is_some_and(|label| {
            label.provenance.source_tool_name == crate::tool_names::TERMINAL_READ_OUTPUT
                && label
                    .provenance
                    .source_envelope_ids
                    .contains(&snapshot.envelope.envelope_id)
        })
}

fn unavailable() -> AgentError {
    AgentError {
        kind: AgentErrorKind::PermissionDenied,
        message: "Terminal output could not be read. Refresh the terminal or remove its output and ask again.".into(),
        retryable: false,
        safe_for_model: false,
        error_code: None,
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn prepare<M: FnMut() -> String>(
    deps: &LoopDeps<'_>,
    session: &mut PersistedAgentSession,
    turn_id: &str,
    source: &crate::replay::SourceContextKey,
    authority: Option<&crate::grant_disclosure::GrantDisclosureSnapshot>,
    inventory: Option<&[crate::capability_availability::CapabilityAvailability]>,
    request_devices: &[crate::request_devices::RequestDevice],
    selected_reads: &[(RegisteredTool, bool)],
    permission_candidates: &[RegisteredTool],
    state: &mut phases::LoopState<M>,
    sink: &mut dyn TurnSink,
) -> Result<Option<LoopOutcome>, AgentError> {
    let selection = deps.tools.original_read_context().ok_or_else(unavailable)?;
    let mut outputs: Vec<_> = selection.terminal_outputs.iter().collect();
    outputs.sort_by_key(|item| {
        session
            .conversation
            .iter()
            .position(|m| m.message_id == item.client_request_id)
    });
    for item in outputs {
        let call = ToolCall {
            id: item.attachment_id.clone(),
            name: crate::tool_names::TERMINAL_READ_OUTPUT.into(),
            arguments_json: "{}".into(),
        };
        if let Some(result) = session
            .conversation
            .iter()
            .rev()
            .find(|msg| msg.tool_call_id.as_deref() == Some(&call.id))
        {
            if !read_completed(result, item) {
                for pending in &selection.terminal_outputs {
                    deps.tools
                        .release_terminal_output(&pending.attachment_id)
                        .await;
                }
                return Err(unavailable());
            }
            continue;
        }
        let input = session
            .conversation
            .iter()
            .find(|message| {
                message.message_id == item.client_request_id && message.role == ChatRole::User
            })
            .ok_or_else(unavailable)?;
        let destination = input
            .data_envelope
            .as_ref()
            .and_then(|label| label.allowed_destinations.first())
            .ok_or_else(unavailable)?;
        selection.validate_terminal(session, destination, current_unix_ms(deps.clock)?)?;
        let (tool, callable) = if session.uses_request_device_tools() {
            let (tool, callable) = selected_reads
                .iter()
                .find(|(tool, _)| tool.name() == crate::tool_names::TERMINAL_READ_OUTPUT)
                .ok_or_else(unavailable)?;
            (tool, *callable)
        } else {
            let tool = deps
                .registry
                .iter()
                .chain(deps.capability_permission_candidates)
                .find(|tool| tool.name() == crate::tool_names::TERMINAL_READ_OUTPUT)
                .ok_or_else(unavailable)?;
            (
                tool,
                tool.has_device_capability(&session.scope_snapshot.granted),
            )
        };
        let call = crate::request_devices::infer_single_target(&call, session)?.unwrap_or(call);
        let message_id = (state.mint)();
        let mut step = ChatMessage::agent_tool_calls_with_replay(
            message_id.clone(),
            "Current terminal output",
            vec![call.to_ref()],
            crate::replay::ReplayDisposition::NotRequired {
                source_context_key: source.clone(),
            },
        )
        .with_turn_id(turn_id);
        let bytes =
            crate::model_egress::message_content_bytes(&step).map_err(|e| e.agent_error())?;
        let body = String::from_utf8(bytes).map_err(|_| unavailable())?;
        let label = crate::model_message_labels::named_envelope(
            &crate::model_content::ModelContent::server_text(body),
            input.data_envelope.as_ref(),
            &call.id,
            "terminal_input",
            false,
        )?;
        step.set_label(label.clone());
        ensure_lease_healthy(deps).await?;
        call_budget::charge_tool(deps, session, turn_id, &call).await?;
        session.conversation.push(step);
        deps.session_seam.save(session).await?;
        let context = permission_proposal::ProposalContext {
            authority,
            request_devices,
            selected_reads,
            step_inventory: inventory,
            permission_candidates,
            remaining: &[],
            parent_envelope: label.as_ref(),
            issuing_message_id: &message_id,
            planning: None,
            command_policy: None,
            prior_ui_writes: &[],
        };
        let observation = crate::model_observability::tool::ToolObservation::default();
        let outcome = if callable {
            let resolved = crate::resolved_call::ResolvedCall::plain(call.clone());
            crate::future::boxed(|| {
                read_call::run(
                    deps,
                    session,
                    &resolved,
                    read_call::ReadCall {
                        turn_id,
                        tool,
                        selected_device_read: crate::request_devices::is_selected_read_tool(
                            tool, session,
                        ),
                        selected_browser: false,
                        replay: false,
                    },
                    context,
                    &mut state.mint,
                    &mut state.exact_mismatch_hinted,
                    &observation,
                    &mut state.pending_wait_ends,
                    sink,
                )
            })
            .await?
        } else {
            crate::future::boxed(|| {
                permission_proposal::propose_call(
                    deps,
                    session,
                    &call,
                    context,
                    &mut state.mint,
                    &observation,
                    sink,
                )
            })
            .await?
        };
        if outcome.is_some() {
            return Ok(outcome);
        }
        if !session
            .conversation
            .last()
            .is_some_and(|msg| read_completed(msg, item))
        {
            for pending in &selection.terminal_outputs {
                deps.tools
                    .release_terminal_output(&pending.attachment_id)
                    .await;
            }
            return Err(unavailable());
        }
    }
    Ok(None)
}

#[test]
fn approved_status_cannot_replace_a_terminal_read() {
    use desk_agent_protocol::{
        computer_use::{ObjectKind, ObjectRef},
        data_lineage::DestinationIdentity,
    };
    let reference = ObjectRef {
        token: "original".into(),
        snapshot_id: "worker".into(),
        object_kind: ObjectKind::TerminalOutput,
    };
    let mut input = crate::input_read_context::ReadContextSelection::default();
    assert!(
        input
            .clone()
            .replay_terminal_outputs("message", Some(&reference))
            .is_err()
    );
    input
        .select_terminal(
            &reference,
            "message",
            "conv",
            "actor",
            "device",
            &DestinationIdentity::Model {
                connection_id: "gateway".into(),
                connection_revision: 1,
                model_id: "model".into(),
                profile_revision: 1,
            },
            1000,
        )
        .unwrap();
    let snapshot = &input.terminal_outputs[0];
    let mut status = ChatMessage::tool_result_from(
        "result",
        &snapshot.attachment_id,
        &crate::permission_tools::existing_request_result("permission", "approved").unwrap(),
        Some(&snapshot.envelope),
        crate::model_message_labels::ServerResultSource::PermissionRequestStatus,
    )
    .unwrap();
    status.tool_ok = Some(true);
    assert!(!read_completed(&status, snapshot));
}
