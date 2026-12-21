//! A targeted observation may follow a submitted toggle in the active turn.
//! Keep it separate from the immutable write result and from model tool calls.
use super::*;
use crate::chat::ToolCall;
use desk_agent_protocol::computer_use::{ComputerActionKind, ObjectRef, UiSemanticAction};
use desk_agent_protocol::{OperationOutput, ReadContextOutput};
use serde_json::{Value, json};

struct Observation {
    receipt: String,
    target: ObjectRef,
    desired: bool,
    device: String,
    call: ToolCall,
}

fn submitted(text: &str) -> bool {
    serde_json::from_str::<Value>(text).is_ok_and(|value| {
        value["status"] == "completed"
            && value["completed_steps"] == 1
            && value["toggle"]["submitted"] == true
            && value["toggle"]["already_satisfied"] == false
            && value["toggle"]["native_readback"] == false
    })
}

fn candidate(session: &PersistedAgentSession, message_id: &str) -> Option<Observation> {
    let message = session
        .conversation
        .iter()
        .rev()
        .find(|m| m.message_id == message_id)?;
    if message.tool_status != Some(ToolStatus::Unverified)
        || !matches!(message.role, ChatRole::Tool | ChatRole::UntrustedOutput)
    {
        return None;
    }
    let result = message.trusted_tool_result();
    let source = result.data_envelope.as_ref()?;
    if source.provenance.source_tool_name != "execute_ui_actions" || !submitted(&result.text) {
        return None;
    }
    // The host-issued receipt id binds work, execution, attempt and result.
    let receipt = &source.envelope_id;
    let key = receipt.strip_prefix("action-result-")?;
    let original = result.tool_call_id.as_deref()?;
    let device = source
        .provenance
        .source_object_id
        .as_deref()?
        .strip_suffix(original)?
        .strip_suffix(':')?;
    let recorded = session
        .conversation
        .iter()
        .rev()
        .flat_map(|m| &m.tool_calls)
        .find(|c| c.id == original && c.name == "execute_ui_actions")?;
    let mut args: Value = serde_json::from_str(&recorded.arguments_json).ok()?;
    args.as_object_mut()?.remove("target_ref");
    let original = ToolCall {
        id: original.into(),
        name: recorded.name.clone(),
        arguments_json: args.to_string(),
    };
    let resolved = crate::ui_model_ids::resolve_recorded_call(&original, session).ok()?;
    let steps = crate::application_batch::actions(&resolved).ok()?;
    let [step] = steps.as_slice() else {
        return None;
    };
    let ComputerActionKind::UiInApplication {
        action: UiSemanticAction::Toggle { desired },
        ..
    } = &step.action
    else {
        return None;
    };
    if !session.ui_references.desktop_observed(&step.target, device) {
        return None;
    }
    let name = crate::tool_names::INSPECT_DESKTOP_UI;
    let mut input = json!({"element_id":step.target.token,"element_only":true});
    let canonical =
        crate::permission_tools::canonical_tool_permission_input_json(name, input.clone()).ok()?;
    let selected = session.uses_request_device_tools();
    if selected {
        let target = session
            .agent_request_targets()?
            .iter()
            .find(|target| target.device_id == device)?;
        input["target_ref"] = json!(target.reference);
    } else if device != session.device_id {
        return None;
    }
    // Avoid charging an optional tool for an absent grant. The host consumes
    // and rechecks the exact grant independently under its live lease.
    if !session.permission_requests.iter().any(|request| {
        matches!(
            request.state,
            crate::dynamic_run::PermissionRequestState::Approved
                | crate::dynamic_run::PermissionRequestState::PartiallyApproved
        ) && request.input_revision <= session.input_revision
            && (!selected
                || request
                    .selected_device_target()
                    .is_some_and(|target| target.device_id == device))
            && request.items.iter().any(|item| {
                item.tool_name == name
                    && item.canonical_input_json.as_deref() == Some(&canonical)
                    && (request.state == crate::dynamic_run::PermissionRequestState::Approved
                        || session.permission_decisions.iter().any(|decision| {
                            decision.request_id == request.request_id
                                && decision.items.iter().any(|outcome| {
                                    outcome.item_id == item.item_id && outcome.approved
                                })
                        }))
            })
    }) {
        return None;
    }
    Some(Observation {
        receipt: receipt.clone(),
        target: step.target.clone(),
        desired: *desired,
        device: device.into(),
        call: ToolCall {
            id: format!("toggle-readback-{key}"),
            name: name.into(),
            arguments_json: input.to_string(),
        },
    })
}

fn verdict(output: &str, target: &ObjectRef, desired: bool) -> Option<bool> {
    let OperationOutput::ReadContext(ReadContextOutput::DesktopUiInspect(ui)) =
        crate::ui_model_output::deserialize(output).ok()?
    else {
        return None;
    };
    let [node] = ui.nodes.as_slice() else {
        return None;
    };
    if ui.truncated || node.is_protected || &node.object_ref != target || ui.wait.is_some() {
        return None;
    }
    node.toggle_state.map(|state| state == desired)
}

async fn observe(
    deps: &LoopDeps<'_>,
    session: &PersistedAgentSession,
    turn: &str,
    plan: &Observation,
) -> Option<(DataEnvelope, Option<bool>)> {
    let call = &plan.call;
    call_budget::charge_tool(deps, session, turn, call)
        .await
        .ok()?;
    let outcome = if session.uses_request_device_tools() {
        deps.tools.run_request_device_read(session, call).await
    } else {
        if deps.tools.read_requires_version(call) {
            return None;
        }
        let ctx = ExecContext {
            agent_turn_fence: crate::action_turn_fence::AgentTurnFence::for_device(
                session,
                &plan.device,
            )
            .ok()?,
            conversation_id: session.conversation_id.clone(),
            turn_id: turn.into(),
            tool_call_id: call.id.clone(),
            actor_id: session.actor_id.clone(),
            policy_revision: session.policy_revision,
            scope: session.scope_snapshot.clone(),
            connection_id: session.active_control_connection_id.clone(),
        };
        deps.tools
            .run_read_versioned(call, &ctx, None)
            .await
            .outcome
    };
    let ReadOutcome::Completed {
        output,
        ok: true,
        event_id: None,
        data_envelope,
        background_task: None,
    } = outcome.ok()?
    else {
        return None;
    };
    let label = match data_envelope {
        Some(label) => label,
        None => deps.tools.read_data_envelope(call, &output).ok()??,
    };
    if label.provenance.source_tool_name != call.name
        || label.provenance.source_object_id.as_deref()
            != Some(&format!("{}:{}", plan.device, call.id))
    {
        return None;
    }
    Some((label, verdict(&output.content, &plan.target, plan.desired)))
}

pub(super) async fn consume(
    deps: &LoopDeps<'_>,
    session: &mut PersistedAgentSession,
    turn: &str,
    first: bool,
) -> Result<(), AgentError> {
    let message = session.ui_references.current_receipt().or_else(|| {
        if !first
            || !matches!(
                session.trigger_origin,
                TriggerOrigin::WorkContinuation | TriggerOrigin::WorkCompletion { .. }
            )
        {
            return None;
        }
        let trigger = session.earliest_pending_trigger()?;
        trigger
            .is_current(session)
            .then(|| trigger.event_id.clone())
    });
    let Some(message) = message else {
        return Ok(());
    };
    let Some(plan) = candidate(session, &message) else {
        return Ok(());
    };
    if !session
        .ui_references
        .claim_readback(&message, &plan.receipt)
    {
        return Ok(());
    }
    // Persist the no-retry boundary before the independent exact read claim.
    // Loss of the turn here or after dispatch never schedules another read.
    deps.session_seam.save(session).await?;
    if let Some((source, matched)) =
        crate::future::phase(|| observe(deps, session, turn, &plan)).await
    {
        session
            .ui_references
            .record_readback(&plan.receipt, source, matched);
        deps.session_seam.save(session).await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_a_current_exact_grant_selects_the_original_toggle_for_readback() {
        use crate::model_message_labels::{ReadResultLabel, read_result_envelope};
        let mut session = PersistedAgentSession::new(
            "run",
            "owner",
            "device",
            1,
            desk_agent_protocol::AgentScope {
                granted: vec![],
                expires_at: None,
                policy_name: None,
            },
            "2026-08-30T00:00:00Z",
        );
        session.surface = AgentSessionSurface::AiAgent;
        session.input_revision = 1;
        session.begin_focus_epoch(1, Vec::new()).unwrap();
        session
            .bind_agent_request_targets(vec!["device".into()])
            .unwrap();
        let registry = crate::ai_agent::ai_agent_provider_registry();
        let inspect = ToolCall {
            id: "observe".into(),
            name: "inspect_desktop_ui".into(),
            arguments_json: r#"{"queries":["toggle"]}"#.into(),
        };
        let app = json!({"object_kind":"application","token":"app","snapshot_id":"generation","expires_at":""});
        let element = json!({"object_kind":"ui_element","token":"element","snapshot_id":"generation","expires_at":""});
        let observation=crate::seam::ToolRunOutput{ui_retirements: vec![],
            authorization:None,directory_registration:false,format:crate::seam::ToolOutputFormat::Json,image_data_url:None,document_preview:None,
            content:json!({"ReadContext":{"DesktopUiInspect":{"application_token":"app","nodes":[{"object_ref":app,"name":"Settings"},{"object_ref":element,"enabled":true,"is_protected":false,"supported_actions":["toggle"]}]}}}).to_string()
        };
        let mut label = read_result_envelope(
            &registry,
            &inspect,
            &observation,
            ReadResultLabel {
                envelope_id: "read".into(),
                observation_id: "observed".into(),
                source_object_id: Some("device:observe".into()),
                observed_at_unix_ms: 1,
            },
        )
        .unwrap();
        let mut result = ChatMessage::tool_result("observed", "observe", observation.content)
            .with_tool_status(ToolStatus::Completed);
        result.set_label(Some(label.clone()));
        session.conversation.push(ChatMessage::agent_tool_calls(
            "original",
            "",
            vec![inspect.to_ref()],
        ));
        session.conversation.push(result);
        session
            .ui_references
            .observe(&session.conversation)
            .unwrap();
        let write=ToolCall{id:"write".into(),name:"execute_ui_actions".into(),arguments_json:json!({"application_id":"a1","steps":[{"element_id":"e1","action":{"kind":"toggle","params":{"desired":true}}}]}).to_string()};
        session.conversation.push(ChatMessage::agent_tool_calls(
            "model",
            "",
            vec![write.to_ref()],
        ));
        let receipt = json!({"status":"completed","completed_steps":1,"toggle":{"already_satisfied":false,"submitted":true,"native_readback":false}});
        let mut message = ChatMessage::tool_result("completed", "write", receipt.to_string())
            .with_tool_status(ToolStatus::Unverified);
        label.envelope_id = "action-result-receipt".into();
        label.provenance.source_tool_name = write.name;
        label.provenance.source_object_id = Some("device:write".into());
        message.set_label(Some(label));
        session.conversation.push(message);
        assert!(candidate(&session, "completed").is_none());
        let read = json!({"element_id":"element","element_only":true});
        let mut request=crate::permission_tools::build_permission_request(&ToolCall{
            id:"proposal".into(),name:crate::permission_tools::REQUEST_CAPABILITY_GRANTS_TOOL_NAME.into(),
            arguments_json:json!({"items":[{"item_id":"read","tool_name":"inspect_desktop_ui","exact_input":read,"reason":"Read switch"}]}).to_string()
        },&registry,"proposal".into(),1,"2026-08-30T00:00:00Z".into()).unwrap();
        request.state = crate::dynamic_run::PermissionRequestState::Approved;
        request.items[0].selected_device_target =
            Some(crate::request_devices::SelectedDeviceTarget {
                device_id: "device".into(),
                target_ref: "device".into(),
                connection_id: "host".into(),
                readiness_revision: 7,
            });
        session.permission_requests.push(request);
        let plan =
            candidate(&session, "completed").expect("the independent exact read is eligible");
        let input: Value = serde_json::from_str(&plan.call.arguments_json).unwrap();
        assert!(plan.desired);
        assert_eq!(input["element_id"], "element");
        assert_eq!(input["element_only"], true);
        assert!(input.get("wait").is_none());
        session.permission_requests[0].state =
            crate::dynamic_run::PermissionRequestState::PartiallyApproved;
        assert!(candidate(&session, "completed").is_none());
        session.permission_requests[0].state = crate::dynamic_run::PermissionRequestState::Approved;
        session.permission_requests[0].items[0].canonical_input_json = None;
        assert!(candidate(&session, "completed").is_none());
    }

    #[test]
    fn verification_uses_only_a_single_same_identity_typed_unprotected_observation() {
        use desk_agent_protocol::computer_use::*;
        let target = ObjectRef {
            token: "original".into(),
            snapshot_id: "generation".into(),
            object_kind: ObjectKind::UiElement,
            expires_at: String::new(),
        };
        let mut result = json!({"ReadContext":{"DesktopUiInspect":{
            "adapter":{"kind":"macos_accessibility","version":"1"},
            "snapshot_id":"readback","truncated":false,"nodes":[{
                "object_ref":target,"location":{"status":"unavailable"},"role":"AXCheckBox",
                "enabled":true,"is_protected":false,"name":"on","value":"true","supported_actions":["toggle"]
            }]
        }}});
        let check = |input: &Value| verdict(&input.to_string(), &target, true);
        assert_eq!(check(&result), None);
        result["ReadContext"]["DesktopUiInspect"]["nodes"][0]["toggle_state"] = json!(false);
        assert_eq!(check(&result), Some(false));
        result["ReadContext"]["DesktopUiInspect"]["nodes"][0]["toggle_state"] = json!(true);
        assert_eq!(check(&result), Some(true));
        for (pointer, replacement) in [
            ("is_protected", json!(true)),
            (
                "object_ref",
                json!({"token":"original","snapshot_id":"new-generation","object_kind":"ui_element","expires_at":""}),
            ),
        ] {
            let mut stale = result.clone();
            stale["ReadContext"]["DesktopUiInspect"]["nodes"][0][pointer] = replacement;
            assert_eq!(check(&stale), None);
        }
        result["ReadContext"]["DesktopUiInspect"]["truncated"] = json!(true);
        assert_eq!(check(&result), None);
    }

    #[test]
    fn only_a_submitted_single_toggle_without_native_readback_is_eligible() {
        let mut receipt = json!({"status":"completed","completed_steps":1,"toggle":{"submitted":true,"already_satisfied":false,"native_readback":false}});
        assert!(submitted(&receipt.to_string()));
        for field in ["already_satisfied", "native_readback"] {
            receipt["toggle"][field] = json!(true);
            assert!(!submitted(&receipt.to_string()));
            receipt["toggle"][field] = json!(false);
        }
        receipt["completed_steps"] = json!(2);
        assert!(!submitted(&receipt.to_string()));
        assert!(!submitted("toggle submitted"));
    }
}
