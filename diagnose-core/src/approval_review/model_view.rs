//! Decision facts for one review, separate from its internal authority proof.
use super::*;
use serde_json::{Value, json};

#[derive(Serialize)]
pub struct ReviewModelView<'a> {
    source_kind: &'static str,
    risk: CapabilityRiskTier,
    tool_name: &'a str,
    descriptor_json: String,
    input_kind: ApprovalInputKind,
    action_json: String,
    expires_at_unix_ms: u64,
    context: ReviewModelContext<'a>,
}

#[derive(Serialize)]
struct ReviewModelContext<'a> {
    #[serde(skip_serializing_if = "Vec::is_empty")]
    linked_observations: Vec<&'a Value>,
    current_user_requirement: &'a str,
    goal_text: &'a Option<String>,
    current_authority: ReviewAuthority,
    skipped_call_count: usize,
    evidence: Vec<ReviewEvidence<'a>>,
    omitted_evidence_count: usize,
    /// The owner records that entered the secrets the action uses.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    owner_entered_secrets: Vec<ReviewSecretSource<'a>>,
}

/// One secret the action uses and the owner record that entered it.
#[derive(Serialize)]
struct ReviewSecretSource<'a> {
    placeholder: String,
    kind: &'a str,
    owner_record: &'a str,
}

/// Evidence as the reviewer sees it: event ids are call-local numbers
/// (`ev1`, `ev2`, ...) assigned by position, restored by [`evidence_event_id`].
#[derive(Serialize)]
struct ReviewEvidence<'a> {
    event_id: String,
    trust: ApprovalEvidenceTrust,
    text: &'a str,
}

const EVIDENCE_NUMBER_PREFIX: &str = "ev";

/// The call-local number the reviewer sees for the evidence at `index`.
pub(crate) fn evidence_number(index: usize) -> String {
    format!("{EVIDENCE_NUMBER_PREFIX}{}", index + 1)
}

/// Restores one reviewer-cited evidence number to its native event id. Values
/// that are not a supplied number stay as given and fail reference validation.
pub(super) fn evidence_event_id(candidate: &ApprovalReviewCandidate, cited: String) -> String {
    cited
        .strip_prefix(EVIDENCE_NUMBER_PREFIX)
        .filter(|digits| !digits.starts_with('0'))
        .and_then(|digits| digits.parse::<usize>().ok())
        .and_then(|number| candidate.context.evidence.get(number.checked_sub(1)?))
        .map_or(cited, |evidence| evidence.event_id.clone())
}

#[derive(Serialize)]
struct ReviewAuthority {
    relation: &'static str,
    status: ApprovalAuthorityStatus,
}

fn command_plan(value: &Value) -> Value {
    let mut output = json!({});
    for key in [
        "program",
        "argv",
        "cwd",
        "shell",
        "risk",
        "io_mode",
        "execution_basis",
        "timeout_ms",
        "max_stdout_bytes",
        "max_stderr_bytes",
        "containment",
        "run_mode",
    ] {
        if let Some(value) = value.get(key) {
            output[key] = value.clone();
        }
    }
    output
}

fn permission_action(action: &mut Value) {
    if let Some(command) = action
        .get_mut("command_confirmation")
        .filter(|value| !value.is_null())
    {
        let snapshot_roots = command
            .pointer("/snapshot/roots")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let is_sandboxed =
            command.pointer("/sandbox/mode").and_then(Value::as_str) == Some("sandboxed");
        let writable_roots = if is_sandboxed {
            snapshot_roots.clone()
        } else {
            Vec::new()
        };
        let sandbox = json!({
            "mode": command["sandbox"]["mode"],
            "identity": command["sandbox"]["identity"],
            "attention": command["sandbox"]["attention"],
            "writable_roots": writable_roots,
            "implicit_writable": command["sandbox"]["implicit_writable"],
        });
        let mut plan = command_plan(&command["plan"]);
        if plan["cwd"].is_null()
            && let [root] = snapshot_roots.as_slice()
            && root["kind"] == "grant"
        {
            plan["cwd"] = root["path"].clone();
        }
        *command = json!({
            "admission_policy": command["admission_policy"],
            "validation_input": command["validation_input"],
            "plan": plan,
            "snapshot_roots": snapshot_roots,
            "sandbox": sandbox,
        });
    }
    if let Some(launch) = action
        .get_mut("launch_confirmation")
        .filter(|value| !value.is_null())
    {
        *launch = json!({"request":launch["request"],"identity":{"canonical_target":launch["identity"]["canonical_target"],"resolved_cwd":launch["identity"]["resolved_cwd"]},"target":launch["target"]});
    }
    for key in ["resource_scope", "operation_scope"] {
        if let Some(values) = action.get_mut(key).and_then(Value::as_array_mut) {
            for value in values {
                if let Some(native) = value.as_str() {
                    for (prefix, meaning) in [
                        ("ui_application:sha256:", "selected_application"),
                        ("selected:sha256:", "selected_object"),
                        ("command:sha256:", "exact_command"),
                    ] {
                        if native.starts_with(prefix) {
                            *value = json!(meaning);
                            break;
                        }
                    }
                }
            }
        }
    }
}

impl<'a> ReviewModelView<'a> {
    pub fn from_candidate(
        candidate: &'a ApprovalReviewCandidate,
    ) -> Result<Self, ApprovalReviewError> {
        let native: Value = serde_json::from_str(&candidate.descriptor_json)
            .map_err(|_| ApprovalReviewError::InvalidCandidate)?;
        let mut descriptor = json!({"tool_name":candidate.tool_name});
        // Declared descriptor fields carry decision semantics, not registry identity.
        for key in [
            "description",
            "effect",
            "risk_tier",
            "requires_live_carrier",
        ] {
            if let Some(value) = native.get(key) {
                descriptor[key] = value.clone();
            }
        }
        if let Some(capability) = native.get("capability") {
            for key in [
                "effect",
                "data_policy",
                "authorization_hint",
                "maximum_risk_tier",
            ] {
                if let Some(value) = capability.get(key) {
                    descriptor[key] = value.clone();
                }
            }
        }
        if let Some(spec) = native.get("tool_spec") {
            let mut spec: crate::chat::ToolSpec = serde_json::from_value(spec.clone())
                .map_err(|_| ApprovalReviewError::InvalidCandidate)?;
            crate::ui_model_ids::project_tool(&mut spec);
            descriptor["tool_spec"] =
                serde_json::to_value(spec).map_err(|_| ApprovalReviewError::InvalidCandidate)?;
        }
        let source_kind = match candidate.source {
            ApprovalSource::PermissionItem { .. } => "permission_item",
            ApprovalSource::DirectoryProposal { .. } => "directory_proposal",
            ApprovalSource::GoalProposal { .. } => "goal_proposal",
            ApprovalSource::ScheduleProposal { .. } => "schedule_proposal",
            ApprovalSource::SkillProposal { .. } => "skill_proposal",
            ApprovalSource::OssCommand { .. } | ApprovalSource::ManagerCommand { .. } => "command",
            ApprovalSource::ManagerAction { .. } => "action",
            ApprovalSource::ConcreteCall { .. } => "concrete_call",
        };
        let authority = candidate
            .context
            .current_authority
            .iter()
            .find(|fact| fact.source == candidate.source)
            .ok_or(ApprovalReviewError::InvalidContext)?;
        let mut action: Value = serde_json::from_str(&candidate.action_json)
            .map_err(|_| ApprovalReviewError::InvalidCandidate)?;
        match candidate.source {
            ApprovalSource::GoalProposal { .. } => {
                let proposal = &action["goal_proposal"];
                action = json!({"operation":if proposal["target_goal_id"].is_null(){"create_goal"}else{"revise_goal"},
                    "goal_text":proposal["goal_text"],"continues_previous_goal":!proposal["previous_completed_goal_id"].is_null(),
                    "budget_limits":action["budget_policy"]["limits"],"device_actions_authorized":false});
            }
            ApprovalSource::ScheduleProposal { .. } => {
                let proposal = &action["schedule_proposal"];
                action = json!({"operation":"enable_scheduled_task","title":proposal["title"],
                    "prompt":proposal["prompt"],"spec":proposal["spec"],"device_actions_authorized":false});
            }
            ApprovalSource::SkillProposal { .. } => {
                let proposal = &action["skill_proposal"];
                let operation = match proposal["kind"].as_str() {
                    Some("disable") => "disable_personal_skill",
                    Some("delete") => "delete_personal_skill",
                    _ if proposal["base_version"].is_null() => "create_personal_skill",
                    _ => "update_personal_skill",
                };
                action = json!({"operation":operation,
                    "skill_ref":proposal["skill_ref"],"base_version":proposal["base_version"],
                    "skill_md":proposal["skill_md"],"files":proposal["files"],"changes":proposal["changes"],
                    "reason":proposal["reason"],"third_party_source_kinds":proposal["third_party_source_kinds"],
                    "device_actions_authorized":false});
            }
            ApprovalSource::PermissionItem { .. } => {
                permission_action(&mut action);
                if let Some(object) = action.as_object_mut()
                    && object.remove("selected_device_target").is_some()
                {
                    object.insert(
                        "target_ref".into(),
                        json!(candidate.context.linked.device_alias().unwrap_or("unknown")),
                    );
                }
            }
            ApprovalSource::DirectoryProposal { .. } => {
                let proposal = &action["directory_proposal"];
                action = json!({"requested_path":proposal["requested_path"],"canonical_path":proposal["canonical_path"],"purpose":proposal["purpose"],"file_operation_authorized":false});
            }
            ApprovalSource::ManagerCommand { .. } => {
                action = json!({"validation_input":action["validation_input"],"sealed_draft":command_plan(&action["sealed_draft"]),"classification":action["classification"],"admission_policy":action["admission_policy"]});
            }
            _ => {}
        }
        if !matches!(
            candidate.source,
            ApprovalSource::GoalProposal { .. } | ApprovalSource::SkillProposal { .. }
        ) && let Some(alias) = candidate.context.linked.device_alias()
        {
            action["target_ref"] = json!(alias);
        }
        Ok(Self {
            source_kind,
            risk: candidate.risk,
            tool_name: &candidate.tool_name,
            descriptor_json: descriptor.to_string(),
            input_kind: candidate.input_kind,
            action_json: action.to_string(),
            expires_at_unix_ms: candidate.expires_at_unix_ms,
            context: ReviewModelContext {
                linked_observations: candidate.context.linked.observations(),
                current_user_requirement: &candidate.context.current_user_requirement,
                goal_text: &candidate.context.goal_text,
                current_authority: ReviewAuthority {
                    relation: if candidate.input_kind == ApprovalInputKind::ConcreteCall {
                        "existing_scope_for_this_call"
                    } else {
                        "this_pending_request"
                    },
                    status: authority.status,
                },
                skipped_call_count: candidate.context.skipped_calls.len(),
                evidence: candidate
                    .context
                    .evidence
                    .iter()
                    .enumerate()
                    .map(|(index, evidence)| ReviewEvidence {
                        event_id: evidence_number(index),
                        trust: evidence.trust,
                        text: &evidence.text,
                    })
                    .collect(),
                omitted_evidence_count: candidate.context.omitted_evidence_count,
                owner_entered_secrets: candidate
                    .context
                    .secret_sources
                    .iter()
                    .map(|source| ReviewSecretSource {
                        placeholder: crate::redaction::secret_placeholder(&source.secret_ref),
                        kind: &source.kind,
                        owner_record: &source.text,
                    })
                    .collect(),
            },
        })
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ModelDecision {
    #[serde(default, deserialize_with = "optional_feedback")]
    pub feedback: Option<String>,
    pub verdict: ApprovalVerdict,
    pub reason_code: String,
    pub reason: String,
    pub evidence_event_ids: Vec<String>,
}

fn optional_feedback<'de, D: serde::Deserializer<'de>>(de: D) -> Result<Option<String>, D::Error> {
    Ok(match Value::deserialize(de)? {
        Value::String(text) if !text.trim().is_empty() && text.len() <= MAX_FEEDBACK_BYTES => {
            Some(text)
        }
        _ => None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_reviewer_sees_the_command_run_mode() {
        let plan = json!({"program":"bash","argv":["-lc","npm run dev"],"run_mode":"background","fingerprint":"x"});
        let view = command_plan(&plan);
        assert_eq!(view["run_mode"], "background");
        assert!(view.get("fingerprint").is_none());
    }

    #[test]
    fn df_reviewer_view_matches_approval_card_write_roots_and_implicit_writable() {
        // Case 1: home + subdir (only subdir remains in frozen snapshot roots)
        let mut action = json!({
            "command_confirmation": {
                "admission_policy": "owner_interactive",
                "validation_input": {"command": "echo hi"},
                "plan": {"program": "bash", "argv": ["-lc", "echo hi"], "run_mode": "foreground"},
                "snapshot": {
                    "roots": [{"kind": "grant", "path": "/Users/alice/project"}]
                },
                "sandbox": {
                    "mode": "sandboxed",
                    "attention": "sandboxed",
                    "implicit_writable": ["exec_temp_dir", "user_temp_dir"]
                }
            }
        });
        permission_action(&mut action);
        assert_eq!(
            action["command_confirmation"]["sandbox"]["writable_roots"],
            json!([{"kind": "grant", "path": "/Users/alice/project"}])
        );
        assert_eq!(
            action["command_confirmation"]["sandbox"]["implicit_writable"],
            json!(["exec_temp_dir", "user_temp_dir"])
        );

        // Case 2: Windows zero explicit write roots (snapshot is null)
        let mut win_action = json!({
            "command_confirmation": {
                "admission_policy": "owner_interactive",
                "validation_input": {"command": "echo hi"},
                "plan": {"program": "pwsh", "argv": ["-Command", "echo hi"], "run_mode": "foreground"},
                "snapshot": null,
                "sandbox": {
                    "mode": "sandboxed",
                    "attention": "sandboxed",
                    "implicit_writable": ["exec_temp_dir", "low_integrity_locations", "other_sandbox_roots"]
                }
            }
        });
        permission_action(&mut win_action);
        assert_eq!(
            win_action["command_confirmation"]["sandbox"]["writable_roots"],
            json!([])
        );
        assert_eq!(
            win_action["command_confirmation"]["sandbox"]["implicit_writable"],
            json!([
                "exec_temp_dir",
                "low_integrity_locations",
                "other_sandbox_roots"
            ])
        );
    }

    #[test]
    fn reviewer_view_projects_skill_materialize_confirmation_without_file_bytes() {
        let mut candidate = crate::approval_review::tests::candidate();
        candidate.risk = CapabilityRiskTier::R2;
        candidate.tool_name = crate::tool_names::SKILL_MATERIALIZE_BUNDLE.into();
        candidate.descriptor_json = json!({
            "tool_name": crate::tool_names::SKILL_MATERIALIZE_BUNDLE,
            "description": "Materialize skill bundle",
            "effect": "write_artifact",
            "risk_tier": "r2",
        })
        .to_string();
        candidate.action_json = json!({
            "skill_materialize_confirmation": {
                "skillName": "canvas-design",
                "skillVersion": 2,
                "targetDirectoryLabel": "/Users/alice/work",
                "includeAssets": true,
                "bundleSha256": "a".repeat(64),
                "fileCount": 3,
                "assetCount": 2,
                "totalBytes": 8192,
                "samplePaths": ["SKILL.md", "assets/Inter.ttf"]
            },
            "exact_input": {"skill_ref": "platform/canvas-design", "directory_request_id": "dreq1"},
            "resource_scope": ["object:directory:1"],
            "operation_scope": ["write_artifact:fresh_object_reference"],
            "export_destinations": []
        })
        .to_string();
        let view = ReviewModelView::from_candidate(&candidate).unwrap();
        let encoded = serde_json::to_value(&view).unwrap();
        let action: Value = serde_json::from_str(encoded["action_json"].as_str().unwrap()).unwrap();
        assert_eq!(
            action["skill_materialize_confirmation"]["skillName"],
            "canvas-design"
        );
        assert_eq!(
            action["skill_materialize_confirmation"]["targetDirectoryLabel"],
            "/Users/alice/work"
        );
        assert_eq!(action["skill_materialize_confirmation"]["assetCount"], 2);
        assert!(
            action["skill_materialize_confirmation"]
                .get("bytes")
                .is_none()
        );
    }
}
