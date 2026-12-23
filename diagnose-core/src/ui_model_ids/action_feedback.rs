//! A failed preflight stores a fixed correction. Only the ordinary model
//! request may repeat actions from the original, still-visible observation.
use super::*;
use crate::{
    model_content::ToolError,
    model_context::tool_history::{self, Replay},
    model_message_labels::ServerResultSource,
    seam::ModelRequest,
    session::PersistedAgentSession,
};

pub(crate) fn project_action_feedback(
    request: &mut ModelRequest,
    session: &PersistedAgentSession,
    now_ms: u64,
) {
    for index in 0..request.messages.len() {
        if tool_history::name(&request.messages[index])
            == Some(ServerResultSource::UnsupportedUiAction.as_str())
            && let Some(result) = with_actions(request, session, index, now_ms)
        {
            request.messages[index] = result;
        }
    }
}

fn with_actions(
    request: &ModelRequest,
    session: &PersistedAgentSession,
    index: usize,
    now_ms: u64,
) -> Option<ChatMessage> {
    let earlier = &request.messages[..index];
    let message = &request.messages[index];
    let id = message.tool_call_id.as_ref()?;
    let at = earlier
        .iter()
        .rposition(|m| m.role == ChatRole::Assistant)?;
    let issuer = &earlier[at];
    let issuing = issuer.data_envelope.as_ref()?;
    let original = issuer
        .tool_calls
        .iter()
        .find(|c| c.id == *id && c.name == "execute_ui_actions")?;
    let call = ToolCall {
        id: id.clone(),
        name: original.name.clone(),
        arguments_json: original.arguments_json.clone(),
    };
    // Reuse typed resolution, including current device, identity and protection
    // checks. A newer observation cannot be the source of an earlier rejection.
    let failure = resolve_for_step(&call, session, now_ms).err()?;
    let (source, actions) = failure.unsupported?;
    let observation = earlier[..at].iter().find(|m| m.message_id == source)?;
    if !observation.is_tool_evidence()
        || tool_history::name(observation) != Some(crate::tool_names::INSPECT_DESKTOP_UI)
        || !request.result_locators.iter().any(|entry| {
            entry.message_id == source && matches!(entry.replay, Replay::Observation | Replay::Full)
        })
    {
        return None;
    }
    let label = crate::proposal_review::provenance::delivered_label(
        &earlier[..at],
        observation,
        observation.data_envelope.clone()?,
        &issuing.allowed_destinations,
    )?;
    if issuing.allowed_destinations.is_empty()
        || crate::model_egress::envelope_expires_by(
            &label,
            now_ms.saturating_add(crate::model_egress::MODEL_CALL_RETENTION_HEADROOM_MS),
        )
        || !issuing.allowed_destinations.iter().all(|destination| {
            label
                .allowed_destinations
                .iter()
                .any(|other| crate::model_egress::same_recipient(destination, other))
        })
    {
        return None;
    }
    use UiSemanticActionKind::*;
    let names = [
        Invoke,
        Toggle,
        Select,
        SetValue,
        Scroll,
        Focus,
        SetRangeValue,
        SetExpanded,
    ]
    .into_iter()
    .filter(|kind| actions.contains(kind))
    .map(action_name)
    .collect::<Vec<_>>();
    let mut error = failure.error;
    let available = if names.is_empty() {
        "none".to_owned()
    } else {
        names.join(", ")
    };
    error.message.push_str(&format!(
        " Observed actions: {available}. Choose by intended effect."
    ));
    let content = ToolError::sourced(&error, label).describe(&call, Some(issuing));
    crate::model_message_labels::rewritten_result(
        &request.messages,
        index,
        id,
        &content,
        ServerResultSource::UnsupportedUiAction,
    )
    .ok()
}

pub(crate) fn action_name(kind: UiSemanticActionKind) -> &'static str {
    use UiSemanticActionKind::*;
    match kind {
        Invoke => "invoke",
        Toggle => "toggle",
        Select => "select",
        SetValue => "set_value",
        SetRangeValue => "set_range_value",
        SetExpanded => "set_expanded",
        Scroll => "scroll",
        Focus => "focus",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        model_egress::{ModelEgressPolicy, message_content_bytes},
        model_message_labels::model_bound_user_message,
        permission_tools::{REQUEST_CAPABILITY_GRANTS_TOOL_NAME, build_permission_request},
        prompt::ResponseFormatSpec,
    };
    use desk_agent_protocol::agent_event::ToolStatus;

    fn observation() -> PersistedAgentSession {
        let mut session = crate::ai_agent::test_support::personal_session("owner", "run", "device");
        session.conversation = crate::result_model_ids::test_fixtures::evidence(
            "inspect_desktop_ui",
            "inspect",
            json!({}),
            json!({"ReadContext":{"DesktopUiInspect":{
                "application_token":"owner",
                "adapter":{"kind":"macos_accessibility"},
                "nodes":[
                  {"object_ref":{"object_kind":"application","token":"owner","snapshot_id":"generation","expires_at":""}},
                  {"object_ref":{"object_kind":"ui_element","token":"native-target","snapshot_id":"generation","expires_at":""},
                   "enabled":"enabled", "is_protected":false, "name":"pretend +s",
                   "supported_actions":["focus","invoke","toggle","invoke"]}
                ]
            }}}),
        );
        let history = &mut session.conversation;
        history[2].tool_status = Some(ToolStatus::Completed);
        history[2]
            .data_envelope
            .as_mut()
            .unwrap()
            .provenance
            .source_object_id = Some("device:inspect".into());
        history[1].data_envelope = label(&history[1], &history[0]);
        session.observe_references().unwrap();
        session
    }

    fn label(
        message: &ChatMessage,
        owner: &ChatMessage,
    ) -> Option<desk_agent_protocol::data_lineage::DataEnvelope> {
        model_bound_user_message(
            message.message_id.clone(),
            String::from_utf8(message_content_bytes(message).unwrap()).unwrap(),
            owner.data_envelope.as_ref().unwrap().allowed_destinations[0].clone(),
        )
        .unwrap()
        .data_envelope
    }

    fn rejection(session: &mut PersistedAgentSession) -> ModelRequest {
        let call = ToolCall {
            id: "write".into(),
            name: "execute_ui_actions".into(),
            arguments_json: json!({"application_id":"a1","steps":[
                {"element_id":"e1","action":{"kind":"focus"}},
                {"element_id":"e1","action":{"kind":"select"}},
            ]})
            .to_string(),
        };
        let failure = resolve_for_step(&call, session, 1).unwrap_err();
        assert_eq!(
            failure.source(),
            ServerResultSource::UnsupportedUiAction,
            "{failure:?}"
        );
        let mut issuer = ChatMessage::agent_tool_calls("act", "", vec![call.to_ref()]);
        issuer.data_envelope = label(&issuer, &session.conversation[0]);
        let issuing = issuer.data_envelope.as_ref();
        let message = ChatMessage::tool_result_from(
            "invalid",
            &call.id,
            &ToolError::validation(&failure.error).describe(&call, issuing),
            issuing,
            failure.source(),
        )
        .unwrap();
        assert_eq!(message.tool_status, Some(ToolStatus::InvalidInput));
        assert!(
            message
                .text
                .contains("Step 2: Control does not support select")
        );
        assert!(message.text.contains("No steps ran"));
        assert!(!message.text.contains("Observed actions"));
        session.conversation.extend([issuer, message]);
        let mut request =
            ModelRequest::text_only(session.conversation.clone(), ResponseFormatSpec::None);
        request.ui_references = Some(session.ui_references.clone());
        request
    }

    #[test]
    fn only_an_intact_source_can_supplement_a_failed_step() {
        let mut session = observation();
        let base = rejection(&mut session);
        let mut request = base.clone();
        project_action_feedback(&mut request, &session, 1);
        let parents = &request.messages[4]
            .data_envelope
            .as_ref()
            .unwrap()
            .provenance
            .source_envelope_ids;
        assert_eq!(parents.len(), 2);
        for index in [2, 3] {
            assert!(
                parents.contains(
                    &request.messages[index]
                        .data_envelope
                        .as_ref()
                        .unwrap()
                        .envelope_id
                )
            );
        }
        let policy = ModelEgressPolicy {
            destination: request.messages[0]
                .data_envelope
                .as_ref()
                .unwrap()
                .allowed_destinations[0]
                .clone(),
            selected_source_tools: Default::default(),
            export_authorization_id: "agent".into(),
            now_unix_ms: 1,
            byte_cap: 65536,
            permission_resume: false,
        };
        let authorized = policy.authorize_request(request).unwrap();
        let actual = project_request(&authorized.request);
        let text = &actual.messages[4].text;
        assert!(
            text.contains("Observed actions: invoke, toggle, focus."),
            "{text}"
        );
        assert!(!text.contains("native-target") && !text.contains("pretend"));
        assert!(text.len() < 512);
        let fixed = &session.conversation[4].text;
        assert!(!fixed.contains("Observed actions"));
        for case in 0..5 {
            let mut request = base.clone();
            match case {
                0 => {
                    request.messages.drain(1..=2);
                }
                1 => {
                    request.messages[2]
                        .data_envelope
                        .as_mut()
                        .unwrap()
                        .retention
                        .expires_at_unix_ms = Some(1)
                }
                2 => {
                    request.messages[2]
                        .data_envelope
                        .as_mut()
                        .unwrap()
                        .allowed_destinations = vec![
                        desk_agent_protocol::data_lineage::DestinationIdentity::LocalArtifact {
                            workspace_id: "other".into(),
                        },
                    ]
                }
                3 => request.result_locators.clear(),
                _ => {
                    request.result_locators[0].replay = Replay::UiReceipt(
                        crate::model_context::tool_history::UiReceiptReason::Superseded,
                    )
                }
            }
            project_action_feedback(&mut request, &session, 1);
            assert_eq!(&request.messages.last().unwrap().text, fixed, "case {case}");
        }
    }

    #[test]
    fn later_observations_cannot_rewrite_earlier_errors_after_restore() {
        let mut session = observation();
        let base = rejection(&mut session);
        for protected in [false, true] {
            let mut restored: PersistedAgentSession =
                serde_json::from_slice(&serde_json::to_vec(&session).unwrap()).unwrap();
            let mut newer = restored.conversation[1..=2].to_vec();
            newer[0].message_id = "new-observation".into();
            newer[0].tool_calls[0].id = "read-again".into();
            newer[1].tool_call_id = Some("read-again".into());
            newer[1].message_id = "new-receipt".into();
            let mut value: Value = serde_json::from_str(&newer[1].text).unwrap();
            let target = &mut value["ReadContext"]["DesktopUiInspect"]["nodes"][1];
            target["is_protected"] = json!(protected);
            target["supported_actions"] = json!(["focus", "scroll"]);
            newer[1].text = value.to_string();
            restored.conversation.extend(newer);
            restored.observe_references().unwrap();
            let mut request = base.clone();
            request.ui_references = Some(restored.ui_references.clone());
            project_action_feedback(&mut request, &restored, 1);
            assert_eq!(request.messages[4].text, session.conversation[4].text);
        }
    }

    #[test]
    fn native_action_grants_never_preflight_an_exact_control() {
        let session = observation();
        for exact in [false, true] {
            let mut item = json!({"item_id":"act","tool_name":"execute_ui_actions","reason":"Act"});
            if exact {
                item["exact_input"] = json!({"application_id":"a1","steps":[{"element_id":"e1","action":{"kind":"select"}}]});
            } else {
                item["application_scope"] = json!({"application_id":"a1","actions":["select"]});
            }
            let call = ToolCall {
                id: "grant".into(),
                name: REQUEST_CAPABILITY_GRANTS_TOOL_NAME.into(),
                arguments_json: json!({"items":[item]}).to_string(),
            };
            let resolved = resolve_for_step(&call, &session, 1).unwrap();
            let grant = build_permission_request(
                &resolved,
                crate::ai_agent::ai_agent_provider_registry_ref(),
                "g".into(),
                1,
                "now".into(),
            );
            if exact {
                let error = grant.unwrap_err();
                assert!(error.message.contains("never exact_input"), "{error:?}");
                assert!(!error.message.contains("Observed actions"));
            } else {
                grant.unwrap();
            }
        }
    }
}
