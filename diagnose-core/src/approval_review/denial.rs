//! Demand-scoped identities for throttling. Never use these for authorization.
use super::{ApprovalInputKind, ApprovalReviewCandidate, ApprovalSource};
use crate::{chat::ToolCall, session::PersistedAgentSession};
use desk_agent_protocol::{
    background_input::{BackgroundInputAction, key_code},
    computer_use::ComputerActionKind,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

pub const MAX_REVIEW_DENIALS_PER_ACTION: i64 = 3;
pub const LIMIT_REASON: &str = "Not executed or submitted for review: the same action on this target already received three independent AI denials for this request. Do not repeat it. Ask the owner to clarify the rejected operation if needed.";

#[derive(Debug, PartialEq, Eq)]
pub struct DenialKeys {
    /// Only the reviewed unit is recorded, even for a multi-step batch.
    pub reviewed: String,
    /// A refused standalone step cannot be hidden in a fresh batch.
    pub steps: Vec<String>,
}

impl DenialKeys {
    pub fn for_candidate(
        session: &PersistedAgentSession,
        candidate: &ApprovalReviewCandidate,
    ) -> Self {
        let mut device = candidate.device_id.as_str();
        if let ApprovalSource::PermissionItem { request_id, .. } = &candidate.source
            && let Some(request) = session
                .permission_requests
                .iter()
                .find(|r| r.request_id == *request_id)
        {
            device = crate::permission_grant::permission_device_id(session, request);
        }
        Self::from_action(candidate, &session.review_request_turn_id, device)
    }

    fn from_action(candidate: &ApprovalReviewCandidate, demand: &str, device: &str) -> Self {
        let descriptor: Value =
            serde_json::from_str(&candidate.descriptor_json).expect("validated review descriptor");
        // The terminal reader uses the server-issued attachment id as its item id.
        let terminal = match &candidate.source {
            ApprovalSource::PermissionItem { item_id, .. }
                if candidate.tool_name == "read_terminal_output" =>
            {
                Some(item_id)
            }
            _ => None,
        };
        let prefix = (
            &candidate.owner_id,
            &candidate.conversation_id,
            demand,
            device,
            &candidate.tool_name,
            &descriptor["provider_id"],
            terminal,
        );
        let action: Value =
            serde_json::from_str(&candidate.action_json).expect("validated review action");
        let scope = candidate.input_kind == ApprovalInputKind::Scope;
        if !scope && crate::application_batch::supports(&candidate.tool_name) {
            let input = action.get("exact_input").unwrap_or(&action);
            if let Ok(steps) = crate::application_batch::actions(&ToolCall {
                id: String::new(),
                name: candidate.tool_name.clone(),
                arguments_json: input.to_string(),
            }) {
                let mut keys: Vec<_> = steps
                    .into_iter()
                    .map(|mut step| {
                        if let ComputerActionKind::BackgroundInput {
                            input: BackgroundInputAction::KeyPress { key, modifiers },
                            geometry,
                            ..
                        } = &mut step.action
                        {
                            if let Some(code) = key_code(key) {
                                *key = code.to_string();
                            }
                            modifiers.sort_by_key(|m| *m as u8);
                            *geometry = None;
                        }
                        key((prefix, &step.target, &step.action))
                    })
                    .collect();
                if keys.len() == 1 {
                    return Self {
                        reviewed: keys.pop().unwrap(),
                        steps: Vec::new(),
                    };
                }
                let reviewed = key((prefix, &keys));
                keys.sort_unstable();
                keys.dedup();
                return Self {
                    reviewed,
                    steps: keys,
                };
            }
        }
        // Concrete calls currently exist only for application actions. A plain
        // exact input has the same identity as the corresponding native call,
        // but additional permission or confirmation constraints remain binding.
        if candidate.input_kind == ApprovalInputKind::ExactCall
            && let Some(input) = action.get("exact_input")
            && action.as_object().unwrap().iter().all(|(field, value)| {
                field == "exact_input"
                    || value.is_null()
                    || value.as_array().is_some_and(Vec::is_empty)
            })
        {
            return Self {
                reviewed: key((prefix, false, input)),
                steps: Vec::new(),
            };
        }
        // Extract closed business fields only for sources that carry transient
        // bookkeeping. Unknown inputs retain every frozen target and parameter.
        let business = match &candidate.source {
            ApprovalSource::DirectoryProposal { .. } => {
                let directory = &action["directory_proposal"];
                json!([
                    action["device_id"],
                    directory["directory"],
                    directory["canonical_path"],
                    directory["source"]
                ])
            }
            ApprovalSource::GoalProposal { .. } => {
                let goal = &action["goal_proposal"];
                json!([
                    goal["execution_target"],
                    goal["goal_text"],
                    goal["target_goal_id"],
                    goal["target_goal_revision"],
                    goal["previous_completed_goal_id"],
                    goal["limits"],
                    goal["model_binding"],
                    action["effective_limits"]
                ])
            }
            ApprovalSource::ScheduleProposal { .. } => action["schedule_proposal"].clone(),
            ApprovalSource::SkillProposal { .. } => {
                let mut skill = action["skill_proposal"].clone();
                if let Some(fields) = skill.as_object_mut() {
                    fields.remove("reason");
                    fields.remove("third_party_source_kinds");
                }
                skill
            }
            ApprovalSource::PermissionItem { .. } => {
                let mut business = action;
                if let Some(fields) = business.as_object_mut() {
                    fields.remove("suggested_max_uses");
                    for field in ["operation_scope", "resource_scope", "export_destinations"] {
                        if let Some(set) = fields.get_mut(field).and_then(Value::as_array_mut) {
                            set.sort_unstable_by_key(Value::to_string);
                        }
                    }
                    if scope
                        && let Some(mut app) = crate::application_ui::from_canonical(
                            &candidate.tool_name,
                            fields.get("canonical_scope_input").and_then(Value::as_str),
                        )
                    {
                        app.application_name = None;
                        app.actions.sort_unstable_by_key(|a| *a as u8);
                        fields.insert("canonical_scope_input".into(), json!(app));
                    }
                    if let Some(target) = fields
                        .get_mut("selected_device_target")
                        .and_then(Value::as_object_mut)
                    {
                        target.remove("target_ref");
                    }
                }
                business
            }
            _ => action,
        };
        Self {
            reviewed: key((prefix, scope, business)),
            steps: Vec::new(),
        }
    }
}

fn key(value: impl serde::Serialize) -> String {
    let bytes = serde_json::to_vec(&value).expect("review identity is serializable");
    format!("{:x}", Sha256::digest(bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn press(name: &str, window: &str, modifiers: &[&str]) -> Value {
        json!({"application":{"token":"a","object_kind":"application","snapshot_id":"worker-1","expires_at":""},
        "target":{"token":window,"object_kind":"window","snapshot_id":"worker-1","expires_at":""},
        "action":{"kind":"key_press","key":name,"modifiers":modifiers}})
    }
    fn keys(mut steps: Vec<Value>) -> DenialKeys {
        let mut candidate = super::super::tests::candidate();
        candidate.tool_name = "send_background_input".into();
        candidate.input_kind = ApprovalInputKind::ConcreteCall;
        let mut action = steps.remove(0);
        action["remaining_steps"] = json!(steps);
        candidate.action_json = action.to_string();
        DenialKeys::from_action(&candidate, "turn", "device")
    }

    #[test]
    fn denial_keys_preserve_batch_order_target_and_control_identity() {
        let del = press("Delete", "w1", &[]);
        let tab = press("Tab", "w1", &[]);
        let single = keys(vec![del.clone()]);
        assert_eq!(single, keys(vec![press("Del", "w1", &[])]));
        assert_ne!(single, keys(vec![press("Delete", "w2", &[])]));
        assert_ne!(single, keys(vec![press("Backspace", "w1", &[])]));
        assert_ne!(single, keys(vec![tab.clone()]));
        assert_eq!(
            keys(vec![press("Z", "w1", &["Command", "Shift"])]),
            keys(vec![press("z", "w1", &["Shift", "Command"])])
        );
        let batch = keys(vec![del.clone(), tab.clone()]);
        assert!(batch.steps.contains(&single.reviewed));
        assert_ne!(batch, keys(vec![tab.clone(), del.clone()]));
        assert_ne!(batch, keys(vec![del.clone(), del, tab]));
    }

    #[test]
    fn denial_keys_scope_and_demand_are_independent_of_review_metadata() {
        let mut candidate = super::super::tests::candidate();
        candidate.input_kind = ApprovalInputKind::Scope;
        candidate.action_json =
            json!({"operation_scope":["read"],"resource_scope":["a"],"suggested_max_uses":1})
                .to_string();
        let key = DenialKeys::from_action(&candidate, "turn", "d1");
        candidate.action_json =
            json!({"operation_scope":["read"],"resource_scope":["a"],"suggested_max_uses":3})
                .to_string();
        assert_eq!(key, DenialKeys::from_action(&candidate, "turn", "d1"));
        assert_ne!(key, DenialKeys::from_action(&candidate, "turn2", "d1"));
        assert_ne!(key, DenialKeys::from_action(&candidate, "turn", "d2"));
        candidate.action_json =
            json!({"operation_scope":["read"],"resource_scope":["b"]}).to_string();
        assert_ne!(key, DenialKeys::from_action(&candidate, "turn", "d1"));
    }

    #[test]
    fn refusal_identity_keeps_file_revision_browser_connection_and_terminal_attachment() {
        let mut candidate = super::super::tests::candidate();
        let identity = |candidate: &ApprovalReviewCandidate| {
            DenialKeys::from_action(candidate, "turn", "device")
        };
        for (tool, kind) in [
            ("read_text_file", "file"),
            ("inspect_browser", "browser_surface"),
            ("inspect_document", "document"),
        ] {
            candidate.tool_name = tool.into();
            let version = |id: &str| {
                json!({"exact_input":{"target":{"object_kind":kind,"snapshot_id":id,"token":"object","expires_at":""}}}).to_string()
            };
            candidate.action_json = version("old");
            let first = identity(&candidate);
            candidate.action_json = version("new");
            assert_ne!(first, identity(&candidate));
        }
        candidate.tool_name = "read_terminal_output".into();
        candidate.action_json = "{}".into();
        let terminal = identity(&candidate);
        candidate.source = ApprovalSource::PermissionItem {
            request_id: "next".into(),
            item_id: "next_output".into(),
        };
        assert_ne!(terminal, identity(&candidate));
    }

    #[test]
    fn native_and_exact_inputs_share_an_identity_only_for_the_same_effect() {
        let mut candidate = super::super::tests::candidate();
        candidate.tool_name = "inspect_browser".into();
        let identity = |candidate: &ApprovalReviewCandidate| {
            DenialKeys::from_action(candidate, "turn", "device")
        };
        let input = json!({"tab":"bound","query":"x"});
        candidate.action_json =
            json!({"exact_input":input,"launch_confirmation":null,"export_destinations":[]})
                .to_string();
        let exact = identity(&candidate);
        candidate.action_json =
            json!({"exact_input":input,"export_destinations":["other"]}).to_string();
        assert_ne!(exact, identity(&candidate));
        candidate.source = ApprovalSource::ConcreteCall {
            call_id: "call".into(),
            grant_id: "grant".into(),
        };
        candidate.input_kind = ApprovalInputKind::ConcreteCall;
        candidate.action_json = input.to_string();
        assert_eq!(exact, identity(&candidate));
    }

    #[test]
    fn ui_denial_keys_distinguish_actions_and_merge_equivalent_application_scopes() {
        let mut candidate = super::super::tests::candidate();
        candidate.tool_name = "execute_ui_actions".into();
        let app = json!({"token":"a","object_kind":"application","snapshot_id":"worker-1","expires_at":""});
        let identity = |candidate: &ApprovalReviewCandidate| {
            DenialKeys::from_action(candidate, "turn", "device")
        };
        candidate.input_kind = ApprovalInputKind::Scope;
        let request = |label: &str, actions: &[&str]| {
            let canonical_scope_input = json!({"application_scope":{"application":app,"actions":actions,"application_name":label}}).to_string();
            json!({"operation_scope":actions,"canonical_scope_input":canonical_scope_input})
                .to_string()
        };
        candidate.action_json = request("old label", &["focus", "set_value"]);
        let first = identity(&candidate);
        candidate.action_json = request("new label", &["set_value", "focus"]);
        assert_eq!(first, identity(&candidate));
        candidate.action_json = request("new label", &["focus"]);
        assert_ne!(first, identity(&candidate));

        candidate.input_kind = ApprovalInputKind::ConcreteCall;
        let write = |token: &str, value: &str| json!({"application":app,"target":{"token":token,"object_kind":"ui_element","snapshot_id":"worker-1","expires_at":""},"action":{"kind":"set_value","params":{"value":value}}});
        candidate.action_json = write("field", "one").to_string();
        let first = identity(&candidate);
        candidate.action_json = write("field", "two").to_string();
        assert_ne!(first, identity(&candidate));
        candidate.action_json = write("other", "one").to_string();
        assert_ne!(first, identity(&candidate));
        let mut batch = write("field", "one");
        batch["remaining_steps"] = json!(vec![
            write("field", "two");
            crate::application_batch::MAX_UI_STEPS - 1
        ]);
        candidate.action_json = batch.to_string();
        assert!(identity(&candidate).steps.contains(&first.reviewed));
        let single = keys(vec![press("Tab", "w1", &[])]);
        let batch = keys(vec![
            press("Tab", "w1", &[]);
            crate::application_batch::MAX_BACKGROUND_STEPS
        ]);
        assert_eq!(batch.steps, vec![single.reviewed]);
    }

    #[test]
    fn proposal_identity_ignores_turn_noise_but_keeps_the_business_target() {
        let mut candidate = super::super::tests::candidate();
        candidate.source = ApprovalSource::GoalProposal {
            request_id: "r1".into(),
        };
        candidate.tool_name = "request_goal".into();
        let identity = |candidate: &ApprovalReviewCandidate| {
            DenialKeys::from_action(candidate, "turn", "device")
        };
        let proposal = |turn: &str, goal: &str| {
            json!({"turn_id":turn,"tool_call_id":turn,"lease_token":turn,"goal_proposal":{"request_id":turn,"goal_text":goal}}).to_string()
        };
        candidate.action_json = proposal("t1", "first");
        let first = identity(&candidate);
        candidate.action_json = proposal("t2", "first");
        assert_eq!(first, identity(&candidate));
        candidate.action_json = proposal("t2", "second");
        assert_ne!(first, identity(&candidate));
    }
}
