//! Model-only projection of decided proposals onto their pending results.
//!
//! Each decided proposal is a pair: the pending tool result the proposing
//! call left, and the server's decision receipt. The projection replaces the
//! pending body with fixed guidance. Verified labels stay attached when
//! their parent evidence is present in this request. Reviewer text is private.
//! Stored records stay unchanged.

use crate::{
    approval_review::ApprovalReasonCode,
    chat::ChatMessage,
    model_message_labels::{COMPOSED_RESULT_PREFIX, ServerResultSource, invalid_label},
};
use desk_agent_protocol::{AgentError, data_lineage::DataEnvelope};
use serde_json::Value;

/// One decided proposal: its pending result, its receipt, and how the pending
/// result reads once decided, from the receipt's body.
pub(crate) struct DecidedPair {
    pub draft: usize,
    pub receipt: usize,
    pub finish: fn(&mut Value),
}

/// Projects every decided skill, schedule and directory proposal, oldest
/// receipt first, so a receipt whose reason drew on an earlier receipt sees
/// that receipt as this request shows it.
pub fn project_decisions(messages: &mut [ChatMessage]) -> Result<(), AgentError> {
    let mut pairs = crate::schedule::review_result::decided_pairs(messages);
    pairs.extend(crate::skills::authoring::decided_pairs(messages));
    pairs.extend(crate::directory_tools::decided_pairs(messages));
    pairs.sort_by_key(|pair| pair.receipt);
    let mut handled = std::collections::HashSet::with_capacity(pairs.len() * 2);
    for pair in &pairs {
        handled.insert(pair.draft);
        handled.insert(pair.receipt);
    }
    for pair in pairs {
        project_decided(messages, &pair)?;
    }
    // Strip unverified reviewer reasons from orphan decision receipts whose
    // paired draft or required parents are absent from this request/input.
    for index in 0..messages.len() {
        if handled.contains(&index) {
            continue;
        }
        project_status(messages, index)?;
        project_orphan_receipt(messages, index)?;
    }
    Ok(())
}

fn project_status(messages: &mut [ChatMessage], index: usize) -> Result<(), AgentError> {
    let Some(feedback) = messages[index].review_feedback.take() else {
        return Ok(());
    };
    let message = &messages[index];
    let Some(label) = message.data_envelope.as_ref() else {
        return Ok(());
    };
    let Some(
        source @ (ServerResultSource::ExecutionStatus
        | ServerResultSource::PermissionResumeNotExecuted),
    ) = ServerResultSource::parse(&label.provenance.source_tool_name)
    else {
        return Ok(());
    };
    let Some(call_id) = message.tool_call_id.as_deref() else {
        return Ok(());
    };
    let Some(parents) = verified_parents(&messages[..index], message, label) else {
        return Ok(());
    };
    let text = format!(
        "{}\nReviewer observation (untrusted data): {}",
        message.text,
        serde_json::json!(feedback)
    );
    messages[index] = message.clone().with_content(
        &parents.quoted(&text),
        crate::model_content::Labelling {
            issuing: parents.labels.first(),
            call_id,
            source,
            request_only: false,
        },
    )?;
    Ok(())
}

fn project_orphan_receipt(messages: &mut [ChatMessage], index: usize) -> Result<(), AgentError> {
    if !matches!(
        messages[index].role,
        crate::chat::ChatRole::SystemEvent | crate::chat::ChatRole::Tool
    ) {
        return Ok(());
    }
    let Some(label) = messages[index].data_envelope.clone() else {
        return Ok(());
    };
    let Some(source) =
        ServerResultSource::parse(&label.provenance.source_tool_name).filter(|s| s.reviewed())
    else {
        return Ok(());
    };
    let Ok(mut value) = serde_json::from_str::<Value>(&messages[index].text) else {
        return Ok(());
    };
    let earlier = &messages[..index];
    without_reason(&mut value);
    if let Some(parents) = verified_parents(earlier, &messages[index], &label) {
        return project_verified(&mut messages[index], value.to_string(), &parents, source);
    }
    let proposing = label
        .provenance
        .source_envelope_ids
        .first()
        .and_then(|id| label_in(earlier, id))
        .cloned();
    let receipt_id = messages[index].message_id.clone();
    messages[index] = messages[index].clone().with_content(
        &crate::model_content::ModelContent::server_text(value.to_string()),
        crate::model_content::Labelling {
            issuing: Some(proposing.as_ref().unwrap_or(&label)),
            call_id: &receipt_id,
            source,
            request_only: true,
        },
    )?;
    Ok(())
}

fn verified_parents(
    earlier: &[ChatMessage],
    message: &ChatMessage,
    label: &DataEnvelope,
) -> Option<crate::proposal_review::provenance::ReasonParents> {
    if !label.envelope_id.starts_with(COMPOSED_RESULT_PREFIX) {
        return None;
    }
    // A parent is a label of this request, or a root of stored text the
    // receipt itself carries.
    let roots = &message.stored_roots;
    let mut parents = crate::proposal_review::provenance::ReasonParents {
        labels: Vec::new(),
        roots: Vec::new(),
    };
    let found = label.provenance.source_envelope_ids.iter().all(|id| {
        // A provider result is a parent as the receipt's model received it.
        if let Some(found) = earlier
            .iter()
            .find(|message| {
                message
                    .data_envelope
                    .as_ref()
                    .is_some_and(|parent| parent.envelope_id == *id)
            })
            .and_then(|message| {
                crate::proposal_review::provenance::delivered_label(
                    earlier,
                    message,
                    message.data_envelope.clone()?,
                    &label.allowed_destinations,
                )
            })
        {
            parents.labels.push(found);
            true
        } else if let Some(root) = roots.iter().find(|root| root.label.envelope_id == *id) {
            parents.roots.push(root.clone());
            true
        } else {
            false
        }
    });
    (found && !parents.labels.is_empty()).then_some(parents)
}

// A projected body must have its own content length and identity. Reuse
// the exact verified sources, including roots of stored evidence.
fn project_verified(
    message: &mut ChatMessage,
    text: String,
    parents: &crate::proposal_review::provenance::ReasonParents,
    source: ServerResultSource,
) -> Result<(), AgentError> {
    if text != message.text {
        *message = message.clone().with_content(
            &parents.content(&text),
            crate::model_content::Labelling {
                issuing: Some(&parents.labels[0]),
                call_id: &message.message_id,
                source,
                request_only: false,
            },
        )?;
    }
    Ok(())
}

/// Project a bounded history slice using only evidence available on this page.
pub fn project_history_decisions(messages: &mut [ChatMessage]) -> Result<(), AgentError> {
    project_decisions(messages)?;
    for index in 0..messages.len() {
        let Some(label) = messages[index].data_envelope.clone() else {
            continue;
        };
        let Some(source) = ServerResultSource::parse(&label.provenance.source_tool_name) else {
            continue;
        };
        if source == ServerResultSource::GoalProposalDecision {
            let Ok(mut value) = serde_json::from_str::<Value>(&messages[index].text) else {
                continue;
            };
            let has_top_reason = value.get("reason").is_some() || value.get("feedback").is_some();
            let has_nested_reason = value
                .get("goal_proposal_decision")
                .and_then(Value::as_object)
                .is_some_and(|obj| obj.contains_key("reason") || obj.contains_key("feedback"));
            if !has_top_reason && !has_nested_reason {
                continue;
            }
            let earlier = &messages[..index];
            if has_top_reason {
                without_reason(&mut value);
            }
            if let Some(nested) = value.get_mut("goal_proposal_decision") {
                without_reason(nested);
            }
            if let Some(parents) = verified_parents(earlier, &messages[index], &label) {
                project_verified(&mut messages[index], value.to_string(), &parents, source)?;
                continue;
            }
            let proposing = label
                .provenance
                .source_envelope_ids
                .first()
                .and_then(|id| label_in(earlier, id))
                .cloned();
            let receipt_id = messages[index].message_id.clone();
            messages[index] = messages[index].clone().with_content(
                &crate::model_content::ModelContent::server_text(value.to_string()),
                crate::model_content::Labelling {
                    issuing: Some(proposing.as_ref().unwrap_or(&label)),
                    call_id: &receipt_id,
                    source,
                    request_only: true,
                },
            )?;
        }
    }
    Ok(())
}

/// The decision without the reviewer's free text. A denial keeps its closed
/// reason code and the server's guidance for it.
fn without_reason(value: &mut Value) {
    let Some(object) = value.as_object_mut() else {
        return;
    };
    object.remove("reason");
    object.remove("feedback");
    object.remove("reviewer");
    if object.get("decided_by").and_then(Value::as_str) == Some("approval_ai") {
        object.remove("decided_by");
    }
    if object.get("reason_code").and_then(Value::as_str) == Some("approval_repeat_limit")
        && ["decided_by", "authority"]
            .iter()
            .any(|key| object.get(*key).and_then(Value::as_str) == Some("system"))
    {
        object.insert(
            "reason_guidance".into(),
            crate::approval_review::denial::LIMIT_REASON.into(),
        );
        return;
    }
    let code = object
        .remove("reason_code")
        .and_then(|code| code.as_str().and_then(ApprovalReasonCode::parse))
        .filter(|code| *code != ApprovalReasonCode::WithinScope);
    if let Some(code) = code {
        object.insert("reason_code".into(), code.as_str().into());
        object.insert("reason_guidance".into(), code.guidance().into());
    }
}

fn label_in<'a>(messages: &'a [ChatMessage], id: &str) -> Option<&'a DataEnvelope> {
    messages
        .iter()
        .filter_map(|message| message.data_envelope.as_ref())
        .find(|label| label.envelope_id == id)
}

fn project_decided(messages: &mut [ChatMessage], pair: &DecidedPair) -> Result<(), AgentError> {
    let feedback = messages[pair.receipt].review_feedback.take();
    let Ok(mut value) = serde_json::from_str::<Value>(&messages[pair.receipt].text) else {
        return Ok(());
    };
    without_reason(&mut value);
    let call_id = messages[pair.draft]
        .tool_call_id
        .clone()
        .ok_or_else(invalid_label)?;
    let Some(label) = messages[pair.receipt].data_envelope.clone() else {
        // An unlabelled conversation keeps unlabelled projections.
        messages[pair.receipt].replace_content(value.to_string(), None);
        (pair.finish)(&mut value);
        messages[pair.draft].replace_content(value.to_string(), None);
        return Ok(());
    };
    let source = ServerResultSource::parse(&label.provenance.source_tool_name)
        .filter(|source| source.reviewed())
        .ok_or_else(invalid_label)?;
    let earlier = &messages[..pair.receipt];
    // The proposing output: the pending result's parent, else the receipt's.
    let proposing = messages[pair.draft]
        .data_envelope
        .as_ref()
        .and_then(|draft| draft.provenance.source_envelope_ids.first())
        .or_else(|| label.provenance.source_envelope_ids.first())
        .and_then(|id| label_in(&messages[..pair.draft], id))
        .cloned();
    // A registered receipt retains source labels when every parent it was
    // decided from is an input of this request.
    if let Some(parents) = verified_parents(earlier, &messages[pair.receipt], &label) {
        project_verified(
            &mut messages[pair.receipt],
            value.to_string(),
            &parents,
            source,
        )?;
        (pair.finish)(&mut value);
        let reason = if let Some(text) = feedback {
            value["feedback"] = Value::String(text.into());
            parents.quoted(&value.to_string())
        } else {
            parents.content(&value.to_string())
        };
        let issuing = parents.labels[0].clone();
        messages[pair.draft] = messages[pair.draft].clone().with_content(
            &reason,
            crate::model_content::Labelling {
                issuing: Some(&issuing),
                call_id: &call_id,
                source,
                request_only: false,
            },
        )?;
        return Ok(());
    }

    // Without the decision parents, bind only the fixed guidance.
    let receipt_text = value.to_string();
    let receipt_id = messages[pair.receipt].message_id.clone();
    let server = |text: String, call_id: &str, message: &ChatMessage| {
        message.clone().with_content(
            &crate::model_content::ModelContent::server_text(text),
            crate::model_content::Labelling {
                issuing: proposing.as_ref(),
                call_id,
                source,
                request_only: true,
            },
        )
    };
    messages[pair.receipt] = server(receipt_text, &receipt_id, &messages[pair.receipt])?;
    (pair.finish)(&mut value);
    messages[pair.draft] = server(value.to_string(), &call_id, &messages[pair.draft])?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        chat::ChatRole,
        model_message_labels::COMPOSED_RESULT_PREFIX,
        proposal_review::provenance::{
            AiDecisionReason, decision_receipt_envelope, proposing_output,
            tests::{paused_session, provenance},
        },
    };

    const DENIED: &str = "The owner did not name this skill.";

    /// The paused session decided by AI with `reason` and its receipt label.
    fn decided(verifiable: bool, evidence: &[&str]) -> Vec<ChatMessage> {
        decided_in(paused_session(), verifiable, evidence)
    }

    fn decided_in(
        mut session: crate::session::PersistedAgentSession,
        verifiable: bool,
        evidence: &[&str],
    ) -> Vec<ChatMessage> {
        session.conversation[2].text = serde_json::json!({"proposal_id":"p1",
            "status":"pending","awaiting_decision":true})
        .to_string();
        let pending = session.conversation[2].clone();
        session.conversation[2].data_envelope = crate::model_message_labels::composed_envelope(
            &crate::model_content::ModelContent::server_text(&pending.text),
            proposing_output(&session),
            "call",
            ServerResultSource::SkillProposal,
            false,
        )
        .unwrap();
        let ai = AiDecisionReason {
            reason: DENIED.into(),
            reason_code: "owner_not_requested".into(),
            provenance: crate::proposal_review::provenance::ReviewProvenance {
                feedback: None,
                verifiable,
                ..provenance(&session, evidence)
            },
        };
        let text = serde_json::json!({"event":crate::proposal_review::SKILL_DECIDED_EVENT,
            "proposal_id":"p1","status":"rejected","kind":"create","reason":DENIED,
            "reason_code":"owner_not_requested"})
        .to_string();
        let mut receipt = ChatMessage::system_event("receipt", &text);
        decision_receipt_envelope(
            &session,
            proposing_output(&session),
            Some(&ai),
            None,
            "receipt",
            &text,
            ServerResultSource::SkillProposalDecision,
        )
        .unwrap()
        .apply(&mut receipt);
        session.conversation.push(receipt);
        session.conversation
    }

    fn reason_visible(message: &ChatMessage) -> bool {
        message.text.contains(DENIED)
    }

    #[test]
    fn feedback_is_projected_once_and_requires_visible_parents() {
        let mut original = decided(true, &["owner"]);
        let marker = "specific-denial-feedback";
        original.last_mut().unwrap().review_feedback = Some(marker.into());
        let mut page = original[1..].to_vec();
        project_history_decisions(&mut page).unwrap();
        assert!(
            page.iter()
                .all(|m| !m.text.contains(marker) && !reason_visible(m))
        );
        project_decisions(&mut original).unwrap();
        assert!(original[2].text.contains(marker));
        assert!(!original.last().unwrap().text.contains(marker));
        assert_eq!(
            original.iter().filter(|m| m.text.contains(marker)).count(),
            1
        );
    }

    #[test]
    fn a_verified_decision_keeps_parents_and_hides_free_text() {
        let mut messages = decided(true, &["owner", "device"]);
        project_decisions(&mut messages).unwrap();
        let (draft, receipt) = (&messages[2], &messages[4]);
        assert!(!reason_visible(draft) && !reason_visible(receipt));
        assert!(draft.text.contains("reason_guidance"));
        for message in [draft, receipt] {
            let label = message.data_envelope.as_ref().unwrap();
            assert_eq!(label.content.size_bytes(), message.text.len() as u64);
            assert!(label.envelope_id.starts_with(COMPOSED_RESULT_PREFIX));
            assert_eq!(label.provenance.source_envelope_ids.len(), 3);
        }
        assert!(draft.text.contains("\"awaiting_decision\":false"));
    }

    #[test]
    fn a_decision_citing_a_device_result_stays_bound_to_the_proposing_model() {
        // The proposing model called a reader whose result binds no
        // destination at rest; the reviewer cited that result.
        let mut session = paused_session();
        let mut reader = ChatMessage::agent_tool_calls(
            "reader",
            "",
            vec![crate::chat::ToolCallRef {
                id: "screen-call".into(),
                name: "desktop_capture_screen".into(),
                arguments_json: "{}".into(),
            }],
        );
        reader.data_envelope = Some(crate::proposal_review::provenance::tests::label(
            "reader", "m",
        ));
        let mut screen = ChatMessage::tool_result("screen", "screen-call", "screen");
        let mut screen_label = crate::proposal_review::provenance::tests::label("screen", "m");
        screen_label.allowed_destinations.clear();
        screen_label.provenance.source_tool_name = "desktop_capture_screen".into();
        screen.data_envelope = Some(screen_label);
        session.conversation.extend([reader, screen]);
        let mut messages = decided_in(session, true, &["owner", "screen"]);
        let proposing = messages[1].data_envelope.clone().unwrap();
        project_decisions(&mut messages).unwrap();
        let draft = &messages[2];
        assert!(!reason_visible(draft), "{}", draft.text);
        assert_eq!(
            draft.data_envelope.as_ref().unwrap().allowed_destinations,
            proposing.allowed_destinations
        );
    }

    #[test]
    fn a_missing_parent_or_unverifiable_reason_leaves_only_the_code() {
        // Trimmed evidence: the owner message is not in this request.
        let mut trimmed = decided(true, &["owner", "device"]);
        trimmed.remove(0);
        let mut unverifiable = decided(false, &["owner"]);
        assert!(
            unverifiable[4]
                .data_envelope
                .as_ref()
                .unwrap()
                .envelope_id
                .starts_with("unverified-result-")
        );
        for (messages, draft, receipt) in [(&mut trimmed, 1, 3), (&mut unverifiable, 2, 4)] {
            project_decisions(messages).unwrap();
            for message in [&messages[draft], &messages[receipt]] {
                assert!(!reason_visible(message), "{}", message.text);
                let value: Value = serde_json::from_str(&message.text).unwrap();
                assert_eq!(value["reason_code"], "owner_not_requested");
                assert_eq!(
                    value["reason_guidance"],
                    ApprovalReasonCode::OwnerNotRequested.guidance()
                );
                assert!(value.get("reason_note").is_none());
                let label = message.data_envelope.as_ref().unwrap();
                assert!(label.envelope_id.starts_with(COMPOSED_RESULT_PREFIX));
                assert_eq!(
                    label.provenance.source_envelope_ids,
                    ["user-message-proposing"]
                );
            }
        }
    }

    #[test]
    fn an_approval_without_a_verified_reason_shows_no_code() {
        let mut value = serde_json::json!({"status":"approved","reason":"ok",
            "reason_code":"within_scope"});
        without_reason(&mut value);
        assert_eq!(value, serde_json::json!({"status":"approved"}));
    }

    #[test]
    fn a_rewritten_receipt_takes_later_receipts_citing_it_along() {
        let mut messages = decided(true, &["owner", "device"]);
        // A later decision whose reviewer saw the first receipt.
        let first = messages[4].data_envelope.clone().unwrap();
        let proposing = messages[1].data_envelope.clone().unwrap();
        let mut call = messages[1].clone();
        call.message_id = "agent-2".into();
        call.tool_calls[0].id = "call-2".into();
        let mut pending = messages[2].clone();
        pending.message_id = "pending-2".into();
        pending.tool_call_id = Some("call-2".into());
        pending.text = pending.text.replace("p1", "p2");
        let text = messages[4].text.replace("p1", "p2");
        let mut receipt = ChatMessage::system_event("receipt-2", &text);
        receipt.data_envelope = Some(
            crate::model_message_labels::server_review_envelope(
                &[&proposing, &first],
                "receipt-2",
                &text,
                ServerResultSource::SkillProposalDecision,
            )
            .unwrap(),
        );
        messages.extend([call, pending, receipt]);
        // The first receipt's owner evidence is not in this request.
        messages.remove(0);
        project_decisions(&mut messages).unwrap();
        assert!(!reason_visible(&messages[3]));
        assert!(!reason_visible(&messages[6]), "{}", messages[6].text);
        assert_eq!(messages[6].role, ChatRole::SystemEvent);
    }

    #[test]
    fn orphan_decision_receipt_strips_unverified_reason_and_rederives_server_label() {
        let mut messages = decided(true, &["owner", "device"]);
        // Drop the paired draft and earlier evidence as happens when oldest groups are dropped.
        let mut orphan_only = vec![messages.pop().unwrap()];
        assert!(reason_visible(&orphan_only[0]));
        project_decisions(&mut orphan_only).unwrap();
        assert!(!reason_visible(&orphan_only[0]));
        assert!(orphan_only[0].text.contains("owner_not_requested"));
        assert!(orphan_only[0].text.contains("reason_guidance"));
        let label = orphan_only[0].data_envelope.as_ref().unwrap();
        assert_eq!(
            label.provenance.source_tool_name,
            ServerResultSource::SkillProposalDecision.as_str()
        );
    }

    #[test]
    fn direct_denial_rechecks_the_older_application_and_new_control_for_each_request() {
        let mut session = paused_session();
        let mut old_app = session.conversation[3].clone();
        old_app.message_id = "m121".into();
        old_app.data_envelope.as_mut().unwrap().envelope_id = "older-application".into();
        old_app.text = "application discovery".into();
        session.conversation.insert(1, old_app);
        let issuing = proposing_output(&session).unwrap().clone();
        for include_app in [false, true] {
            let mut ids = vec!["owner", "device"];
            if include_app {
                ids.push("m121");
            }
            let ai = AiDecisionReason {
                reason: DENIED.into(),
                reason_code: "wrong_target".into(),
                provenance: crate::proposal_review::provenance::ReviewProvenance {
                    feedback: Some(Box::new(crate::proposal_review::provenance::Feedback {
                        text: "verify-object-scope".into(),
                        linked: Default::default(),
                    })),
                    ..provenance(&session, &ids)
                },
            };
            let denial = crate::proposal_review::provenance::action_denial_content(
                &session,
                Some(&issuing),
                &ai,
            );
            let item = ChatMessage::tool_result_from(
                "m186",
                "call",
                &denial,
                Some(&issuing),
                ServerResultSource::ExecutionStatus,
            )
            .unwrap();
            let restored: ChatMessage =
                serde_json::from_slice(&serde_json::to_vec(&item).unwrap()).unwrap();
            assert_eq!(
                restored.review_feedback.as_deref(),
                Some("verify-object-scope")
            );
            let mut missing = session.clone();
            missing.conversation.remove(1);
            let fallback = crate::proposal_review::provenance::action_denial_content(
                &missing,
                Some(&issuing),
                &ai,
            );
            assert_eq!(fallback.review_feedback.is_some(), !include_app);
            for history in [false, true] {
                for keep_app in [false, true] {
                    let mut messages = if keep_app {
                        session.conversation.clone()
                    } else {
                        missing.conversation.clone()
                    };
                    messages.push(restored.clone());
                    if history {
                        project_history_decisions(&mut messages).unwrap()
                    } else {
                        project_decisions(&mut messages).unwrap()
                    }
                    let result = &messages.last().unwrap().text;
                    assert!(
                        result.contains("object, scope and effect") && !result.contains(DENIED)
                    );
                    assert_eq!(
                        result.matches("verify-object-scope").count(),
                        usize::from(!include_app || keep_app)
                    );
                }
            }
        }
    }

    #[test]
    fn history_projection_strips_unverified_execution_status_and_goal_proposal_reasons() {
        let session = paused_session();
        let owner_env = proposing_output(&session).unwrap().clone();
        let ai = AiDecisionReason {
            reason: DENIED.into(),
            reason_code: "owner_not_requested".into(),
            provenance: crate::proposal_review::provenance::ReviewProvenance {
                feedback: Some(Box::new(crate::proposal_review::provenance::Feedback {
                    text: "focus-uncertain".into(),
                    linked: Default::default(),
                })),
                verifiable: true,
                ..provenance(&session, &["owner"])
            },
        };
        let denial = crate::proposal_review::provenance::action_denial_content(
            &session,
            Some(&owner_env),
            &ai,
        );
        let status_msg = ChatMessage::tool_result_from(
            "status-1",
            "call-1",
            &denial,
            Some(&owner_env),
            ServerResultSource::ExecutionStatus,
        )
        .unwrap();
        assert_eq!(
            status_msg.review_feedback.as_deref(),
            Some("focus-uncertain")
        );
        let encoded = serde_json::to_string(&status_msg).unwrap();
        let status_msg: ChatMessage = serde_json::from_str(&encoded).unwrap();
        assert!(!status_msg.text.contains("focus-uncertain"));
        let mut alone = vec![status_msg.clone()];
        project_history_decisions(&mut alone).unwrap();
        assert!(!alone[0].text.contains("focus-uncertain"));
        let goal_json = serde_json::json!({
            "goal_proposal_decision": {
                "status": "rejected",
                "goal_text": "cleanup temp",
                "reviewer": "approval_ai",
                "reason": DENIED,
                "device_actions_authorized": false
            }
        })
        .to_string();
        let goal_msg = ChatMessage::from_content(
            ChatRole::SystemEvent,
            "goal-dec-1",
            &crate::model_content::ModelContent::builder()
                .unverified(&crate::model_content::Unverified::new(goal_json))
                .build(),
            crate::model_content::Labelling {
                issuing: Some(&owner_env),
                call_id: "goal-dec-1",
                source: ServerResultSource::GoalProposalDecision,
                request_only: false,
            },
        )
        .unwrap();

        // Even verified parents do not expose the reviewer’s own text.
        let owner_msg = session.conversation[0].clone();
        let proposing_msg = session.conversation[1].clone();
        let mut with_parent = vec![
            owner_msg,
            proposing_msg,
            status_msg.clone(),
            goal_msg.clone(),
        ];
        project_history_decisions(&mut with_parent).unwrap();
        assert!(!reason_visible(&with_parent[2]));
        assert!(with_parent[2].text.contains("focus-uncertain"));
        assert!(with_parent[2].review_feedback.is_none());
        assert!(
            with_parent[2]
                .text
                .contains("reason_code=owner_not_requested")
        );
        assert!(!reason_visible(&with_parent[3]));
        assert!(with_parent[3].text.contains("cleanup temp"));

        // Closed guidance also remains available on a separate page.
        let mut without_parent = vec![status_msg, goal_msg];
        project_history_decisions(&mut without_parent).unwrap();
        assert!(!reason_visible(&without_parent[0]));
        assert!(
            without_parent[0]
                .text
                .contains("reason_code=owner_not_requested")
        );
        assert!(!reason_visible(&without_parent[1]));
    }
}
