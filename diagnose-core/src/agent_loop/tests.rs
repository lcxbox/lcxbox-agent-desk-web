mod context_boundaries;
mod data_input_errors;
mod directory_privacy;
mod goal_continuation;
mod grant_exposure;
mod schedule_review;
mod scheduled_continuation;
mod secrets;
use super::*;
use crate::chat::{ChatRole, ModelTurn, StopReason, TokenUsage, ToolCall, ToolCallRef, ToolSpec};
use crate::model_profile::WireProtocol;
use crate::prompt::ResponseFormatSpec;
use crate::replay::{ProviderResponseMeta, ReplayDisposition, SourceContextKey};
use crate::seam::{NullTurnSink, ToolRunOutput, TurnSink, WaitOutcome};
use crate::session::PersistedAgentSession;
use async_trait::async_trait;
use desk_agent_protocol::data_lineage::DataProvenance;
use desk_agent_protocol::{AgentScope, Capability};
use std::cell::RefCell;
use std::rc::Rc;

mod background_receipts;
mod command_completion;
mod command_exemption;
mod conversation_title;
mod delegation_budget;
mod egress;
mod external_tools;
mod issue_reply;
mod native_loading;
mod original_results;
mod p1_small_stack;
mod request_timing;
mod response_commit;
mod retrieval_accounting;
mod skills;
mod speculative_input;
mod subagents;
mod thinking_prefix;
mod tool_input_metrics;
mod ui_checks;
mod version_handoff;

#[test]
fn goal_progress_uses_original_result_digest_and_ignores_skipped_calls() {
    let mut session =
        PersistedAgentSession::new("run", "owner", "device", 1, scope(), "2026-09-23T00:00:00Z");
    let registry = vec![read_tool("inspect", Capability::SystemReadInfo)];
    let original_sha256 = format!("{:x}", Sha256::digest(b"same original content"));
    let mut fingerprints = Vec::new();
    for index in 0..2 {
        let call_id = format!("call-{index}");
        session.conversation.push(ChatMessage::agent_tool_calls(
            format!("agent-{index}"),
            "",
            vec![ToolCallRef {
                id: call_id.clone(),
                name: "inspect".into(),
                arguments_json: "{}".into(),
            }],
        ));
        let mut result = ChatMessage::tool_result(
            format!("result-{index}"),
            &call_id,
            format!("attachment-{index}"),
        );
        result.raw_result = Some(Box::new(
            crate::conversation_attachment::delivery::RawResult {
                original_sha256: original_sha256.clone(),
                original_envelope: None,
                restorable: true,
                template: None,
                slots: vec![],
                envelope: None,
            },
        ));
        session.conversation.push(result);
        fingerprints.push(settled_goal_result_fingerprints(
            &session,
            &registry,
            &HashSet::new(),
        ));
    }
    assert_eq!(fingerprints[0], fingerprints[1]);
    session.conversation.push(ChatMessage::agent_tool_calls(
        "agent-skipped",
        "",
        vec![ToolCallRef {
            id: "skipped".into(),
            name: "inspect".into(),
            arguments_json: "{}".into(),
        }],
    ));
    session.conversation.push(ChatMessage::tool_result(
        "result-skipped",
        "skipped",
        crate::session::AWAITING_STEP_CALL_CLOSED,
    ));
    assert_eq!(
        settled_goal_result_fingerprints(&session, &registry, &HashSet::new()),
        fingerprints[0]
    );
}

#[test]
fn goal_progress_deduplicates_volatile_json_but_preserves_resource_and_version() {
    fn fingerprint(arguments_json: &str, result_json: &str) -> Vec<String> {
        let mut session = PersistedAgentSession::new(
            "run",
            "owner",
            "device",
            1,
            scope(),
            "2026-09-23T00:00:00Z",
        );
        session.conversation.push(ChatMessage::agent_tool_calls(
            "assistant",
            "",
            vec![ToolCallRef {
                id: "call".into(),
                name: "inspect".into(),
                arguments_json: arguments_json.into(),
            }],
        ));
        session
            .conversation
            .push(ChatMessage::tool_result("result", "call", result_json));
        settled_goal_result_fingerprints(
            &session,
            &[read_tool("inspect", Capability::SystemReadInfo)],
            &HashSet::new(),
        )
    }

    let first = fingerprint(
        r#"{"resource":"a"}"#,
        r#"{"observed_at":"one","items":[{"id":"b"},{"id":"a"}],"version":1}"#,
    );
    let same_fact = fingerprint(
        r#"{"resource":"a"}"#,
        r#"{"version":1,"items":[{"id":"a"},{"id":"b"}],"observed_at":"two","elapsed_ms":25}"#,
    );
    assert_eq!(first, same_fact);
    assert_ne!(
        first,
        fingerprint(
            r#"{"resource":"a"}"#,
            r#"{"items":[{"id":"a"},{"id":"b"}],"version":2}"#,
        )
    );
    assert_ne!(
        first,
        fingerprint(
            r#"{"resource":"b"}"#,
            r#"{"items":[{"id":"a"},{"id":"b"}],"version":1}"#,
        )
    );
}

#[test]
fn unstored_attachment_capacity_receipt_is_not_goal_progress() {
    let mut session =
        PersistedAgentSession::new("run", "owner", "device", 1, scope(), "2026-09-23T00:00:00Z");
    session.conversation.push(ChatMessage::agent_tool_calls(
        "assistant",
        "",
        vec![ToolCallRef {
            id: "call".into(),
            name: "inspect".into(),
            arguments_json: "{}".into(),
        }],
    ));
    session.conversation.push(ChatMessage::tool_result(
        "result",
        "call",
        r#"{"status":"attachment_capacity","result_stored":false,"original_result_sha256":"abc"}"#,
    ));
    assert!(
        settled_goal_result_fingerprints(
            &session,
            &[read_tool("inspect", Capability::SystemReadInfo)],
            &HashSet::new(),
        )
        .is_empty()
    );
}

#[test]
fn goal_required_tool_choice_fallback_only_accepts_explicit_gateway_rejection() {
    let error = |kind, message: &str| AgentError {
        kind,
        message: message.into(),
        retryable: false,
        safe_for_model: true,
        error_code: None,
    };
    assert!(rejects_required_tool_choice(&error(
        AgentErrorKind::ModelRejected,
        "tool_choice required is not supported",
    )));
    assert!(!rejects_required_tool_choice(&error(
        AgentErrorKind::ModelRejected,
        "invalid model name",
    )));
    assert!(!rejects_required_tool_choice(&error(
        AgentErrorKind::ModelUnavailable,
        "tool_choice required is not supported",
    )));
}

#[test]
fn interactive_home_is_a_short_lived_sensitive_model_projection() {
    use desk_agent_protocol::data_lineage::{
        ContentRef, DATA_ENVELOPE_SCHEMA_VERSION, DataEnvelope, DestinationIdentity,
        RetentionBoundary, Sensitivity,
    };
    let destination = DestinationIdentity::Model {
        connection_id: "gateway".into(),
        connection_revision: 7,
        model_id: "model".into(),
        profile_revision: 9,
    };
    let runtime = DataEnvelope {
        schema_version: DATA_ENVELOPE_SCHEMA_VERSION,
        envelope_id: "runtime-envelope".into(),
        content: ContentRef::EphemeralObservation {
            observation_id: "runtime".into(),
            size_bytes: 1,
            expires_at_unix_ms: 99_999,
        },
        provenance: DataProvenance {
            source_provider_id: "runtime".into(),
            source_tool_name: "runtime".into(),
            source_object_id: None,
            source_envelope_ids: vec![],
        },
        sensitivity: Sensitivity::Sensitive,
        allowed_destinations: vec![destination.clone()],
        retention: RetentionBoundary {
            expires_at_unix_ms: Some(99_999),
            delete_with_run: true,
        },
    };
    let message = interactive_user_home_projection(
        Some(r"C:\Users\owner"),
        Some("worker-incarnation-7"),
        Some(&runtime),
        "turn-4",
        10_000,
    )
    .unwrap()
    .unwrap();
    assert_eq!(message.role, ChatRole::SystemEvent);
    assert!(message.text.contains(r"C:\\Users\\owner"));
    let envelope = message.data_envelope.unwrap();
    assert_eq!(envelope.sensitivity, Sensitivity::Sensitive);
    assert_eq!(envelope.allowed_destinations, vec![destination]);
    assert_eq!(
        envelope.provenance.source_object_id.as_deref(),
        Some("worker-incarnation-7")
    );
    assert_eq!(envelope.retention.expires_at_unix_ms, Some(310_000));
    assert!(envelope.retention.delete_with_run);
    let registration = crate::ai_agent::source_registry::registered_leaf(
        &envelope,
        1,
        crate::ai_agent::source_registry::SOURCE_CONTRACT_REVISION,
    )
    .unwrap()
    .expect("native home guidance must permit retaining the resulting visible answer");
    let answer_policy = crate::ai_agent::source::derive_visible_text_policy(
        std::slice::from_ref(&registration.policy),
        1,
    )
    .unwrap();
    assert!(answer_policy.history_retention_allowed);
    assert!(answer_policy.content_hard_expires_at_unix_ms.is_none());
    assert_eq!(
        registration.policy.reference_fresh_until_unix_ms,
        Some(310_000)
    );
    assert!(!registration.policy.history_retention_allowed);
    assert!(!registration.policy.independent_fact_allowed);
    for case in 0..5 {
        let mut changed = envelope.clone();
        match case {
            0 => changed.sensitivity = Sensitivity::Secret,
            1 => changed.provenance.source_provider_id = "unregistered-worker".into(),
            2 => changed.provenance.source_object_id = None,
            3 => {
                if let ContentRef::ImmutableBlob { blob_id, .. } = &mut changed.content {
                    *blob_id = "unrelated-snapshot".into();
                }
            }
            _ => {
                changed.content = ContentRef::EphemeralObservation {
                    observation_id: "unregistered-live-observation".into(),
                    size_bytes: message.text.len() as u64,
                    expires_at_unix_ms: 310_000,
                }
            }
        }
        let policy = crate::ai_agent::source_registry::registered_leaf(
            &changed,
            1,
            crate::ai_agent::source_registry::SOURCE_CONTRACT_REVISION,
        )
        .unwrap();
        assert!(policy.is_none_or(|value| !value.policy.derived_visible_text_allowed));
    }
    assert!(matches!(envelope.content, ContentRef::ImmutableBlob { .. }));
}

#[test]
fn selected_object_lineage_keeps_explicit_sources_without_later_context_expansion() {
    use crate::object_context::{ObjectContextBuild, build_read_attachment};
    use desk_agent_protocol::{
        computer_use::{ObjectKind, ObjectRef},
        data_lineage::DestinationIdentity,
    };
    let destination = DestinationIdentity::Model {
        connection_id: "gateway".into(),
        connection_revision: 1,
        model_id: "model".into(),
        profile_revision: 1,
    };
    let mut session = PersistedAgentSession::new(
        "run",
        "actor",
        "device",
        1,
        AgentScope {
            granted: vec![],
            expires_at: None,
            policy_name: None,
        },
        "2026-08-31T00:00:00Z",
    );
    session.adopt_client_metadata(Some("client"), crate::session::AgentSessionSurface::AiAgent);
    for id in ["selected", "unselected"] {
        let object = build_read_attachment(
            id,
            &ObjectRef {
                token: id.into(),
                snapshot_id: "snapshot".into(),
                object_kind: ObjectKind::TerminalOutput,
            },
            "file",
            ObjectContextBuild {
                actor_id: "actor",
                device_id: "device",
                destination: &destination,
                now_unix_ms: 1,
                attachment_id: id,
                observation_id: id,
            },
        )
        .unwrap();
        session.context_attachments.push(object);
    }
    let user = crate::model_message_labels::model_bound_user_message(
        "user".into(),
        "read selected file".into(),
        destination,
    )
    .unwrap();
    let user_source = user.data_envelope.as_ref().unwrap().envelope_id.clone();
    session.conversation.push(user);
    // A fixed-device session may still route the read with `target_ref`; the
    // binding must not fail on that routing field.
    for (call, explicit) in
        ["{}", r#"{"target_ref":"device"}"#]
            .into_iter()
            .flat_map(|arguments_json| {
                [
                    None,
                    Some("envelope-selected"),
                    Some("another-authoritative-source"),
                ]
                .map(|explicit| {
                    (
                        ToolCall {
                            id: "read".into(),
                            name: "file_read_text".into(),
                            arguments_json: arguments_json.into(),
                        },
                        explicit,
                    )
                })
            })
    {
        let mut envelope = session.context_attachments[0].envelope.clone();
        envelope.envelope_id = "result".into();
        envelope.provenance.source_envelope_ids =
            explicit.into_iter().map(str::to_string).collect();
        let mut envelope = Some(envelope);
        bind_tool_input_envelopes(&session, &call, &mut envelope).unwrap();
        let ids = envelope.unwrap().provenance.source_envelope_ids;
        assert!(ids.contains(&user_source));
        if let Some(source) = explicit {
            assert!(ids.iter().any(|id| id == source));
            assert!(!ids.iter().any(|id| id == "envelope-unselected"));
        } else {
            assert!(ids.iter().any(|id| id == "envelope-selected"));
            assert!(ids.iter().any(|id| id == "envelope-unselected"));
        }
    }
}

/// An in-memory session store: one session, claimed via the pure transition.
#[derive(Default)]
struct MemSession {
    attachment: Option<crate::conversation_attachment::batch::PreparedAttachment>,
    title_limit: Option<usize>,
    title: RefCell<Option<String>>,
    data_access: Option<crate::ai_agent::data_access::AgentDataToolAccess>,
    allow_permission_renewal: bool,
    inner: RefCell<Option<PersistedAgentSession>>,
    latest_revision: Rc<RefCell<Option<u64>>>,
    superseded_settles: Rc<RefCell<u32>>,
    saves: RefCell<usize>,
    advance_version_on_save: bool,
    fail_save_at: Option<usize>,
    /// Fail a single assistant response or successful tool receipt, then let settlement save.
    fail_next_role: std::cell::Cell<Option<ChatRole>>,
    fail_save_with_message_id: Option<&'static str>,
    supersede_on_save_failure: bool,
    latest_completed_goal: Option<crate::goal::GoalRun>,
    goal: RefCell<Option<crate::goal::GoalRun>>,
    goal_ends: RefCell<Vec<crate::goal::GoalSegmentEnd>>,
    /// Reject the approval group member at this order when the group is saved.
    reject_group_order: Option<u16>,
    /// Sizes of the approval groups saved, one entry per group save.
    group_saves: RefCell<Vec<usize>>,
    /// Calls the model guard reported without a result.
    missing_reports: RefCell<Vec<Vec<String>>>,
    /// Every successfully saved state, in order.
    saved_states: RefCell<Vec<PersistedAgentSession>>,
    /// Durable attachment storage, when the fixture offers it.
    stored_attachments:
        Option<RefCell<Vec<crate::conversation_attachment::batch::PreparedAttachment>>>,
}
#[async_trait(?Send)]
impl SessionSeam for MemSession {
    async fn store_attachment_batch(
        &self,
        _: &PersistedAgentSession,
        parts: &[crate::conversation_attachment::batch::PreparedAttachment],
    ) -> Result<Vec<crate::conversation_attachment::AttachmentMetadata>, AgentError> {
        let stored = self.stored_attachments.as_ref().ok_or_else(|| {
            crate::conversation_attachment::invalid("Durable attachment storage is unavailable")
        })?;
        stored.borrow_mut().extend_from_slice(parts);
        Ok(parts.iter().map(|part| part.metadata.clone()).collect())
    }
    async fn read_attachment(
        &self,
        _: &PersistedAgentSession,
        id: &str,
        _: bool,
    ) -> Result<crate::conversation_attachment::batch::PreparedAttachment, AgentError> {
        let stored = self.stored_attachments.as_ref().and_then(|stored| {
            stored
                .borrow()
                .iter()
                .find(|p| p.metadata.attachment_id == id)
                .cloned()
        });
        self.attachment
            .as_ref()
            .filter(|p| p.metadata.attachment_id == id)
            .cloned()
            .or(stored)
            .ok_or_else(|| {
                crate::conversation_attachment::invalid("Attachment reading is unavailable")
            })
    }
    async fn conversation_title_limit(
        &self,
        _: &PersistedAgentSession,
    ) -> Result<Option<usize>, AgentError> {
        Ok(self
            .title
            .borrow()
            .is_none()
            .then_some(self.title_limit)
            .flatten())
    }
    async fn save_conversation_title(
        &self,
        _: &PersistedAgentSession,
        title: &str,
    ) -> Result<(), AgentError> {
        // The main answer must already be durable when naming is published.
        assert!(
            self.inner
                .borrow()
                .as_ref()
                .unwrap()
                .conversation
                .iter()
                .any(|message| message.role == ChatRole::Assistant)
        );
        *self.title.borrow_mut() = Some(title.into());
        Ok(())
    }

    async fn agent_data_access(
        &self,
        _: &PersistedAgentSession,
        _: u64,
    ) -> Result<Option<crate::ai_agent::data_access::AgentDataToolAccess>, AgentError> {
        Ok(self.data_access.clone())
    }

    async fn load_claimed_goal(
        &self,
        _session: &PersistedAgentSession,
    ) -> Result<crate::goal::GoalRun, AgentError> {
        self.goal
            .borrow()
            .clone()
            .ok_or_else(|| crate::goal_tools::invalid("no fixture goal"))
    }
    async fn prepare_goal_work_wait(
        &self,
        session: &PersistedAgentSession,
        call_id: &str,
    ) -> Result<Option<crate::goal_continuation::GoalWorkWait>, AgentError> {
        let members: Vec<_> = session
            .execution_state
            .tasks()
            .into_iter()
            .cloned()
            .collect();
        if members.is_empty() {
            return Ok(None);
        }
        Ok(Some(
            crate::goal_continuation::GoalWorkWait::new(
                self.goal.borrow().as_ref().unwrap(),
                session,
                call_id,
                members,
            )
            .unwrap(),
        ))
    }
    async fn reserve_goal_budget(
        &self,
        _session: &PersistedAgentSession,
        id: &str,
        upper: crate::goal::GoalUsage,
        now: &str,
    ) -> Result<(), AgentError> {
        self.goal
            .borrow_mut()
            .as_mut()
            .unwrap()
            .reserve_with_id(
                id,
                upper,
                desk_utils::datetime::parse_rfc3339(now)
                    .map(desk_utils::datetime::unix_millis)
                    .unwrap() as u64,
            )
            .unwrap();
        Ok(())
    }
    async fn settle_goal_budget(
        &self,
        _session: &PersistedAgentSession,
        id: &str,
        actual: crate::goal::GoalUsage,
        now: &str,
    ) -> Result<(), AgentError> {
        self.goal
            .borrow_mut()
            .as_mut()
            .unwrap()
            .settle_with_id(
                id,
                actual,
                desk_utils::datetime::parse_rfc3339(now)
                    .map(desk_utils::datetime::unix_millis)
                    .unwrap() as u64,
            )
            .unwrap();
        Ok(())
    }
    async fn settle_goal_slice(
        &self,
        session: &mut PersistedAgentSession,
        end: &crate::goal::GoalSegmentEnd,
        _fingerprints: &[String],
        _now: &str,
    ) -> Result<(), AgentError> {
        self.goal_ends.borrow_mut().push(end.clone());
        self.save(session).await
    }
    async fn load_latest_completed_goal(
        &self,
        _session: &PersistedAgentSession,
    ) -> Result<Option<crate::goal::GoalRun>, AgentError> {
        Ok(self.latest_completed_goal.clone())
    }

    async fn permission_request_can_renew(
        &self,
        _session: &PersistedAgentSession,
        _request: &crate::dynamic_run::PermissionRequest,
    ) -> Result<bool, AgentError> {
        Ok(self.allow_permission_renewal)
    }

    fn report_step_result_missing(&self, _: &str, call_ids: &[String]) {
        self.missing_reports.borrow_mut().push(call_ids.to_vec());
    }

    async fn save_permission_request_group(
        &self,
        session: &mut PersistedAgentSession,
        events: &[crate::dynamic_run::PermissionRequestedEvent],
    ) -> Result<(), AgentError> {
        if let Some(rejected) = events.iter().find(|event| {
            event
                .request
                .group
                .as_ref()
                .is_some_and(|group| Some(group.order) == self.reject_group_order)
        }) {
            return Err(crate::dynamic_run::group_member_rejected(
                &rejected.request.request_id,
            ));
        }
        self.group_saves.borrow_mut().push(events.len());
        self.save(session).await
    }

    async fn propose_directory(
        &self,
        session: &mut PersistedAgentSession,
        device_id: &str,
        proposal: crate::file_scope::DirectoryProposal,
        now_unix_ms: u64,
    ) -> Result<(), AgentError> {
        let update = crate::file_scope::transaction::FileScopeUpdate {
            subject: session
                .file_scope_subject(&session.actor_id, device_id, &session.conversation_id)
                .unwrap(),
            client_conversation_id: session.client_conversation_id.clone().unwrap(),
            client_request_id: proposal.request_id.clone(),
            expected_revision: session.file_scope.revision(),
            mutation: crate::file_scope::transaction::FileScopeMutation::Propose { proposal },
        };
        let (next, _) =
            crate::file_scope::transaction::prepare(session, &update, now_unix_ms).unwrap();
        *session = next;
        self.save(session).await
    }
    async fn claim_turn(
        &self,
        params: ClaimTurnParams,
    ) -> Result<PersistedAgentSession, ClaimError> {
        let mut slot = self.inner.borrow_mut();
        let mut session = slot.take().unwrap_or_else(|| {
            PersistedAgentSession::new(
                params.conversation_id.clone(),
                params.actor_id.clone(),
                params.device_id.clone(),
                params.policy_revision,
                params.current_pdp_scope.clone(),
                params.now.clone(),
            )
        });
        let trigger_origin = params.trigger_origin;
        let turn_id = params.turn_id.clone();
        session
            .begin_turn(
                params.turn_id,
                params.request_id,
                params.connection_id,
                params.policy_revision,
                params.current_pdp_scope,
                params.now,
            )
            .map_err(|_| ClaimError::Busy)?;
        session.adopt_trigger(trigger_origin, &turn_id);
        *slot = Some(session.clone());
        Ok(session)
    }
    async fn save(&self, session: &mut PersistedAgentSession) -> Result<(), AgentError> {
        *self.saves.borrow_mut() += 1;
        let fail_selected = self.fail_next_role.get().is_some_and(|role| {
            session.conversation.last().is_some_and(|last| {
                last.role == role && (role != ChatRole::Tool || last.tool_ok == Some(true))
            })
        });
        if fail_selected {
            self.fail_next_role.set(None);
        }
        if fail_selected
            || self.fail_save_at == Some(*self.saves.borrow())
            || self.fail_save_with_message_id.is_some_and(|id| {
                session
                    .conversation
                    .iter()
                    .any(|message| message.message_id == id)
            })
        {
            if self.supersede_on_save_failure {
                *self.latest_revision.borrow_mut() = Some(session.input_revision + 1);
            }
            return Err(AgentError {
                kind: AgentErrorKind::Internal,
                message: "synthetic save failure".into(),
                retryable: true,
                safe_for_model: false,
                error_code: None,
            });
        }
        // Like both hosts, the save is conditional on the held lease token
        // and version, so a concurrent writer of the row fences this owner.
        // Unless a test needs real version progression, only concurrent
        // writers advance the stored version past the held one.
        let mut slot = self.inner.borrow_mut();
        if slot.as_ref().is_some_and(|stored| {
            stored.version > session.version || stored.lease_token != session.lease_token
        }) {
            return Err(AgentError {
                kind: AgentErrorKind::Internal,
                message: "agent session lease or version was lost".into(),
                retryable: true,
                safe_for_model: false,
                error_code: None,
            });
        }
        if self.advance_version_on_save {
            session.version += 1;
        }
        *slot = Some(session.clone());
        self.saved_states.borrow_mut().push(session.clone());
        Ok(())
    }

    async fn latest_input_revision(
        &self,
        _conversation_id: &str,
    ) -> Result<Option<u64>, AgentError> {
        Ok(*self.latest_revision.borrow())
    }

    async fn settle_superseded(
        &self,
        stale_session: &PersistedAgentSession,
        _now: &str,
    ) -> Result<bool, AgentError> {
        *self.superseded_settles.borrow_mut() += 1;
        // Like the hosts, settling keeps the newer input already stored for
        // this conversation instead of writing the stale turn over it.
        let mut slot = self.inner.borrow_mut();
        let mut settled = stale_session.clone();
        if let Some(stored) = slot.as_ref() {
            let known = stale_session
                .conversation
                .iter()
                .map(|message| message.message_id.as_str())
                .collect::<HashSet<_>>();
            settled.conversation.extend(
                stored
                    .conversation
                    .iter()
                    .filter(|message| !known.contains(message.message_id.as_str()))
                    .cloned(),
            );
            settled.input_revision = settled.input_revision.max(stored.input_revision);
            settled.version = stored.version;
        }
        *slot = Some(settled);
        Ok(true)
    }
}

/// A scripted model: returns the queued turns in order, recording each request.
struct ScriptModel {
    turns: RefCell<std::collections::VecDeque<ModelTurn>>,
    requests: Rc<RefCell<Vec<ModelRequest>>>,
}

struct ProjectionMetricsModel {
    metrics: Rc<RefCell<Vec<crate::seam::ModelRequestProjectionMetrics>>>,
    requests: RefCell<Vec<ModelRequest>>,
}

// Agent-loop fixtures exercise complete provider requests, including the
// server-authored system prompt and API tool specifications. Keep their normal
// window realistic; tests that need a deliberately tight checkpoint window use
// CompressionScriptModel below.
const TEST_MODEL_CONTEXT_BYTES: usize = crate::MIN_MODEL_CONTEXT_TOKENS * 8;
const PROJECTION_TEST_MODEL_CONTEXT_BYTES: usize = crate::MIN_MODEL_CONTEXT_TOKENS * 512;

#[async_trait(?Send)]
impl ModelSeam for ProjectionMetricsModel {
    fn model_output_token_limit(&self, request: &ModelRequest) -> Result<i64, AgentError> {
        Ok(request
            .caller_output_hard_cap
            .unwrap_or(128_000)
            .min(128_000))
    }

    async fn context_policy(
        &self,
        _requirements: crate::model_capability::ModelRequirements,
    ) -> Result<crate::model_context::PinnedContextPolicy, AgentError> {
        crate::model_context::PinnedContextPolicy::new(
            SourceContextKey::derive(WireProtocol::OpenAiChatCompletions, "test", "test", "test"),
            1,
            PROJECTION_TEST_MODEL_CONTEXT_BYTES,
        )
        .map_err(model_context_error)
    }

    fn on_model_request_projected(&self, metrics: crate::seam::ModelRequestProjectionMetrics) {
        self.metrics.borrow_mut().push(metrics);
    }

    async fn call(
        &self,
        request: ModelRequest,
        _sink: &mut dyn TurnSink,
    ) -> Result<ModelTurn, AgentError> {
        self.requests.borrow_mut().push(request);
        Ok(answer("done"))
    }
}

/// A checkpoint-capable scripted model used to prove that compression is an
/// inline provider call, not a model→tool step or a user-visible stream.
struct CompressionScriptModel {
    turns: RefCell<std::collections::VecDeque<Result<ModelTurn, AgentError>>>,
    requests: Rc<RefCell<Vec<ModelRequest>>>,
    audits: Rc<RefCell<Vec<crate::seam::ContextCompressionAuditOutcome>>>,
    source: SourceContextKey,
    max_context_tokens: usize,
}

struct NoopHeartbeatGuard;
impl crate::seam::HeartbeatGuard for NoopHeartbeatGuard {}

struct UnhealthyHeartbeat;
impl crate::seam::LeaseHeartbeat for UnhealthyHeartbeat {
    fn start(
        &self,
        _conversation_id: String,
        _lease_token: u64,
    ) -> Box<dyn crate::seam::HeartbeatGuard> {
        Box::new(NoopHeartbeatGuard)
    }

    fn is_healthy(&self) -> bool {
        false
    }
}

#[async_trait(?Send)]
impl ModelSeam for CompressionScriptModel {
    fn model_output_token_limit(&self, request: &ModelRequest) -> Result<i64, AgentError> {
        Ok(request
            .caller_output_hard_cap
            .unwrap_or(128_000)
            .min(128_000))
    }

    async fn context_policy(
        &self,
        _requirements: crate::model_capability::ModelRequirements,
    ) -> Result<crate::model_context::PinnedContextPolicy, AgentError> {
        crate::model_context::PinnedContextPolicy::checkpoint_summary(
            self.source.clone(),
            1,
            self.max_context_tokens,
            1,
        )
        .map_err(model_context_error)
    }

    fn context_compression_provenance(
        &self,
        turn_id: &str,
        created_at: &str,
    ) -> Result<crate::model_context::CompressorProvenanceV1, AgentError> {
        Ok(crate::model_context::CompressorProvenanceV1 {
            source_context_key: self.source.as_str().to_string(),
            connection_revision: 1,
            model_profile_revision: 1,
            prompt_version: crate::model_context::CONTEXT_SUMMARY_PROMPT_VERSION.into(),
            schema_version: crate::model_context::CONTEXT_SUMMARY_SCHEMA_VERSION,
            provider_call_key: "c".repeat(64),
            created_at: created_at.into(),
            created_turn_id: turn_id.into(),
        })
    }

    async fn audit_context_compression(
        &self,
        outcome: crate::seam::ContextCompressionAuditOutcome,
    ) {
        self.audits.borrow_mut().push(outcome);
    }

    async fn call(
        &self,
        request: ModelRequest,
        sink: &mut dyn TurnSink,
    ) -> Result<ModelTurn, AgentError> {
        self.requests.borrow_mut().push(request);
        let turn = self
            .turns
            .borrow_mut()
            .pop_front()
            .expect("a scripted compression/main turn")?;
        sink.on_text_delta(&turn.text);
        Ok(turn)
    }
}
#[async_trait(?Send)]
impl ModelSeam for ScriptModel {
    fn model_output_token_limit(&self, request: &ModelRequest) -> Result<i64, AgentError> {
        Ok(request
            .caller_output_hard_cap
            .unwrap_or(128_000)
            .min(128_000))
    }

    async fn context_policy(
        &self,
        _requirements: crate::model_capability::ModelRequirements,
    ) -> Result<crate::model_context::PinnedContextPolicy, AgentError> {
        crate::model_context::PinnedContextPolicy::new(
            SourceContextKey::derive(WireProtocol::OpenAiChatCompletions, "test", "test", "test"),
            1,
            TEST_MODEL_CONTEXT_BYTES,
        )
        .map_err(|error| AgentError {
            kind: desk_agent_protocol::AgentErrorKind::Internal,
            message: error.to_string(),
            retryable: false,
            safe_for_model: true,
            error_code: None,
        })
    }

    async fn call(
        &self,
        request: ModelRequest,
        sink: &mut dyn TurnSink,
    ) -> Result<ModelTurn, AgentError> {
        // Like a host seam, give each call a session-unique id.
        let mut turn = self
            .turns
            .borrow_mut()
            .pop_front()
            .expect("a scripted turn");
        crate::model_input::lenient::normalize_model_turn(&mut turn, &request);
        self.requests.borrow_mut().push(request);
        sink.on_text_delta(&turn.text);
        Ok(turn)
    }
}

struct SupersedingModel {
    latest_revision: Rc<RefCell<Option<u64>>>,
}

#[async_trait(?Send)]
impl ModelSeam for SupersedingModel {
    fn model_output_token_limit(&self, request: &ModelRequest) -> Result<i64, AgentError> {
        Ok(request
            .caller_output_hard_cap
            .unwrap_or(128_000)
            .min(128_000))
    }

    async fn context_policy(
        &self,
        _requirements: crate::model_capability::ModelRequirements,
    ) -> Result<crate::model_context::PinnedContextPolicy, AgentError> {
        crate::model_context::PinnedContextPolicy::new(
            SourceContextKey::derive(WireProtocol::OpenAiChatCompletions, "test", "test", "test"),
            1,
            TEST_MODEL_CONTEXT_BYTES,
        )
        .map_err(model_context_error)
    }

    async fn call(
        &self,
        _request: ModelRequest,
        sink: &mut dyn TurnSink,
    ) -> Result<ModelTurn, AgentError> {
        *self.latest_revision.borrow_mut() = Some(1);
        let turn = answer("stale answer must be discarded");
        sink.on_text_delta(&turn.text);
        Ok(turn)
    }
}

/// A read-tool seam recording the calls it ran.
struct RecordingTools {
    calls: Rc<RefCell<Vec<String>>>,
    reply: String,
}

struct BackgroundReadTools {
    version_seen: std::cell::Cell<bool>,
    reads: Rc<RefCell<Vec<String>>>,
}

#[async_trait(?Send)]
impl ToolSeam for BackgroundReadTools {
    async fn run_read(&self, call: &ToolCall) -> Result<ToolRunOutput, AgentError> {
        self.reads.borrow_mut().push(call.name.clone());
        Ok(ToolRunOutput {
            ui_retirements: vec![],
            directory_registration: false,
            authorization: None,
            format: crate::seam::ToolOutputFormat::Text,
            content: format!("{}: ok", call.name),
            image_data_url: None,
            document_preview: None,
        })
    }

    fn read_requires_version(&self, call: &ToolCall) -> bool {
        call.name == "long_read"
    }

    async fn run_read_versioned(
        &self,
        call: &crate::resolved_call::ResolvedCall,
        ctx: &ExecContext,
        version: Option<&crate::action_version::ActionVersion>,
    ) -> crate::seam::ReadCompletion {
        if call.name != "long_read" {
            return crate::seam::ReadCompletion {
                outcome: self.run_read(call).await.map(|output| {
                    crate::seam::ReadOutcome::Completed {
                        output,
                        ok: true,
                        event_id: None,
                        data_envelope: None,
                        background_task: None,
                    }
                }),
                version_advance: None,
            };
        }
        let version = version.expect("adaptive remote read needs a persisted action fence");
        assert_eq!(version.tool_call_id, call.id);
        assert_eq!(ctx.agent_turn_fence.as_ref(), Some(&version.turn_fence));
        self.version_seen.set(true);
        crate::seam::ReadCompletion {
            outcome: Ok(crate::seam::ReadOutcome::Completed {
                output: ToolRunOutput {
                    ui_retirements: vec![],
                    directory_registration: false,
                    authorization: None,
                    format: crate::seam::ToolOutputFormat::Text,
                    content: crate::chat::background_task_running_result(
                        "read-task",
                        desk_agent_protocol::exec::ExecRunMode::Foreground,
                    ),
                    image_data_url: None,
                    document_preview: None,
                },
                ok: true,
                event_id: None,
                data_envelope: None,
                background_task: Some(crate::session::ActionIdentity::new(
                    17,
                    "read-task",
                    "read-execution",
                    crate::session::WorkKind::ComputerAction,
                )),
            }),
            version_advance: None,
        }
    }
}
#[async_trait(?Send)]
impl ToolSeam for RecordingTools {
    async fn resolve_directory_candidate(
        &self,
        path: &desk_agent_protocol::computer_use::FileDirectoryResolveParams,
    ) -> Result<desk_agent_protocol::computer_use::FileDirectoryResolveOutput, AgentError> {
        let desk_agent_protocol::computer_use::FileDirectoryResolveParams::Path { path } = path
        else {
            panic!("expected path")
        };
        self.calls
            .borrow_mut()
            .push(format!("resolve-directory:{path}"));
        Ok(
            desk_agent_protocol::computer_use::FileDirectoryResolveOutput {
                canonical_path: "/private/tmp/owner-only-path".into(),
                directory: desk_agent_protocol::computer_use::ObjectRef {
                    token: "not-for-model".into(),
                    snapshot_id: "device-generation".into(),
                    object_kind: desk_agent_protocol::computer_use::ObjectKind::Directory,
                },
                verified_files: Vec::new(),
            },
        )
    }
    async fn run_read(&self, call: &ToolCall) -> Result<ToolRunOutput, AgentError> {
        self.calls.borrow_mut().push(call.name.clone());
        Ok(ToolRunOutput {
            ui_retirements: vec![],
            directory_registration: false,
            authorization: None,
            format: crate::seam::ToolOutputFormat::Text,
            content: format!("{}: {}", call.name, self.reply),
            image_data_url: None,
            document_preview: None,
        })
    }
}

fn read_tool(name: &str, cap: Capability) -> RegisteredTool {
    RegisteredTool {
        spec: ToolSpec {
            name: name.into(),
            description: "read".into(),
            parameters_schema: serde_json::json!({"type":"object"}),
        },
        required_device_capability: Some(cap),
        effect: ToolEffect::ReadOnly,
    }
}

fn scope() -> AgentScope {
    AgentScope {
        granted: vec![
            Capability::SystemReadInfo,
            Capability::SystemReadContainerLogs,
        ],
        expires_at: None,
        policy_name: None,
    }
}

fn claim() -> ClaimTurnParams {
    ClaimTurnParams {
        conversation_id: "conv".into(),
        actor_id: "actor".into(),
        device_id: "device".into(),
        policy_revision: 1,
        current_pdp_scope: scope(),
        turn_id: "turn-1".into(),
        request_id: Some("req".into()),
        connection_id: Some("conn".into()),
        trigger_origin: crate::session::TriggerOrigin::User,
        now: "2026-06-20T00:00:00Z".into(),
    }
}

#[test]
fn compression_failure_errors_are_closed_and_provider_failures_are_classified() {
    use crate::seam::ContextCompressionFailureKind as Kind;

    let categories = [
        Kind::InputTooLarge,
        Kind::ProviderRejected,
        Kind::ProviderTimeout,
        Kind::Truncated,
        Kind::InvalidSchema,
        Kind::UnsafeOutput,
        Kind::SummaryTooLarge,
        Kind::ProtectedStateTooLarge,
        Kind::ProtectedReplayUnsafe,
        Kind::StaleContext,
        Kind::UnsupportedEndpoint,
        Kind::InvalidEffectiveBudget,
        Kind::AttemptExhausted,
    ];
    let names = categories
        .iter()
        .map(|kind| kind.as_str())
        .collect::<std::collections::HashSet<_>>();
    assert_eq!(names.len(), categories.len());
    let error = context_compression_error(Kind::InvalidSchema);
    assert_eq!(
        error.message,
        "model context compression failed: invalid_schema"
    );
    assert!(!error.message.contains("provider-secret"));
    let truncated = context_compression_error(Kind::Truncated);
    assert!(truncated.message.contains("original history retained"));
    assert!(truncated.message.contains("summary maximum output tokens"));
    assert!(truncated.message.contains("model runtime output limit"));
    assert!(!truncated.retryable);
    assert_eq!(
        truncated.error_code,
        Some(desk_utils::error::DeskErrorCode::AI_CONTEXT_SUMMARY_OUTPUT_TRUNCATED.code())
    );

    let provider_error = |kind, message: &str| AgentError {
        kind,
        message: message.into(),
        retryable: false,
        safe_for_model: true,
        error_code: None,
    };
    assert_eq!(
        compression_failure_for_provider_error(&provider_error(
            desk_agent_protocol::AgentErrorKind::TransportError,
            "provider stream made no upstream progress"
        )),
        Kind::ProviderTimeout
    );
    assert_eq!(
        compression_failure_for_provider_error(&provider_error(
            desk_agent_protocol::AgentErrorKind::TransportError,
            "invalid output limit: manual budget exceeds cap"
        )),
        Kind::InvalidEffectiveBudget
    );
    assert_eq!(
        compression_failure_for_provider_error(&provider_error(
            desk_agent_protocol::AgentErrorKind::TransportError,
            "wire protocol is not implemented"
        )),
        Kind::UnsupportedEndpoint
    );
}

fn answer(text: &str) -> ModelTurn {
    ModelTurn {
        text: text.into(),
        stop_reason: StopReason::EndTurn,
        provider_meta: ProviderResponseMeta::without_reasoning(StopReason::EndTurn),
        ..Default::default()
    }
}

fn thinking_answer(text: &str) -> ModelTurn {
    let mut turn = answer(text);
    turn.provider_meta.reasoning_observed = true;
    turn.provider_meta.display_reasoning = Some("bounded display".into());
    turn.provider_meta.replay = Some(ReplayDisposition::Present {
        envelope: crate::replay::ProviderReplayEnvelope::new(
            crate::replay::ReplayCodec::OpenAiReasoningContent,
            SourceContextKey::derive(WireProtocol::OpenAiChatCompletions, "test", "test", "test"),
            serde_json::json!("complete opaque reasoning for protocol replay"),
        ),
    });
    turn
}

fn tool_use(id: &str, name: &str) -> ModelTurn {
    tool_use_args(
        id,
        name,
        if name == "command_run" {
            r#"{"shell":"bash","command":"pwd","timeout_ms":10000}"#
        } else {
            "{}"
        },
    )
}

fn replayable_calls(
    id: impl Into<String>,
    text: impl Into<String>,
    calls: Vec<ToolCallRef>,
) -> ChatMessage {
    ChatMessage::agent_tool_calls_with_replay(id, text, calls, tool_meta().replay.unwrap())
}

fn tool_meta() -> ProviderResponseMeta {
    let source_context_key =
        SourceContextKey::derive(WireProtocol::OpenAiChatCompletions, "test", "test", "test");
    ProviderResponseMeta {
        context_observation: None,
        thinking_prefix: None,
        cache_projection: None,
        stop_reason: StopReason::ToolUse,
        replay: Some(ReplayDisposition::NotRequired { source_context_key }),
        ..Default::default()
    }
}

fn tool_use_args(id: &str, name: &str, args: &str) -> ModelTurn {
    ModelTurn {
        stop_reason: StopReason::ToolUse,
        tool_calls: vec![ToolCall {
            id: id.into(),
            name: name.into(),
            arguments_json: args.into(),
        }],
        provider_meta: tool_meta(),
        ..Default::default()
    }
}

#[tokio::test]
async fn model_format_errors_stop_dispatch_and_allow_a_corrected_call() {
    let mut seeded = PersistedAgentSession::new(
        "conv",
        "actor",
        "device",
        1,
        scope(),
        "2026-06-20T00:00:00Z",
    );
    seeded.surface = AgentSessionSurface::AiAgent;
    seeded.input_revision = 1;
    seeded.latest_input_seq = 1;
    seeded.focus_epoch.input_revision = 1;
    let sess = MemSession {
        inner: RefCell::new(Some(seeded)),
        ..Default::default()
    };
    let mut tool = read_tool("sysinfo", Capability::SystemReadInfo);
    tool.spec.parameters_schema = serde_json::json!({"type":"object","additionalProperties":false,"required":["fields"],"properties":{"fields":{"type":"array","minItems":1,"uniqueItems":true,"items":{"type":"string","enum":["os","cpu"]}}}});
    let registry = vec![tool];
    let requests = Rc::new(RefCell::new(Vec::new()));
    let model = ScriptModel {
        turns: RefCell::new(
            [
                tool_use_args("bad", "sysinfo", r#"{"fields":["os","os"]}"#),
                tool_use_args("good", "sysinfo", r#"{"fields":["os"]}"#),
                answer("corrected"),
            ]
            .into(),
        ),
        requests: requests.clone(),
    };
    let tools = RecordingTools {
        calls: Rc::new(RefCell::new(Vec::new())),
        reply: "observed".into(),
    };
    let clock = || "2026-06-20T00:00:01Z".to_string();
    let outcome = run_agent_turn(
        &deps(&sess, &model, &tools, &registry, &clock),
        claim(),
        ChatMessage::text("user", ChatRole::User, "read the OS"),
        &mut NullTurnSink,
    )
    .await
    .unwrap();
    assert_eq!(outcome, LoopOutcome::Answered("corrected".into()));
    assert_eq!(*tools.calls.borrow(), vec!["sysinfo"]);
    let requests = requests.borrow();
    assert!(
        requests[1]
            .messages
            .iter()
            .any(|message| message.tool_call_id.as_deref() == Some("bad")
                && message.text.contains("duplicate array item"))
    );
}

#[tokio::test]
async fn host_normalized_inputs_are_stored_and_reach_the_next_request() {
    let sess = MemSession::default();
    let registry = vec![read_tool("sysinfo", Capability::SystemReadInfo)];
    let mut first = tool_use_args("good", "sysinfo", "{}");
    first.provider_meta.normalized_inputs.insert(
        "good".into(),
        crate::model_input::lenient::NormalizedInput {
            original: r#"{"verbose":true}"#.into(),
            notice: "Ignored unsupported input fields: verbose.".into(),
        },
    );
    let requests = Rc::new(RefCell::new(Vec::new()));
    let model = ScriptModel {
        turns: RefCell::new([first, answer("done")].into()),
        requests: requests.clone(),
    };
    let tools = RecordingTools {
        calls: Rc::new(RefCell::new(Vec::new())),
        reply: "{\"os\":\"macOS\"}".into(),
    };
    let clock = || "2026-06-20T00:00:01Z".to_string();
    run_agent_turn(
        &deps(&sess, &model, &tools, &registry, &clock),
        claim(),
        ChatMessage::text("user", ChatRole::User, "read the OS"),
        &mut NullTurnSink,
    )
    .await
    .unwrap();
    let stored = sess.inner.borrow().clone().unwrap();
    assert!(stored.conversation.iter().any(|message| {
        message
            .normalized_inputs
            .get("good")
            .is_some_and(|input| input.notice == "Ignored unsupported input fields: verbose.")
    }));
    let wire = crate::ui_model_ids::project_request(&requests.borrow()[1]);
    let call = wire
        .messages
        .iter()
        .flat_map(|message| &message.tool_calls)
        .find(|call| call.id == "good")
        .unwrap();
    assert_eq!(call.arguments_json, r#"{"verbose":true}"#);
    let result = wire
        .messages
        .iter()
        .find(|message| message.tool_call_id.as_deref() == Some("good"))
        .unwrap();
    assert!(
        result
            .text
            .contains("Ignored unsupported input fields: verbose."),
        "{}",
        result.text
    );
}

struct Collector(Rc<RefCell<String>>);
impl TurnSink for Collector {
    fn on_text_delta(&mut self, delta: &str) {
        self.0.borrow_mut().push_str(delta);
    }
}

fn deps<'a>(
    sess: &'a MemSession,
    model: &'a dyn ModelSeam,
    tools: &'a dyn ToolSeam,
    registry: &'a [RegisteredTool],
    clock: &'a dyn Fn() -> String,
) -> LoopDeps<'a> {
    LoopDeps {
        response_locale: None,
        interactive_user_home: None,
        interactive_user_home_incarnation: None,
        session_seam: sess,
        model,
        tools,
        content_safety: crate::content_safety::ContentSafetyMode::Disabled,
        registry,
        provider_registry: None,
        capability_inventory: None,
        capability_permission_candidates: &[],
        capability_catalog_metrics: None,
        response_format: ResponseFormatSpec::None,
        system_prompt: crate::agentic_prompt::build_agentic_system_message(None),
        max_steps_per_turn: crate::MAX_STEPS_PER_TURN,
        max_same_tool_per_turn: crate::MAX_SAME_TOOL_PER_TURN,
        clock,
        heartbeat: None,
        known_secrets: Default::default(),
    }
}

/// A turn that answers immediately: no tools advertised get called, the
/// agent text is appended, and the turn settles to Idle.
#[tokio::test]
async fn answers_without_tools() {
    let sess = MemSession::default();
    let model = ScriptModel {
        turns: RefCell::new([answer("all good")].into()),
        requests: Rc::new(RefCell::new(vec![])),
    };
    let tools = RecordingTools {
        calls: Rc::new(RefCell::new(vec![])),
        reply: "x".into(),
    };
    let reg = vec![read_tool("sysinfo", Capability::SystemReadInfo)];
    let clock = || "2026-06-20T00:00:01Z".to_string();
    let mut out = String::new();
    let mut sink = Collector(Rc::new(RefCell::new(String::new())));
    let user = ChatMessage::text("u", ChatRole::User, "how is it?");
    let outcome = run_agent_turn(
        &deps(&sess, &model, &tools, &reg, &clock),
        claim(),
        user,
        &mut sink,
    )
    .await
    .unwrap();
    out.push_str(sink.0.borrow().as_str());

    assert_eq!(outcome, LoopOutcome::Answered("all good".into()));
    assert!(tools.calls.borrow().is_empty());
    assert_eq!(out, "all good");
    let s = sess.inner.borrow();
    let s = s.as_ref().unwrap();
    assert_eq!(s.turn_state, TurnState::Idle);
    // user + agent.
    assert_eq!(s.conversation.len(), 2);
    // The model was offered the granted read tool.
    assert_eq!(model.requests.borrow()[0].tools.len(), 1);
}

#[tokio::test]
async fn targetless_agent_answers_without_advertising_device_tools() {
    let mut claim = claim();
    claim.device_id.clear();
    claim.current_pdp_scope.granted.clear();
    let mut session = PersistedAgentSession::new(
        &claim.conversation_id,
        &claim.actor_id,
        "",
        claim.policy_revision,
        claim.current_pdp_scope.clone(),
        &claim.now,
    );
    session.surface = AgentSessionSurface::AiAgent;
    session.input_revision = 1;
    session.latest_input_seq = 1;
    session.bind_agent_input_targets(&[]).unwrap();
    let sess = MemSession {
        inner: RefCell::new(Some(session)),
        ..MemSession::default()
    };
    let model = ScriptModel {
        turns: RefCell::new([answer("I can help with that")].into()),
        requests: Rc::new(RefCell::new(vec![])),
    };
    let tools = RecordingTools {
        calls: Rc::new(RefCell::new(vec![])),
        reply: "unexpected device tool".into(),
    };
    let registry = [read_tool("sysinfo", Capability::SystemReadInfo)];
    let clock = || "2026-06-20T00:00:01Z".to_string();
    let outcome = run_agent_turn(
        &deps(&sess, &model, &tools, &registry, &clock),
        claim,
        ChatMessage::text("u", ChatRole::User, "Help me plan a test"),
        &mut NullTurnSink,
    )
    .await
    .unwrap();
    assert_eq!(
        outcome,
        LoopOutcome::Answered("I can help with that".into())
    );
    assert!(tools.calls.borrow().is_empty());
    assert_eq!(
        model.requests.borrow()[0]
            .tools
            .iter()
            .map(|tool| tool.name.as_str())
            .collect::<Vec<_>>(),
        [crate::tool_names::SKILL_LOAD]
    );
    let stored = sess.inner.borrow();
    let stored = stored.as_ref().unwrap();
    assert_eq!(stored.turn_state, TurnState::Idle);
    assert!(stored.has_admitted_targetless_input());
    assert!(
        stored
            .conversation
            .iter()
            .any(|message| message.text == "I can help with that")
    );
}

#[tokio::test]
async fn plain_answer_replay_survives_reopen_and_completion_resume() {
    let sess = MemSession::default();
    let model = ScriptModel {
        turns: RefCell::new(
            [
                thinking_answer("waiting for background results"),
                answer("done"),
            ]
            .into(),
        ),
        requests: Rc::new(RefCell::new(vec![])),
    };
    let tools = RecordingTools {
        calls: Rc::new(RefCell::new(vec![])),
        reply: "unused".into(),
    };
    let reg = vec![read_tool("sysinfo", Capability::SystemReadInfo)];
    let clock = || "2026-06-20T00:00:01Z".to_string();
    let runtime = deps(&sess, &model, &tools, &reg, &clock);
    run_agent_turn(
        &runtime,
        claim(),
        ChatMessage::text("u", ChatRole::User, "investigate"),
        &mut NullTurnSink,
    )
    .await
    .unwrap();
    let encoded = sess
        .inner
        .borrow()
        .as_ref()
        .unwrap()
        .encode_json_for_storage()
        .unwrap();
    let mut reopened = PersistedAgentSession::decode_json(&encoded).unwrap();
    reopened.conversation.push(ChatMessage::system_event(
        "completion",
        "Background task completed",
    ));
    *sess.inner.borrow_mut() = Some(reopened);
    let mut completion = claim();
    completion.turn_id = "completion-turn".into();
    completion.trigger_origin = TriggerOrigin::WorkCompletion {
        kind: crate::session::WorkKind::AgentExec,
    };
    assert_eq!(
        resume_agent_turn(&runtime, completion, &mut NullTurnSink)
            .await
            .unwrap(),
        LoopOutcome::Answered("done".into())
    );
    let requests = model.requests.borrow();
    let first_answer = requests[1]
        .messages
        .iter()
        .find(|message| message.text == "waiting for background results")
        .unwrap();
    assert!(first_answer.tool_calls.is_empty());
    assert_eq!(first_answer.reasoning.as_deref(), Some("bounded display"));
    let Some(ReplayDisposition::Present { envelope }) = &first_answer.replay_disposition else {
        panic!("plain answer lost provider replay")
    };
    assert_eq!(
        envelope.payload.as_str(),
        Some("complete opaque reasoning for protocol replay")
    );
    assert!(!requests[1].tools.is_empty());
    assert_eq!(
        requests[1]
            .messages
            .iter()
            .filter(|m| m.role == ChatRole::User)
            .count(),
        1
    );
}

#[tokio::test]
async fn conversation_history_is_explicit_bounded_and_charged_to_current_focus() {
    use desk_agent_protocol::data_lineage::DestinationIdentity;

    let destination = DestinationIdentity::Model {
        connection_id: "gateway".into(),
        connection_revision: 1,
        model_id: "model".into(),
        profile_revision: 1,
    };
    let source =
        SourceContextKey::derive(WireProtocol::OpenAiChatCompletions, "test", "test", "test");
    let max_context_tokens = crate::MIN_MODEL_CONTEXT_TOKENS * 8;
    let seed_policy = crate::model_context::PinnedContextPolicy::checkpoint_summary(
        source.clone(),
        1,
        max_context_tokens,
        1,
    )
    .unwrap()
    .with_request_overhead_tokens(
        crate::model_context::PinnedContextPolicy::checkpoint_summary(
            source.clone(),
            1,
            max_context_tokens,
            1,
        )
        .unwrap()
        .base_input_limit_tokens()
            - 2048,
    )
    .unwrap();
    let mut seeded = PersistedAgentSession::new(
        "conv",
        "actor",
        "device",
        1,
        scope(),
        "2026-09-03T00:00:00Z",
    );
    seeded.input_revision = 1;
    seeded.latest_input_seq = 1;
    seeded.focus_epoch.input_revision = 1;
    for (id, role, text) in [
        (
            "u-old",
            ChatRole::User,
            format!("older question {}", "x".repeat(2200 * 4)),
        ),
        ("a-old", ChatRole::Assistant, "older answer".into()),
    ] {
        let mut message = crate::model_message_labels::model_bound_user_message(
            id.into(),
            text,
            destination.clone(),
        )
        .unwrap();
        message.role = role;
        seeded.conversation.push(message);
    }
    let mut expired = crate::model_message_labels::model_bound_user_message(
        "expired-old".into(),
        "historical answer remains available".into(),
        destination,
    )
    .unwrap();
    expired.role = ChatRole::Assistant;
    expired
        .data_envelope
        .as_mut()
        .unwrap()
        .retention
        .expires_at_unix_ms = Some(1);
    seeded.conversation.push(expired);
    // Seed a real checkpoint covering `u-old..=expired-old` so the active view
    // adopts a checkpoint and exposes `load_conversation_history`.
    let crate::model_context::ContextBuildPlan::NeedsCompression(plan) =
        crate::model_context::plan_model_context(
            &seeded.conversation,
            &seeded.model_context_state,
            &seed_policy,
            seeded.version,
        )
        .unwrap()
    else {
        panic!("expected seed compression plan");
    };
    let validated = crate::model_context::parse_validated_context_summary(
        r#"{"goals":[{"text":"Earlier goal","source_message_ids":["u-old"]}],"historical_constraints":[],"reported_observations":[],"completed_actions":[],"unresolved_questions":[],"next_steps":[],"important_identifiers":[],"omitted_evidence":[]}"#,
        &plan,
        crate::model_context::CompressorProvenanceV1 {
            source_context_key: source.as_str().to_string(),
            connection_revision: 1,
            model_profile_revision: 1,
            prompt_version: crate::model_context::CONTEXT_SUMMARY_PROMPT_VERSION.into(),
            schema_version: crate::model_context::CONTEXT_SUMMARY_SCHEMA_VERSION,
            provider_call_key: "c".repeat(64),
            created_at: "2026-09-03T00:00:00Z".into(),
            created_turn_id: "seed-turn".into(),
        },
    )
    .unwrap();
    let (mut state, _, _) = crate::model_context::apply_validated_checkpoint(
        &plan,
        validated,
        &seeded.conversation,
        &seeded.model_context_state,
        seeded.version,
    )
    .unwrap();
    // Re-key the seed checkpoint to the runtime policy key (`request_overhead_tokens`
    // is excluded from `ContextPolicyKey`, so `seed_policy.key()` already matches).
    let _ = &mut state;
    seeded.model_context_state = state;
    let sess = MemSession {
        inner: RefCell::new(Some(seeded)),
        ..Default::default()
    };
    let requests = Rc::new(RefCell::new(Vec::new()));
    let model = CompressionScriptModel {
        source,
        max_context_tokens,
        turns: RefCell::new(
            [
                Ok(tool_use_args(
                    "history-1",
                    crate::tool_names::CONVERSATION_LOAD_HISTORY,
                    r#"{"limit":3}"#,
                )),
                Ok(answer("history loaded")),
            ]
            .into(),
        ),
        requests,
        audits: Rc::new(RefCell::new(Vec::new())),
    };
    let tools = RecordingTools {
        calls: Rc::new(RefCell::new(Vec::new())),
        reply: "unused".into(),
    };
    let registry = crate::conversation_history::conversation_history_tool_registry();
    let clock = || "2026-09-03T00:00:01Z".to_string();

    let outcome = run_agent_turn(
        &deps(&sess, &model, &tools, &registry, &clock),
        claim(),
        ChatMessage::text("u-current", ChatRole::User, "unrelated current question"),
        &mut NullTurnSink,
    )
    .await
    .unwrap();

    assert_eq!(outcome, LoopOutcome::Answered("history loaded".into()));
    assert!(tools.calls.borrow().is_empty());
    let stored = sess.inner.borrow();
    let stored = stored.as_ref().unwrap();
    assert_eq!(stored.focus_epoch.history_lookup_calls, 1);
    assert!(stored.focus_epoch.history_result_bytes > 0);
    let history_result = stored
        .conversation
        .iter()
        .find(|message| message.tool_call_id.as_deref() == Some("history-1"))
        .expect("persisted bounded history result");
    assert!(history_result.text.contains("older question"));
    assert!(history_result.text.contains("older answer"));
    assert!(
        history_result
            .text
            .contains("historical answer remains available")
    );
    assert!(history_result.text.contains("\"unavailable_count\":0"));
    assert!(!history_result.text.contains("unrelated current question"));
    assert_eq!(
        history_result
            .data_envelope
            .as_ref()
            .unwrap()
            .provenance
            .source_envelope_ids
            .len(),
        3
    );
}

#[tokio::test]
async fn response_locale_survives_serialization_and_missing_resume_preference() {
    let sess = MemSession::default();
    let model = ScriptModel {
        turns: RefCell::new([answer("first"), answer("second"), answer("completed")].into()),
        requests: Rc::new(RefCell::new(Vec::new())),
    };
    let tools = RecordingTools {
        calls: Rc::new(RefCell::new(Vec::new())),
        reply: "unused".into(),
    };
    let clock = || "2026-09-05T00:00:00Z".to_string();
    let registry = vec![];
    let mut loop_deps = deps(&sess, &model, &tools, &registry, &clock);
    loop_deps.response_locale = Some("zh-CN".into());
    run_agent_turn(
        &loop_deps,
        claim(),
        ChatMessage::text("u1", ChatRole::User, "first"),
        &mut NullTurnSink,
    )
    .await
    .unwrap();
    let encoded = sess
        .inner
        .borrow()
        .as_ref()
        .unwrap()
        .encode_json_for_storage()
        .unwrap();
    *sess.inner.borrow_mut() = Some(PersistedAgentSession::decode_json(&encoded).unwrap());
    loop_deps.response_locale = None;
    let mut next_claim = claim();
    next_claim.turn_id = "second-turn".into();
    run_agent_turn(
        &loop_deps,
        next_claim,
        ChatMessage::text("u2", ChatRole::User, "second"),
        &mut NullTurnSink,
    )
    .await
    .unwrap();
    assert_eq!(
        sess.inner
            .borrow()
            .as_ref()
            .unwrap()
            .response_locale
            .as_deref(),
        Some("zh-CN")
    );
    let mut completion_claim = claim();
    completion_claim.turn_id = "completion-turn".into();
    completion_claim.trigger_origin = crate::session::TriggerOrigin::WorkCompletion {
        kind: crate::session::WorkKind::AgentExec,
    };
    loop_deps.response_locale = Some("en-US".into());
    resume_agent_turn(&loop_deps, completion_claim, &mut NullTurnSink)
        .await
        .unwrap();
    assert_eq!(
        sess.inner
            .borrow()
            .as_ref()
            .unwrap()
            .response_locale
            .as_deref(),
        Some("zh-CN")
    );
    assert_eq!(model.requests.borrow().len(), 3);
    for request in model.requests.borrow().iter() {
        assert!(request.messages[0].text.contains("locale zh-CN"));
    }
}

#[tokio::test]
async fn capability_discovery_explicitly_replaces_working_set_without_persisting_schema() {
    use desk_agent_protocol::capability_provider::CapabilityBlockedReason;

    let providers = crate::ai_agent::ai_agent_provider_registry();
    let target = providers
        .capability_for_tool("system_read_info")
        .expect("system info descriptor")
        .registered_tool();
    let inventory = providers
        .providers()
        .flat_map(|provider| {
            provider.capabilities.iter().map(|capability| {
                let ready = capability.tool_spec.name == target.name();
                crate::capability_availability::CapabilityAvailability {
                    provider_id: provider.wire.provider_id.clone(),
                    capability_id: capability.wire.capability_id.clone(),
                    tool_name: capability.tool_spec.name.clone(),
                    compiled: true,
                    enabled: true,
                    connected: ready,
                    ready,
                    reason: (!ready).then_some(CapabilityBlockedReason::AdapterUnavailable),
                }
            })
        })
        .collect::<Vec<_>>();
    let mut seeded = PersistedAgentSession::new(
        "conv",
        "actor",
        "device",
        1,
        AgentScope {
            granted: vec![
                target
                    .required_device_capability
                    .expect("system info requires a device capability"),
            ],
            expires_at: None,
            policy_name: None,
        },
        "2026-09-03T00:00:00Z",
    );
    seeded.surface = AgentSessionSurface::AiAgent;
    seeded.input_revision = 1;
    seeded.latest_input_seq = 1;
    seeded.focus_epoch.input_revision = 1;
    seeded.capability_disclosure.focus_input_revision = 1;
    seeded.capability_disclosure.updated_input_revision = 1;
    seeded.capability_disclosure.loaded_tool_names = vec!["web_search".into()];
    let sess = MemSession {
        inner: RefCell::new(Some(seeded)),
        ..Default::default()
    };
    let requests = Rc::new(RefCell::new(Vec::new()));
    let model = ScriptModel {
        turns: RefCell::new(
            [
                tool_use_args(
                    "load-1",
                    crate::tool_names::DESCRIBE_TOOLS,
                    r#"{"tool_names":["system_read_info"],"replace":true}"#,
                ),
                answer("ready"),
            ]
            .into(),
        ),
        requests: requests.clone(),
    };
    let tools = RecordingTools {
        calls: Rc::new(RefCell::new(Vec::new())),
        reply: "unused".into(),
    };
    let mut registry = vec![target];
    registry.extend(crate::capability_disclosure::capability_discovery_tool_registry());
    let clock = || "2026-09-03T00:00:01Z".to_string();
    let deps = LoopDeps {
        response_locale: None,
        interactive_user_home: None,
        interactive_user_home_incarnation: None,
        session_seam: &sess,
        model: &model,
        tools: &tools,
        content_safety: crate::content_safety::ContentSafetyMode::Disabled,
        registry: &registry,
        provider_registry: Some(&providers),
        capability_inventory: Some(&inventory),
        capability_permission_candidates: &[],
        capability_catalog_metrics: None,
        response_format: ResponseFormatSpec::None,
        system_prompt: crate::agentic_prompt::build_agentic_system_message(None),
        max_steps_per_turn: crate::MAX_STEPS_PER_TURN,
        max_same_tool_per_turn: crate::MAX_SAME_TOOL_PER_TURN,
        clock: &clock,
        heartbeat: None,
        known_secrets: Default::default(),
    };
    let outcome = run_agent_turn(
        &deps,
        ClaimTurnParams {
            current_pdp_scope: AgentScope {
                granted: vec![Capability::SystemReadInfo],
                expires_at: None,
                policy_name: None,
            },
            ..claim()
        },
        ChatMessage::text("u", ChatRole::User, "load system information capability"),
        &mut NullTurnSink,
    )
    .await
    .unwrap();

    assert_eq!(outcome, LoopOutcome::Answered("ready".into()));
    let requests = requests.borrow();
    assert_eq!(requests.len(), 2);
    assert!(
        !requests[0]
            .tools
            .iter()
            .any(|tool| tool.name == "system_read_info")
    );
    assert!(
        requests[1]
            .tools
            .iter()
            .any(|tool| tool.name == "system_read_info")
    );
    assert!(requests.iter().all(|request| {
        !request.messages[0].text.contains("\"input_schema\"")
            && !request.messages[0].text.contains("\"description\"")
    }));
    let stored = sess.inner.borrow();
    let stored = stored.as_ref().unwrap();
    assert_eq!(
        stored.capability_disclosure.loaded_tool_names,
        ["system_read_info"]
    );
    let receipt = stored
        .conversation
        .iter()
        .find(|message| message.tool_call_id.as_deref() == Some("load-1"))
        .expect("short discovery receipt");
    assert_eq!(receipt.text, r#"{"loaded":["system_read_info"]}"#);
    assert!(!receipt.text.contains("input_schema"));
}

#[tokio::test]
async fn ai_agent_request_ends_with_server_input_watermark() {
    let mut seeded = PersistedAgentSession::new(
        "conv",
        "actor",
        "device",
        1,
        scope(),
        "2026-06-20T00:00:00Z",
    );
    seeded.surface = AgentSessionSurface::AiAgent;
    seeded.input_revision = 3;
    seeded.latest_input_seq = 3;
    let sess = MemSession {
        inner: RefCell::new(Some(seeded)),
        ..Default::default()
    };
    let requests = Rc::new(RefCell::new(vec![]));
    let model = ScriptModel {
        turns: RefCell::new([answer("done")].into()),
        requests: requests.clone(),
    };
    let tools = RecordingTools {
        calls: Rc::new(RefCell::new(vec![])),
        reply: "unused".into(),
    };
    let clock = || "2026-06-20T00:00:01Z".to_string();
    run_agent_turn(
        &deps(&sess, &model, &tools, &[], &clock),
        claim(),
        ChatMessage::text("u", ChatRole::User, "latest request"),
        &mut NullTurnSink,
    )
    .await
    .unwrap();

    let requests = requests.borrow();
    let marker = requests[0].messages.last().unwrap();
    assert_eq!(marker.role, ChatRole::SystemEvent);
    assert!(marker.text.contains("input_revision=3"));
    assert!(marker.text.contains("newest user message"));
}

#[tokio::test]
async fn completed_goal_hint_exposes_identity_without_laundering_prior_result() {
    let mut seeded = PersistedAgentSession::new(
        "conv",
        "actor",
        "device",
        1,
        scope(),
        "2026-06-20T00:00:00Z",
    );
    seeded.surface = AgentSessionSurface::AiAgent;
    seeded.input_revision = 3;
    seeded.latest_input_seq = 3;
    let mut previous = crate::goal::GoalRun::new(
        "prior-goal".into(),
        "conv".into(),
        "actor".into(),
        crate::dynamic_run::AgentInputTarget::fixed("device".into()),
        "device".into(),
        "Private previous request".into(),
        "old-input".into(),
        crate::goal::GoalOpening::OwnerRequest,
        crate::goal::GoalModelBinding {
            connection_id: "gateway".into(),
            connection_revision: 1,
            profile_revision: 1,
            model_id: "model".into(),
        },
        1,
        1_000,
        crate::goal::GoalLimits::default(),
    )
    .unwrap();
    previous.claim_slice(1_001).unwrap();
    previous
        .finish_slice(
            1,
            1,
            1,
            &crate::goal::GoalControl::Complete {
                summary: "Private completed result".into(),
                evidence_ids: vec!["receipt".into()],
            },
            true,
            true,
            4,
            vec![],
            1_002,
        )
        .unwrap();
    let sess = MemSession {
        inner: RefCell::new(Some(seeded)),
        latest_completed_goal: Some(previous),
        ..Default::default()
    };
    let requests = Rc::new(RefCell::new(vec![]));
    let model = ScriptModel {
        turns: RefCell::new([answer("done")].into()),
        requests: requests.clone(),
    };
    let tools = RecordingTools {
        calls: Rc::new(RefCell::new(vec![])),
        reply: "unused".into(),
    };
    let clock = || "2026-06-20T00:00:01Z".to_string();
    run_agent_turn(
        &deps(&sess, &model, &tools, &[], &clock),
        claim(),
        ChatMessage::text("u", ChatRole::User, "That goal is unfinished"),
        &mut NullTurnSink,
    )
    .await
    .unwrap();
    let requests = requests.borrow();
    let hint = requests[0]
        .messages
        .iter()
        .find(|message| message.text.contains("server_completed_goal_hint"))
        .expect("server-completed goal hint");
    assert!(hint.text.contains("prior-goal"));
    assert!(!hint.text.contains("Private previous request"));
    assert!(!hint.text.contains("Private completed result"));
}

#[tokio::test]
async fn ai_agent_user_followup_reprojects_latest_browser_page_ref() {
    use desk_agent_protocol::browser_control::{
        BROWSER_CONTROL_SCHEMA_VERSION, BrowserActionOutcome, BrowserActionResult,
        BrowserAdapterRef, BrowserEngineKind, BrowserOrigin, BrowserOriginKind, BrowserPageRef,
    };
    use desk_agent_protocol::data_lineage::{
        DATA_ENVELOPE_SCHEMA_VERSION, DataEnvelope, DataProvenance, RetentionBoundary, Sensitivity,
    };

    let mut seeded = PersistedAgentSession::new(
        "conv",
        "actor",
        "device",
        1,
        scope(),
        "2026-06-20T00:00:00Z",
    );
    seeded.surface = AgentSessionSurface::AiAgent;
    let page = BrowserPageRef {
        schema_version: BROWSER_CONTROL_SCHEMA_VERSION,
        adapter: BrowserAdapterRef {
            engine: BrowserEngineKind::ChromeExtension,
            device_id: "device".into(),
            os_session_id: "session-1".into(),
            browser_major_version: 151,
            browser_version: "151.0.0.0".into(),
            adapter_id: "lcxbox-browser-extension".into(),
            adapter_version: "0.1.0".into(),
            profile_incarnation: "profile-1".into(),
            connection_revision: 3,
        },
        page_id: "gmail-page-after-compression".into(),
        page_incarnation: "gmail-document-1".into(),
        origin: BrowserOrigin {
            kind: BrowserOriginKind::Https,
            host_ascii: "mail.google.com".into(),
            port: 443,
        },
        document_revision: 1,
        url_sha256: "b".repeat(64),
        observed_at_unix_ms: 100,
    };
    let result = BrowserActionResult {
        schema_version: BROWSER_CONTROL_SCHEMA_VERSION,
        call_id: "browser-call-followup".into(),
        outcome: BrowserActionOutcome::PageOpened,
        page: page.clone(),
        snapshot: None,
        form_readback: Vec::new(),
        completed_at_unix_ms: 101,
    };
    let completion_text = serde_json::json!({
        "work_id": "13",
        "action_request_id": "browser-call-followup",
        "execution_generation": "generation-browser-call-followup",
        "result": "verified",
        "facts": [{
            "index": 0,
            "changed": true,
            "verified": true,
            "summary": "browser action completed with bounded semantic read-back"
        }],
        "message": "browser adapter returned a typed, page-bound result",
        "output": {"kind": "browser", "value": result}
    })
    .to_string();
    let mut tool_result = ChatMessage::untrusted_output(
        "browser-background-result-followup",
        "browser-call-followup",
        "browser-call-followup",
        completion_text.clone(),
    );
    tool_result.data_envelope = Some(DataEnvelope {
        schema_version: DATA_ENVELOPE_SCHEMA_VERSION,
        envelope_id: "browser-result-envelope-followup".into(),
        content: ContentRef::ImmutableBlob {
            blob_id: "browser-result-blob-followup".into(),
            sha256: format!("{:x}", Sha256::digest(completion_text.as_bytes())),
            size_bytes: completion_text.len() as u64,
            media_type: "application/json".into(),
        },
        provenance: DataProvenance {
            source_provider_id: "browser.navigate".into(),
            source_tool_name: "browser_navigate".into(),
            source_object_id: Some("browser-call-followup".into()),
            source_envelope_ids: Vec::new(),
        },
        sensitivity: Sensitivity::Sensitive,
        allowed_destinations: Vec::new(),
        retention: RetentionBoundary {
            expires_at_unix_ms: None,
            delete_with_run: true,
        },
    });
    seeded
        .conversation
        .push(ChatMessage::agent_tool_calls_with_replay(
            "browser-request-followup",
            "",
            vec![ToolCallRef {
                id: "browser-call-followup".into(),
                name: "browser_navigate".into(),
                arguments_json: r#"{"target":{"url":"https://mail.google.com/mail/u/0/"}}"#.into(),
            }],
            crate::replay::ReplayDisposition::NotRequired {
                source_context_key: SourceContextKey::derive(
                    WireProtocol::OpenAiChatCompletions,
                    "test",
                    "test",
                    "test",
                ),
            },
        ));
    seeded.conversation.push(ChatMessage::tool_result(
        "browser-dispatched-followup",
        "browser-call-followup",
        serde_json::json!({
            "status": "background_running",
            "background_task_id": "browser-call-followup"
        })
        .to_string(),
    ));
    seeded.conversation.push(tool_result);
    let sess = MemSession {
        inner: RefCell::new(Some(seeded)),
        ..Default::default()
    };
    let requests = Rc::new(RefCell::new(vec![]));
    let model = ScriptModel {
        turns: RefCell::new([answer("done")].into()),
        requests: requests.clone(),
    };
    let tools = RecordingTools {
        calls: Rc::new(RefCell::new(vec![])),
        reply: "unused".into(),
    };
    let clock = || "2026-06-20T00:00:01Z".to_string();
    let mut followup = ChatMessage::text("u", ChatRole::User, "continue the Gmail task");
    let followup_digest = format!("{:x}", Sha256::digest(followup.text.as_bytes()));
    followup.data_envelope = Some(DataEnvelope {
        schema_version: DATA_ENVELOPE_SCHEMA_VERSION,
        envelope_id: "followup-envelope".into(),
        content: ContentRef::ImmutableBlob {
            blob_id: "followup-content".into(),
            sha256: followup_digest.clone(),
            size_bytes: followup.text.len() as u64,
            media_type: "text/plain".into(),
        },
        provenance: DataProvenance {
            source_provider_id: "ai-agent-user".into(),
            source_tool_name: "send-message".into(),
            source_object_id: Some("u".into()),
            source_envelope_ids: Vec::new(),
        },
        sensitivity: Sensitivity::UserContent,
        allowed_destinations: Vec::new(),
        retention: RetentionBoundary {
            expires_at_unix_ms: None,
            delete_with_run: false,
        },
    });

    run_agent_turn(
        &deps(&sess, &model, &tools, &[], &clock),
        claim(),
        followup,
        &mut NullTurnSink,
    )
    .await
    .unwrap();

    let requests = requests.borrow();
    let projection = requests[0]
        .messages
        .iter()
        .find(|message| message.text.contains("CURRENT REUSABLE PROVIDER RESULTS"))
        .expect("ordinary user follow-up must receive the bounded provider result registry");
    assert!(projection.text.contains("\"page_id\":\"p1\""));
    assert!(!projection.text.contains("gmail-page-after-compression"));
    assert!(
        projection
            .text
            .contains("\"page_reference_prerequisite_present\":true")
    );
    assert!(
        projection
            .text
            .contains("do not claim that no browser page exists")
    );
    assert!(!projection.text.contains("raw page title"));
    assert!(
        projection
            .data_envelope
            .as_ref()
            .unwrap()
            .provenance
            .source_envelope_ids
            .contains(&"browser-result-envelope-followup".to_string())
    );
}

#[tokio::test]
async fn ai_agent_followup_batch_repeats_exact_latest_input_at_recency_edge() {
    let mut seeded = PersistedAgentSession::new(
        "conv",
        "actor",
        "device",
        1,
        scope(),
        "2026-06-20T00:00:00Z",
    );
    seeded.surface = AgentSessionSurface::AiAgent;
    let mut latest = ChatMessage::text("u2", ChatRole::User, "latest correction");
    let digest = format!("{:x}", Sha256::digest(latest.text.as_bytes()));
    latest.data_envelope = Some(DataEnvelope {
        schema_version: desk_agent_protocol::data_lineage::DATA_ENVELOPE_SCHEMA_VERSION,
        envelope_id: "latest-user-envelope".into(),
        content: ContentRef::ImmutableBlob {
            blob_id: "latest-user-content".into(),
            sha256: digest.clone(),
            size_bytes: latest.text.len() as u64,
            media_type: "text/plain".into(),
        },
        provenance: DataProvenance {
            source_provider_id: "ai-agent-user".into(),
            source_tool_name: "send-message".into(),
            source_object_id: Some("u2".into()),
            source_envelope_ids: Vec::new(),
        },
        sensitivity: desk_agent_protocol::data_lineage::Sensitivity::UserContent,
        allowed_destinations: Vec::new(),
        retention: desk_agent_protocol::data_lineage::RetentionBoundary {
            expires_at_unix_ms: None,
            delete_with_run: false,
        },
    });
    seeded.conversation = vec![
        ChatMessage::text("u1", ChatRole::User, "old request"),
        latest.clone(),
    ];
    seeded.input_revision = 2;
    seeded.latest_input_seq = 2;
    let sess = MemSession {
        inner: RefCell::new(Some(seeded)),
        ..Default::default()
    };
    let requests = Rc::new(RefCell::new(vec![]));
    let model = ScriptModel {
        turns: RefCell::new([answer("done")].into()),
        requests: requests.clone(),
    };
    let tools = RecordingTools {
        calls: Rc::new(RefCell::new(vec![])),
        reply: "unused".into(),
    };
    let clock = || "2026-06-20T00:00:01Z".to_string();
    run_agent_turn(
        &deps(&sess, &model, &tools, &[], &clock),
        claim(),
        latest.clone(),
        &mut NullTurnSink,
    )
    .await
    .unwrap();

    let requests = requests.borrow();
    let messages = &requests[0].messages;
    assert_eq!(messages[messages.len() - 2].role, ChatRole::SystemEvent);
    assert_eq!(messages.last().unwrap().role, ChatRole::User);
    assert_eq!(messages.last().unwrap().text, "latest correction");
    assert!(
        messages
            .last()
            .unwrap()
            .message_id
            .starts_with("runtime-latest-input-")
    );
    let projected = messages.last().unwrap().data_envelope.as_ref().unwrap();
    assert_ne!(projected.envelope_id, "latest-user-envelope");
    assert_eq!(
        projected.content.size_bytes(),
        latest.data_envelope.unwrap().content.size_bytes()
    );
    assert_eq!(
        projected.provenance.source_envelope_ids,
        vec!["latest-user-envelope"]
    );
    // Request projections are content-addressed and never persisted.
    let stored = sess.inner.borrow();
    let stored = stored.as_ref().unwrap();
    let projected_ids: std::collections::BTreeSet<_> = messages
        .iter()
        .filter_map(|message| message.data_envelope.as_ref())
        .filter(|label| label.envelope_id.starts_with("composed-result-"))
        .map(|label| label.envelope_id.clone())
        .collect();
    assert!(!projected_ids.is_empty());
    for message in &stored.conversation {
        let Some(label) = &message.data_envelope else {
            continue;
        };
        assert!(!projected_ids.contains(&label.envelope_id));
        assert!(!matches!(&label.content,
            ContentRef::ImmutableBlob { blob_id, .. } if blob_id.starts_with("status-content-")));
    }
}

#[tokio::test]
async fn newer_input_after_model_call_discards_stale_answer_and_settles_once() {
    let sess = MemSession::default();
    let model = SupersedingModel {
        latest_revision: sess.latest_revision.clone(),
    };
    let tools = RecordingTools {
        calls: Rc::new(RefCell::new(vec![])),
        reply: "unused".into(),
    };
    let clock = || "2026-06-20T00:00:01Z".to_string();
    let outcome = run_agent_turn(
        &deps(&sess, &model, &tools, &[], &clock),
        claim(),
        ChatMessage::text("u", ChatRole::User, "first request"),
        &mut NullTurnSink,
    )
    .await
    .unwrap();

    assert_eq!(
        outcome,
        LoopOutcome::Superseded {
            previous_input_revision: 0,
            current_input_revision: 1,
        }
    );
    assert_eq!(*sess.superseded_settles.borrow(), 1);
    let stored = sess.inner.borrow();
    let stored = stored.as_ref().unwrap();
    assert!(
        stored
            .conversation
            .iter()
            .all(|message| message.text != "stale answer must be discarded")
    );
}

#[tokio::test]
async fn input_at_first_or_final_save_settles_but_unrelated_save_failure_does_not() {
    for (fail_save_at, model_calls) in [(1, 0), (3, 1)] {
        for supersede in [false, true] {
            let sess = MemSession {
                fail_save_at: Some(fail_save_at),
                supersede_on_save_failure: supersede,
                ..Default::default()
            };
            let requests = Rc::new(RefCell::new(vec![]));
            let model = ScriptModel {
                turns: RefCell::new([answer("answer")].into()),
                requests: requests.clone(),
            };
            let tools = RecordingTools {
                calls: Rc::new(RefCell::new(vec![])),
                reply: "unused".into(),
            };
            let clock = || "2026-06-20T00:00:01Z".to_string();
            let events = Rc::new(RefCell::new(vec![]));
            let outcome = run_agent_turn(
                &deps(&sess, &model, &tools, &[], &clock),
                claim(),
                ChatMessage::text("u", ChatRole::User, "question"),
                &mut SafetyEventLog(events.clone()),
            )
            .await;
            if supersede {
                assert!(matches!(outcome, Ok(LoopOutcome::Superseded { .. })));
            } else {
                assert!(outcome.is_err());
            }
            assert_eq!(*sess.superseded_settles.borrow(), u32::from(supersede));
            assert_eq!(
                events
                    .borrow()
                    .iter()
                    .filter(|event| event.starts_with("retracted:"))
                    .count(),
                usize::from(supersede)
            );
            assert_eq!(requests.borrow().len(), model_calls);
        }
    }
}

#[tokio::test]
async fn older_request_that_loses_preclaim_race_never_calls_model_or_handles_newer_input() {
    let first = ChatMessage::text("u1", ChatRole::User, "first request");
    let second = ChatMessage::text("u2", ChatRole::User, "newer request");
    let mut seeded = PersistedAgentSession::new(
        "conv",
        "actor",
        "device",
        1,
        scope(),
        "2026-06-20T00:00:00Z",
    );
    seeded.conversation = vec![first.clone(), second];
    seeded.latest_input_seq = 2;
    seeded.input_revision = 2;
    let sess = MemSession {
        inner: RefCell::new(Some(seeded)),
        ..Default::default()
    };
    let model = ScriptModel {
        turns: RefCell::new(std::collections::VecDeque::new()),
        requests: Rc::new(RefCell::new(vec![])),
    };
    let tools = RecordingTools {
        calls: Rc::new(RefCell::new(vec![])),
        reply: "unused".into(),
    };
    let clock = || "2026-06-20T00:00:01Z".to_string();
    let outcome = run_agent_turn(
        &deps(&sess, &model, &tools, &[], &clock),
        claim(),
        first,
        &mut NullTurnSink,
    )
    .await
    .unwrap();

    assert_eq!(
        outcome,
        LoopOutcome::Superseded {
            previous_input_revision: 1,
            current_input_revision: 2,
        }
    );
    assert!(model.requests.borrow().is_empty());
    let stored = sess.inner.borrow();
    let stored = stored.as_ref().unwrap();
    assert_eq!(stored.handled_input_seq, 0);
    assert_eq!(stored.turn_state, TurnState::Idle);
}

/// The internal projection tool updates only advisory session UX state. It does
/// not cross the ToolSeam and the model can continue to a normal final answer.
#[tokio::test]
async fn task_status_tool_updates_projection_without_dispatch() {
    let sess = MemSession::default();
    let mut initial = PersistedAgentSession::new(
        "conv",
        "actor",
        "device",
        1,
        scope(),
        "2026-06-20T00:00:00Z",
    );
    initial.latest_input_seq = 1;
    initial.input_revision = 1;
    *sess.inner.borrow_mut() = Some(initial);
    let model = ScriptModel {
        turns: RefCell::new(
            [
                tool_use_args(
                    "status-call",
                    crate::tool_names::PLAN_UPDATE,
                    r#"{"items":[{"item_id":"inspect","description":"Inspect workbook","status":"in_progress"}]}"#,
                ),
                answer("working"),
            ]
            .into(),
        ),
        requests: Rc::new(RefCell::new(vec![])),
    };
    let tools = RecordingTools {
        calls: Rc::new(RefCell::new(vec![])),
        reply: "must not run".into(),
    };
    let registry = crate::task_status_tools::task_status_tool_registry();
    let clock = || "2026-06-20T00:00:01Z".to_string();

    let outcome = run_agent_turn(
        &deps(&sess, &model, &tools, &registry, &clock),
        claim(),
        ChatMessage::text("u", ChatRole::User, "inspect and summarize"),
        &mut NullTurnSink,
    )
    .await
    .unwrap();

    assert_eq!(outcome, LoopOutcome::Answered("working".into()));
    assert!(tools.calls.borrow().is_empty());
    let stored = sess.inner.borrow();
    let projection = stored
        .as_ref()
        .unwrap()
        .task_status_projection
        .as_ref()
        .unwrap();
    assert_eq!(projection.revision, 1);
    assert_eq!(projection.items[0].item_id, "inspect");
    assert_eq!(stored.as_ref().unwrap().last_event_seq, 1);
}

/// Applies a directory decision the way a host decision transaction does:
/// the file-scope transition, the decision event and the cleared pause.
fn decide_directory(sess: &MemSession, request_id: &str, approve: bool) {
    let mut slot = sess.inner.borrow_mut();
    let session = slot.as_mut().unwrap();
    let device_id = session.file_scope.records()[0].device_id.clone();
    let update = crate::file_scope::transaction::FileScopeUpdate {
        subject: session
            .file_scope_subject(&session.actor_id, &device_id, &session.conversation_id)
            .unwrap(),
        client_conversation_id: session.client_conversation_id.clone().unwrap(),
        client_request_id: "owner-decision".into(),
        expected_revision: session.file_scope.revision(),
        mutation: crate::file_scope::transaction::FileScopeMutation::Decide {
            directory_request_id: request_id.into(),
            approve,
        },
    };
    let (mut next, _) =
        crate::file_scope::transaction::prepare(session, &update, 1781913602000).unwrap();
    let event = crate::directory_tools::decision_event(&next, request_id, approve, None).unwrap();
    next.conversation.push(event);
    next.decision_pause = None;
    *session = next;
}

/// A directory request ends the turn; its decision resumes the requirement
/// and grants no tool authority.
#[tokio::test]
async fn directory_planning_pauses_then_the_decision_continues_without_granting_authority() {
    for approved in [true, false] {
        let sess = MemSession::default();
        let mut initial = PersistedAgentSession::new(
            "conv",
            "actor",
            "device",
            1,
            scope(),
            "2026-06-20T00:00:00Z",
        );
        initial.adopt_client_metadata(Some("client"), crate::session::AgentSessionSurface::AiAgent);
        initial.latest_input_seq = 1;
        initial.input_revision = 1;
        *sess.inner.borrow_mut() = Some(initial);
        // A labelled model turn, as model egress produces, so the pending
        // result and its decision carry runtime labels.
        let mut request = tool_use_args(
            "directory-call",
            crate::tool_names::DIRECTORY_REQUEST,
            r#"{"path":"/tmp/work","purpose":"create a report"}"#,
        );
        request.provider_meta.data_envelope =
            crate::model_message_labels::model_bound_user_message(
                "model-output".into(),
                "directory request".into(),
                desk_agent_protocol::data_lineage::DestinationIdentity::Model {
                    connection_id: "gateway".into(),
                    connection_revision: 1,
                    model_id: "model".into(),
                    profile_revision: 1,
                },
            )
            .unwrap()
            .data_envelope;
        let model = ScriptModel {
            turns: RefCell::new([request, answer("directory decision received")].into()),
            requests: Rc::new(RefCell::new(vec![])),
        };
        let tools = RecordingTools {
            calls: Rc::new(RefCell::new(vec![])),
            reply: "must not read or execute".into(),
        };
        let registry = crate::directory_tools::registry();
        let clock = || "2026-06-20T00:00:01Z".to_string();
        let dependencies = deps(&sess, &model, &tools, &registry, &clock);
        let frames = Rc::new(RefCell::new(vec![]));
        let emitted = frames.clone();
        let mut sink = crate::stream::StreamingTurnSink::new(
            move |event| emitted.borrow_mut().push(event),
            "directory-turn",
        );
        let outcome = run_agent_turn(
            &dependencies,
            claim(),
            ChatMessage::text("u", ChatRole::User, "create a report"),
            &mut sink,
        )
        .await
        .unwrap();
        let LoopOutcome::DecisionRequested { pause } = outcome else {
            panic!("a directory request must end the turn: {outcome:?}");
        };
        assert_eq!(pause.kind, crate::proposal_review::DecisionKind::Directory);
        use desk_agent_protocol::agent_event::AgentEventKind;
        assert!(
            frames
                .borrow()
                .iter()
                .any(|e| e.kind == AgentEventKind::PermissionRequired)
        );
        assert_eq!(model.requests.borrow().len(), 1);
        assert_eq!(
            sess.inner
                .borrow()
                .as_ref()
                .unwrap()
                .decision_pause
                .as_ref(),
            Some(&pause)
        );

        decide_directory(&sess, &pause.id, approved);
        let resume = ClaimTurnParams {
            turn_id: "turn-2".into(),
            request_id: None,
            connection_id: None,
            trigger_origin: crate::session::TriggerOrigin::ProposalDecision,
            ..claim()
        };
        let resumed = resume_agent_turn_after_permission(
            &dependencies,
            resume,
            ChatMessage::text("bridge", ChatRole::User, "AUTOMATIC SERVER CONTROL EVENT"),
            &mut NullTurnSink,
        )
        .await
        .unwrap();
        assert!(matches!(resumed, LoopOutcome::Answered(_)));
        assert_eq!(model.requests.borrow().len(), 2);
        let requests = model.requests.borrow();
        let result = requests[1]
            .messages
            .iter()
            .find(|m| m.tool_call_id.as_deref() == Some("directory-call"))
            .unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&result.text).unwrap()["state"],
            if approved { "approved" } else { "rejected" }
        );
        assert_eq!(
            tools.calls.borrow().as_slice(),
            &["resolve-directory:/tmp/work"]
        );
        let stored = sess.inner.borrow();
        let stored = stored.as_ref().unwrap();
        assert_eq!(stored.file_scope.records().len(), 1);
        assert_eq!(
            stored.file_scope.records()[0].state,
            if approved {
                crate::file_scope::DirectoryConsentState::Approved
            } else {
                crate::file_scope::DirectoryConsentState::Rejected
            }
        );
        assert!(stored.permission_requests.is_empty());
        assert!(stored.unclosed_tool_call_ids().is_empty());
        let conversation = serde_json::to_string(&stored.conversation).unwrap();
        assert!(!conversation.contains("not-for-model"));
        assert!(!conversation.contains("owner-only-path"));
    }
}

#[test]
fn history_tool_changes_charge_projected_text_read_definitions() {
    let mut read = crate::ai_agent::ai_agent_provider_registry_ref()
        .capability_for_tool(crate::tool_names::FILE_READ_TEXT)
        .unwrap()
        .registered_tool();
    crate::request_devices::add_target_selector(&mut read, true);
    let mut request = ModelRequest::text_only(vec![], ResponseFormatSpec::None);
    request.tools.push(read.spec.clone());
    let mut exposed = vec![read];
    let history = crate::conversation_history::conversation_history_tool_registry();
    let projected_tokens = |request: &ModelRequest| {
        crate::token_estimate::estimate_serialized_tokens(
            &crate::ui_model_ids::project_request(request).tools,
        )
        .unwrap()
    };
    let base = projected_tokens(&request);
    let mut size = base;
    for checkpoint in [true, false] {
        size =
            phases::sync_history_tool(&mut request, &mut exposed, &history, checkpoint, true, size)
                .unwrap();
        assert_eq!(size, projected_tokens(&request));
        assert_eq!(size > base, checkpoint);
        assert_eq!(request.tools.len(), 1 + usize::from(checkpoint));
        assert!(crate::request_devices::has_target_selector(
            &exposed
                .iter()
                .find(|t| t.name() == crate::tool_names::FILE_READ_TEXT)
                .unwrap()
                .spec
        ));
    }
    assert_eq!(size, base);
}

#[tokio::test]
async fn compression_precedes_main_call_and_counts_tokens_but_not_steps() {
    let sess = MemSession::default();
    let mut existing = PersistedAgentSession::new(
        "conv",
        "actor",
        "device",
        1,
        scope(),
        "2026-06-19T00:00:00Z",
    );
    existing.conversation = vec![
        ChatMessage::text("old-a", ChatRole::User, "a".repeat(8000)),
        ChatMessage::text("old-b", ChatRole::Assistant, "b".repeat(48000)),
    ];
    *sess.inner.borrow_mut() = Some(existing);

    let source =
        SourceContextKey::derive(WireProtocol::OpenAiChatCompletions, "test", "test", "test");
    let summary = serde_json::json!({
        "goals": [{"text": "preserve the earlier goal", "source_message_ids": ["old-a"]}],
        "historical_constraints": [], "reported_observations": [],
        "completed_actions": [], "unresolved_questions": [], "next_steps": [],
        "important_identifiers": [], "omitted_evidence": []
    })
    .to_string();
    let compression_turn = ModelTurn {
        text: summary,
        stop_reason: StopReason::EndTurn,
        usage: crate::chat::TokenUsage {
            input_tokens: Some(10),
            output_tokens: Some(5),
            ..Default::default()
        },
        provider_meta: ProviderResponseMeta::without_reasoning(StopReason::EndTurn),
        ..Default::default()
    };
    let mut main_turn = answer("done");
    main_turn.usage = crate::chat::TokenUsage {
        input_tokens: Some(3),
        output_tokens: Some(2),
        ..Default::default()
    };
    let requests = Rc::new(RefCell::new(Vec::new()));
    let audits = Rc::new(RefCell::new(Vec::new()));
    let model = CompressionScriptModel {
        turns: RefCell::new([Ok(compression_turn), Ok(main_turn)].into()),
        requests: requests.clone(),
        audits: audits.clone(),
        source,
        max_context_tokens: crate::MIN_MODEL_CONTEXT_TOKENS * 6,
    };
    let tools = RecordingTools {
        calls: Rc::new(RefCell::new(vec![])),
        reply: "unused".into(),
    };
    let reg = vec![read_tool("sysinfo", Capability::SystemReadInfo)];
    let clock = || "2026-06-20T00:00:01Z".to_string();
    let safety = SafetyScript {
        model_turn_results: RefCell::new(
            [
                Ok(safety_verdict(
                    desk_agent_protocol::content_safety::ContentSafetyDecision::Allow,
                    desk_agent_protocol::content_safety::ContentSafetyStage::Output,
                )),
                Ok(safety_verdict(
                    desk_agent_protocol::content_safety::ContentSafetyDecision::Allow,
                    desk_agent_protocol::content_safety::ContentSafetyStage::Output,
                )),
            ]
            .into(),
        ),
        ..Default::default()
    };
    let mut loop_deps = deps(&sess, &model, &tools, &reg, &clock);
    loop_deps.system_prompt = ChatMessage::public_system("sys", "s".repeat(40000));
    loop_deps.content_safety = crate::content_safety::ContentSafetyMode::Enforced {
        seam: &safety,
        context: safety_context(),
    };
    let secrets = std::sync::Arc::new(crate::redaction::KnownSecrets::new([(
        "abcdefghijklmnop".to_owned(),
        "value-absent-from-this-turn".to_owned(),
    )]));
    loop_deps.known_secrets = secrets.clone();
    // Records the compression lifecycle the browser stream observes.
    struct CompressionEvents(Vec<String>, String);
    impl TurnSink for CompressionEvents {
        fn on_text_delta(&mut self, delta: &str) {
            self.1.push_str(delta);
        }
        fn on_context_compressing(&mut self, _turn_id: &str, generation: u32) {
            self.0.push(format!("compressing:{generation}"));
        }
        fn on_context_compacted(&mut self, _turn_id: &str, generation: u32, _count: u32) {
            self.0.push(format!("compacted:{generation}"));
        }
    }
    let mut sink = CompressionEvents(Vec::new(), String::new());
    let current = ChatMessage::text("current", ChatRole::User, "c".repeat(8000));
    let outcome = run_agent_turn(&loop_deps, claim(), current, &mut sink)
        .await
        .unwrap();

    assert_eq!(outcome, LoopOutcome::Answered("done".into()));
    assert_eq!(sink.0, ["compressing:1", "compacted:1"]);
    let requests = requests.borrow();
    assert_eq!(requests.len(), 2);
    // The compression call and the main call use the turn's secret snapshot.
    assert!(
        requests
            .iter()
            .all(|request| std::sync::Arc::ptr_eq(&request.known_secrets, &secrets))
    );
    assert_eq!(
        requests[0].use_case,
        crate::model_profile::ModelUseCase::ContextCompression
    );
    assert!(requests[0].tools.is_empty());
    assert_eq!(requests[0].tool_choice, crate::chat::ToolChoice::None);
    assert_ne!(
        requests[1].use_case,
        crate::model_profile::ModelUseCase::ContextCompression
    );
    assert_eq!(requests[1].tools.len(), 1);
    // The compression input shares the summary role but keeps its bytes.
    let compression = crate::ui_model_ids::project_request(&requests[0]);
    assert_eq!(
        compression
            .messages
            .iter()
            .map(|message| &message.text)
            .collect::<Vec<_>>(),
        requests[0]
            .messages
            .iter()
            .map(|message| &message.text)
            .collect::<Vec<_>>()
    );
    // The first request after compression already cites by message alias.
    let main = crate::ui_model_ids::project_request(&requests[1]);
    let summary = main
        .messages
        .iter()
        .find(|message| message.role == ChatRole::ContextSummary)
        .unwrap();
    assert!(
        summary.text.contains(r#""source_message_ids":["msg1"]"#),
        "{}",
        summary.text
    );
    assert!(!summary.text.contains("old-a"));
    drop(requests);

    let reviews = safety.model_turn_requests.borrow();
    assert_eq!(
        reviews.len(),
        2,
        "candidate summary and main answer are reviewed"
    );
    assert!(reviews[0].text.contains("preserve the earlier goal"));
    assert!(!reviews[0].text.contains(&"a".repeat(100)));
    assert!(!reviews[0].text.contains(&"b".repeat(100)));
    assert!(reviews[0].tool_calls.is_empty());
    assert_eq!(reviews[1].text, "done");
    drop(reviews);

    let stored = sess.inner.borrow();
    let stored = stored.as_ref().unwrap();
    assert_eq!(stored.current_turn_steps, 1);
    assert_eq!(stored.current_turn_tokens.input_tokens, Some(13));
    assert_eq!(stored.current_turn_tokens.output_tokens, Some(7));
    assert!(stored.context_notices.iter().any(|notice| {
        notice.kind == crate::model_context::ContextNoticeKind::Compacted
            && notice.checkpoint_generation == Some(1)
    }));
    assert_eq!(sink.1, "done");
    let audits = audits.borrow();
    assert_eq!(audits.len(), 1);
    let crate::seam::ContextCompressionAuditOutcome::Committed {
        context,
        usage,
        summary_context_cost,
        final_context_cost,
    } = &audits[0]
    else {
        panic!("successful compression must emit a committed audit outcome");
    };
    assert_eq!(context.generation, 1);
    assert_eq!(context.covered_from_message_id, "old-a");
    assert!(context.covered_message_count >= 1);
    let safety_audit = context
        .safety
        .as_ref()
        .expect("the independently frozen safety receiver must be correlated");
    assert_eq!(safety_audit.connection_id, "safety-connection");
    assert_eq!(safety_audit.model_id, "safety-model");
    assert_eq!(safety_audit.connection_revision, 3);
    assert_eq!(usage.tokens.input_tokens, Some(10));
    assert!(*summary_context_cost > 0);
    assert!(*final_context_cost > 0);
}

#[tokio::test]
async fn checkpoint_compression_preserves_disclosure_selection_without_summarizing_schema() {
    use desk_agent_protocol::capability_provider::CapabilityBlockedReason;

    let providers = crate::ai_agent::ai_agent_provider_registry();
    let target = providers
        .capability_for_tool("browser_navigate")
        .expect("browser descriptor")
        .registered_tool();
    let inventory = providers
        .providers()
        .flat_map(|provider| {
            provider.capabilities.iter().map(|capability| {
                let ready = capability.tool_spec.name == target.name();
                crate::capability_availability::CapabilityAvailability {
                    provider_id: provider.wire.provider_id.clone(),
                    capability_id: capability.wire.capability_id.clone(),
                    tool_name: capability.tool_spec.name.clone(),
                    compiled: true,
                    enabled: true,
                    connected: ready,
                    ready,
                    reason: (!ready).then_some(CapabilityBlockedReason::AdapterUnavailable),
                }
            })
        })
        .collect::<Vec<_>>();
    let mut existing = PersistedAgentSession::new(
        "conv",
        "actor",
        "device",
        1,
        scope(),
        "2026-09-03T00:00:00Z",
    );
    existing.surface = AgentSessionSurface::AiAgent;
    existing.input_revision = 1;
    existing.latest_input_seq = 1;
    existing.focus_epoch.input_revision = 1;
    existing.capability_disclosure.reset_for_input(1);
    existing
        .capability_disclosure
        .record_use(&["system_read_info".into()]);
    existing.capability_disclosure.loaded_tool_names = vec![target.name().into()];
    existing.conversation = vec![
        ChatMessage::text("old-a", ChatRole::User, "a".repeat(15_000 * 4)),
        ChatMessage::text("old-b", ChatRole::Assistant, "b".repeat(28_500 * 4)),
    ];
    let sess = MemSession {
        inner: RefCell::new(Some(existing)),
        ..Default::default()
    };
    let source =
        SourceContextKey::derive(WireProtocol::OpenAiChatCompletions, "test", "test", "test");
    let compression_turn = ModelTurn {
        text: serde_json::json!({
            "goals": [{"text": "old goal", "source_message_ids": ["old-a"]}],
            "historical_constraints": [], "reported_observations": [],
            "completed_actions": [], "unresolved_questions": [], "next_steps": [],
            "important_identifiers": [], "omitted_evidence": []
        })
        .to_string(),
        stop_reason: StopReason::EndTurn,
        provider_meta: ProviderResponseMeta::without_reasoning(StopReason::EndTurn),
        ..Default::default()
    };
    let requests = Rc::new(RefCell::new(Vec::new()));
    let model = CompressionScriptModel {
        turns: RefCell::new([Ok(compression_turn), Ok(answer("done"))].into()),
        requests: requests.clone(),
        audits: Rc::new(RefCell::new(Vec::new())),
        source,
        max_context_tokens: 60_000,
    };
    let tools = RecordingTools {
        calls: Rc::new(RefCell::new(Vec::new())),
        reply: "unused".into(),
    };
    let registry = crate::capability_disclosure::capability_discovery_tool_registry();
    let permission_candidates = vec![target];
    let clock = || "2026-09-03T00:00:01Z".to_string();
    let loop_deps = LoopDeps {
        response_locale: None,
        interactive_user_home: None,
        interactive_user_home_incarnation: None,
        session_seam: &sess,
        model: &model,
        tools: &tools,
        content_safety: crate::content_safety::ContentSafetyMode::Disabled,
        registry: &registry,
        provider_registry: Some(&providers),
        capability_inventory: Some(&inventory),
        capability_permission_candidates: &permission_candidates,
        capability_catalog_metrics: None,
        response_format: ResponseFormatSpec::None,
        system_prompt: crate::agentic_prompt::build_agentic_system_message(None),
        max_steps_per_turn: crate::MAX_STEPS_PER_TURN,
        max_same_tool_per_turn: crate::MAX_SAME_TOOL_PER_TURN,
        clock: &clock,
        heartbeat: None,
        known_secrets: Default::default(),
    };

    let outcome = run_agent_turn(
        &loop_deps,
        claim(),
        ChatMessage::text("current", ChatRole::User, "continue"),
        &mut NullTurnSink,
    )
    .await
    .unwrap();

    assert_eq!(outcome, LoopOutcome::Answered("done".into()));
    let requests = requests.borrow();
    assert_eq!(requests.len(), 2);
    assert_eq!(
        requests[0].use_case,
        crate::model_profile::ModelUseCase::ContextCompression
    );
    let compressed_request = serde_json::to_string(&requests[0].messages).unwrap();
    assert!(!compressed_request.contains("loaded_capability_details"));
    assert!(!compressed_request.contains("browser_navigate"));
    assert!(
        requests[1]
            .messages
            .iter()
            .any(|message| message.text.contains("loaded_capability_details"))
    );
    assert!(
        requests[1]
            .messages
            .iter()
            .any(|message| message.text.contains("browser_navigate"))
    );
    assert_eq!(
        sess.inner
            .borrow()
            .as_ref()
            .unwrap()
            .capability_disclosure
            .loaded_tool_names,
        ["browser_navigate"]
    );
}

#[tokio::test]
async fn checkpoint_survives_main_call_failure_and_is_reused_by_the_next_turn() {
    use desk_agent_protocol::AgentErrorKind;

    let sess = MemSession::default();
    let mut existing = PersistedAgentSession::new(
        "conv",
        "actor",
        "device",
        1,
        scope(),
        "2026-06-19T00:00:00Z",
    );
    existing.conversation = vec![
        ChatMessage::text("old-a", ChatRole::User, "a".repeat(8000)),
        ChatMessage::text("old-b", ChatRole::Assistant, "b".repeat(48000)),
    ];
    *sess.inner.borrow_mut() = Some(existing);

    let source =
        SourceContextKey::derive(WireProtocol::OpenAiChatCompletions, "test", "test", "test");
    let compression_turn = ModelTurn {
        text: serde_json::json!({
            "goals": [{"text": "preserve the earlier goal", "source_message_ids": ["old-a"]}],
            "historical_constraints": [], "reported_observations": [],
            "completed_actions": [], "unresolved_questions": [], "next_steps": [],
            "important_identifiers": [], "omitted_evidence": []
        })
        .to_string(),
        stop_reason: StopReason::EndTurn,
        provider_meta: ProviderResponseMeta::without_reasoning(StopReason::EndTurn),
        ..Default::default()
    };
    let failed_requests = Rc::new(RefCell::new(Vec::new()));
    let first_model = CompressionScriptModel {
        turns: RefCell::new(
            [
                Ok(compression_turn),
                Err(AgentError {
                    kind: AgentErrorKind::TransportError,
                    message: "main provider unavailable".into(),
                    retryable: true,
                    safe_for_model: false,
                    error_code: None,
                }),
            ]
            .into(),
        ),
        requests: failed_requests.clone(),
        audits: Rc::new(RefCell::new(Vec::new())),
        source: source.clone(),
        max_context_tokens: crate::MIN_MODEL_CONTEXT_TOKENS * 6,
    };
    let tools = RecordingTools {
        calls: Rc::new(RefCell::new(vec![])),
        reply: "unused".into(),
    };
    let registry = vec![read_tool("sysinfo", Capability::SystemReadInfo)];
    let clock = || "2026-06-20T00:00:01Z".to_string();
    let mut sink = Collector(Rc::new(RefCell::new(String::new())));
    let mut first_deps = deps(&sess, &first_model, &tools, &registry, &clock);
    first_deps.system_prompt = ChatMessage::public_system("sys", "s".repeat(40000));

    let error = run_agent_turn(
        &first_deps,
        claim(),
        ChatMessage::text("current", ChatRole::User, "c".repeat(8000)),
        &mut sink,
    )
    .await
    .expect_err("the main provider call is scripted to fail");
    assert_eq!(error.kind, AgentErrorKind::TransportError);
    assert_eq!(failed_requests.borrow().len(), 2);

    let checkpoint_generation = sess
        .inner
        .borrow()
        .as_ref()
        .unwrap()
        .model_context_state
        .entries
        .iter()
        .find_map(|entry| {
            entry
                .checkpoint
                .as_ref()
                .map(|checkpoint| checkpoint.v1().generation)
        });
    assert_eq!(checkpoint_generation, Some(1));

    let reused_requests = Rc::new(RefCell::new(Vec::new()));
    let second_model = CompressionScriptModel {
        turns: RefCell::new([Ok(answer("recovered"))].into()),
        requests: reused_requests.clone(),
        audits: Rc::new(RefCell::new(Vec::new())),
        source,
        max_context_tokens: crate::MIN_MODEL_CONTEXT_TOKENS * 6,
    };
    let mut second_claim = claim();
    second_claim.turn_id = "turn-2".into();
    second_claim.request_id = Some("req-2".into());
    let mut second_deps = deps(&sess, &second_model, &tools, &registry, &clock);
    second_deps.system_prompt = ChatMessage::public_system("sys", "s".repeat(40000));
    let outcome = run_agent_turn(
        &second_deps,
        second_claim,
        ChatMessage::text("follow-up", ChatRole::User, "please continue"),
        &mut sink,
    )
    .await
    .unwrap();

    assert_eq!(outcome, LoopOutcome::Answered("recovered".into()));
    let requests = reused_requests.borrow();
    assert_eq!(
        requests.len(),
        1,
        "checkpoint reuse must avoid a second compression call"
    );
    assert_eq!(
        requests[0].use_case,
        crate::model_profile::ModelUseCase::Agent
    );
    assert!(
        requests[0]
            .messages
            .iter()
            .any(|message| message.message_id.starts_with("checkpoint:")),
        "the retried turn must receive the committed checkpoint projection"
    );
}

#[tokio::test]
async fn rejected_compression_summary_records_usage_but_no_checkpoint_or_notice() {
    crate::future::boxed(|| assert_rejected_compression_summary(StopReason::EndTurn)).await;
}

#[tokio::test]
async fn truncated_compression_preserves_history_and_returns_output_limit_guidance() {
    crate::future::boxed(|| assert_rejected_compression_summary(StopReason::MaxTokens)).await;
}

async fn assert_rejected_compression_summary(stop_reason: StopReason) {
    let sess = MemSession::default();
    let mut existing = PersistedAgentSession::new(
        "conv",
        "actor",
        "device",
        1,
        scope(),
        "2026-06-19T00:00:00Z",
    );
    existing.conversation = vec![
        ChatMessage::text("old-a", ChatRole::User, "a".repeat(8000)),
        ChatMessage::text("old-b", ChatRole::Assistant, "b".repeat(48000)),
    ];
    *sess.inner.borrow_mut() = Some(existing);

    let source =
        SourceContextKey::derive(WireProtocol::OpenAiChatCompletions, "test", "test", "test");
    let summary = serde_json::json!({
        "goals": [{"text": "preserve the earlier goal", "source_message_ids": ["old-a"]}],
        "historical_constraints": [], "reported_observations": [],
        "completed_actions": [], "unresolved_questions": [], "next_steps": [],
        "important_identifiers": [], "omitted_evidence": []
    })
    .to_string();
    let compression_turn = ModelTurn {
        text: summary,
        stop_reason,
        usage: crate::chat::TokenUsage {
            input_tokens: Some(10),
            output_tokens: Some(5),
            ..Default::default()
        },
        provider_meta: ProviderResponseMeta::without_reasoning(stop_reason),
        ..Default::default()
    };
    let requests = Rc::new(RefCell::new(Vec::new()));
    let audits = Rc::new(RefCell::new(Vec::new()));
    let model = CompressionScriptModel {
        turns: RefCell::new([Ok(compression_turn)].into()),
        requests: requests.clone(),
        audits: audits.clone(),
        source,
        max_context_tokens: crate::MIN_MODEL_CONTEXT_TOKENS * 6,
    };
    let tools = RecordingTools {
        calls: Rc::new(RefCell::new(vec![])),
        reply: "unused".into(),
    };
    let reg = vec![read_tool("sysinfo", Capability::SystemReadInfo)];
    let clock = || "2026-06-20T00:00:01Z".to_string();
    let safety = SafetyScript {
        model_turn_results: RefCell::new(
            [Ok(safety_verdict(
                desk_agent_protocol::content_safety::ContentSafetyDecision::Block,
                desk_agent_protocol::content_safety::ContentSafetyStage::Output,
            ))]
            .into(),
        ),
        ..Default::default()
    };
    let mut loop_deps = deps(&sess, &model, &tools, &reg, &clock);
    loop_deps.system_prompt = ChatMessage::public_system("sys", "s".repeat(40000));
    loop_deps.content_safety = crate::content_safety::ContentSafetyMode::Enforced {
        seam: &safety,
        context: safety_context(),
    };
    let mut sink = Collector(Rc::new(RefCell::new(String::new())));
    let error = run_agent_turn(
        &loop_deps,
        claim(),
        ChatMessage::text("current", ChatRole::User, "c".repeat(8000)),
        &mut sink,
    )
    .await
    .expect_err("a rejected candidate summary must fail the turn");

    let truncated = stop_reason == StopReason::MaxTokens;
    let expected_code = if truncated {
        desk_utils::error::DeskErrorCode::AI_CONTEXT_SUMMARY_OUTPUT_TRUNCATED
    } else {
        desk_utils::error::DeskErrorCode::AI_CONTEXT_COMPRESSION_FAILED
    };
    assert_eq!(error.error_code, Some(expected_code.code()));
    assert_eq!(requests.borrow().len(), 1, "the main model is never called");
    let stored = sess.inner.borrow();
    let stored = stored.as_ref().unwrap();
    assert_eq!(stored.turn_state, TurnState::Failed);
    assert_eq!(stored.terminal_error.as_ref(), Some(&error));
    let restored =
        PersistedAgentSession::decode_json(&serde_json::to_string(stored).unwrap()).unwrap();
    assert_eq!(restored.terminal_error, Some(error.clone()));
    assert_eq!(stored.current_turn_steps, 0);
    assert_eq!(stored.current_turn_tokens.input_tokens, Some(10));
    assert_eq!(stored.current_turn_tokens.output_tokens, Some(5));
    for (id, text) in [("old-a", "a".repeat(8000)), ("old-b", "b".repeat(48000))] {
        assert_eq!(
            stored
                .conversation
                .iter()
                .find(|message| message.message_id == id)
                .unwrap()
                .text,
            text,
            "rejected compression must retain the original history"
        );
    }
    assert!(
        stored
            .model_context_state
            .entries
            .iter()
            .all(|entry| entry.checkpoint.is_none())
    );
    assert!(
        stored
            .context_notices
            .iter()
            .all(|notice| notice.kind != crate::model_context::ContextNoticeKind::Compacted)
    );
    assert!(
        sink.0.borrow().is_empty(),
        "compression output is never streamed"
    );
    let audits = audits.borrow();
    assert_eq!(audits.len(), 1);
    let crate::seam::ContextCompressionAuditOutcome::Failed {
        context,
        usage,
        kind,
    } = &audits[0]
    else {
        panic!("rejected compression must emit a failed audit outcome");
    };
    assert!(context.is_some());
    assert_eq!(
        usage.as_ref().and_then(|usage| usage.tokens.input_tokens),
        Some(10)
    );
    assert_eq!(
        *kind,
        if truncated {
            crate::seam::ContextCompressionFailureKind::Truncated
        } else {
            crate::seam::ContextCompressionFailureKind::UnsafeOutput
        }
    );
    if truncated {
        assert!(error.message.contains("summary maximum output tokens"));
        assert!(error.message.contains("original history retained"));
    } else {
        assert_eq!(
            error.message,
            "model context compression failed: unsafe_output"
        );
    }
}

#[tokio::test]
async fn unhealthy_lease_prevents_compression_dial_and_checkpoint_commit() {
    let sess = MemSession::default();
    let mut existing = PersistedAgentSession::new(
        "conv",
        "actor",
        "device",
        1,
        scope(),
        "2026-06-19T00:00:00Z",
    );
    existing.conversation = vec![
        ChatMessage::text("old-a", ChatRole::User, "a".repeat(20000)),
        ChatMessage::text("old-b", ChatRole::User, "b".repeat(24000)),
    ];
    *sess.inner.borrow_mut() = Some(existing);
    let requests = Rc::new(RefCell::new(Vec::new()));
    let audits = Rc::new(RefCell::new(Vec::new()));
    let model = CompressionScriptModel {
        turns: RefCell::new(std::collections::VecDeque::new()),
        requests: requests.clone(),
        audits: audits.clone(),
        source: SourceContextKey::derive(
            WireProtocol::OpenAiChatCompletions,
            "test",
            "test",
            "test",
        ),
        max_context_tokens: crate::MIN_MODEL_CONTEXT_TOKENS * 4,
    };
    let tools = RecordingTools {
        calls: Rc::new(RefCell::new(vec![])),
        reply: "unused".into(),
    };
    let registry = vec![read_tool("sysinfo", Capability::SystemReadInfo)];
    let clock = || "2026-06-20T00:00:01Z".to_string();
    let heartbeat = UnhealthyHeartbeat;
    let mut loop_deps = deps(&sess, &model, &tools, &registry, &clock);
    loop_deps.heartbeat = Some(&heartbeat);
    let mut sink = Collector(Rc::new(RefCell::new(String::new())));

    let error = run_agent_turn(
        &loop_deps,
        claim(),
        ChatMessage::text("current", ChatRole::User, "c".repeat(28000)),
        &mut sink,
    )
    .await
    .expect_err("an unhealthy lease must fail before provider I/O");

    assert_eq!(
        error.message,
        "model context compression failed: stale_context"
    );
    assert!(requests.borrow().is_empty());
    assert_eq!(audits.borrow().len(), 1);
    assert!(matches!(
        audits.borrow()[0],
        crate::seam::ContextCompressionAuditOutcome::Failed {
            context: None,
            usage: None,
            kind: crate::seam::ContextCompressionFailureKind::StaleContext,
        }
    ));
    let stored = sess.inner.borrow();
    assert!(
        stored
            .as_ref()
            .unwrap()
            .model_context_state
            .entries
            .is_empty()
    );
}

type CompressionFormatIssues = Rc<
    RefCell<
        Vec<(
            u32,
            u32,
            crate::model_context::SummaryFormatIssue,
            usize,
            bool,
            String,
        )>,
    >,
>;

struct CompressionRetryModel {
    inner: CompressionScriptModel,
    format_issues: CompressionFormatIssues,
}

#[async_trait(?Send)]
impl ModelSeam for CompressionRetryModel {
    fn supports_summary_length_recovery(&self) -> bool {
        true
    }
    fn model_output_token_limit(&self, request: &ModelRequest) -> Result<i64, AgentError> {
        self.inner.model_output_token_limit(request)
    }

    async fn context_policy(
        &self,
        requirements: crate::model_capability::ModelRequirements,
    ) -> Result<crate::model_context::PinnedContextPolicy, AgentError> {
        self.inner.context_policy(requirements).await
    }

    fn context_compression_provenance(
        &self,
        turn_id: &str,
        created_at: &str,
    ) -> Result<crate::model_context::CompressorProvenanceV1, AgentError> {
        self.inner
            .context_compression_provenance(turn_id, created_at)
    }

    fn on_context_compression_format_issue(
        &self,
        generation: u32,
        attempt: u32,
        issue: crate::model_context::SummaryFormatIssue,
        output_bytes: usize,
        had_code_fence: bool,
        detail: &str,
    ) {
        self.format_issues.borrow_mut().push((
            generation,
            attempt,
            issue,
            output_bytes,
            had_code_fence,
            detail.to_owned(),
        ));
    }

    async fn audit_context_compression(
        &self,
        outcome: crate::seam::ContextCompressionAuditOutcome,
    ) {
        self.inner.audit_context_compression(outcome).await;
    }

    async fn call(
        &self,
        request: ModelRequest,
        sink: &mut dyn TurnSink,
    ) -> Result<ModelTurn, AgentError> {
        self.inner.call(request, sink).await
    }
}

fn seed_prior_checkpoints(
    session: &mut PersistedAgentSession,
    source: &SourceContextKey,
    count: u32,
) {
    use crate::model_context::{
        CompressorProvenanceV1, ContextBuildPlan, PinnedContextPolicy, apply_validated_checkpoint,
        parse_validated_context_summary_diagnosed, plan_model_context,
    };
    let policy = PinnedContextPolicy::checkpoint_summary(
        source.clone(),
        1,
        crate::MIN_MODEL_CONTEXT_TOKENS * 6,
        1,
    )
    .unwrap()
    .with_request_overhead_tokens(10_000)
    .unwrap();
    // The original requirement stays mandatory across all checkpoints.
    session.conversation.push(ChatMessage::text(
        "past-root",
        ChatRole::User,
        "Review the selected files and preserve their sources.",
    ));
    for generation in 1..=count {
        session.version += 1;
        for part in 0..2 {
            session.conversation.push(ChatMessage::text(
                format!("past-{generation}-{part}"),
                ChatRole::User,
                "u".repeat(32000),
            ));
        }
        let ContextBuildPlan::NeedsCompression(plan) = plan_model_context(
            &session.conversation,
            &session.model_context_state,
            &policy,
            session.version,
        )
        .unwrap() else {
            panic!("expected a new checkpoint for generation {generation}");
        };
        let summary = serde_json::json!({"goals":[{"text":"Review files","source_message_ids":[plan.covered_through_message_id]}]});
        let validated = parse_validated_context_summary_diagnosed(
            &summary.to_string(),
            &plan,
            CompressorProvenanceV1::for_call(
                &policy,
                1,
                format!("{generation:064x}"),
                "2026-06-19T00:00:00Z",
                "prior",
            ),
        )
        .unwrap();
        let (state, _, _) = apply_validated_checkpoint(
            &plan,
            validated,
            &session.conversation,
            &session.model_context_state,
            session.version,
        )
        .unwrap();
        assert_eq!(
            state.checkpoint_for_key(&policy.key()).unwrap().generation,
            generation
        );
        session.model_context_state = state;
    }
}

#[tokio::test]
async fn context_compression_uses_json_object_and_retries_once_on_format_or_size_errors() {
    let valid_json = serde_json::json!({
        "goals": [{"text": "Recovered summary fact", "source_message_ids": ["old-a"]}],
        "historical_constraints": [], "reported_observations": [],
        "completed_actions": [], "unresolved_questions": [], "next_steps": [],
        "important_identifiers": [], "omitted_evidence": []
    })
    .to_string();

    for (first_raw, expected_issue) in [
        (
            serde_json::json!({
                "completed_actions": [{"text": "Ran read", "source_message_ids": ["old-a"]}]
            })
            .to_string(),
            Some(crate::model_context::SummaryFormatIssue::MissingField),
        ),
        (
            serde_json::json!({
                "goals": [
                    {"text": "g1 ".repeat(1000), "source_message_ids": ["old-a"]},
                    {"text": "g2 ".repeat(1000), "source_message_ids": ["old-a"]}
                ]
            })
            .to_string(),
            Some(crate::model_context::SummaryFormatIssue::SummaryTooLarge),
        ),
        ("untrusted partial summary".into(), None),
    ] {
        let sess = MemSession::default();
        let mut existing = PersistedAgentSession::new(
            "conv",
            "actor",
            "device",
            1,
            scope(),
            "2026-06-19T00:00:00Z",
        );
        let source =
            SourceContextKey::derive(WireProtocol::OpenAiChatCompletions, "test", "test", "test");
        let length = expected_issue.is_none();
        if length {
            seed_prior_checkpoints(&mut existing, &source, 6);
        }
        existing.conversation.extend([
            ChatMessage::text("old-a", ChatRole::User, "a".repeat(8000)),
            ChatMessage::text("old-b", ChatRole::User, "b".repeat(48000)),
        ]);
        *sess.inner.borrow_mut() = Some(existing);

        let requests = Rc::new(RefCell::new(Vec::new()));
        let audits = Rc::new(RefCell::new(Vec::new()));
        let issues = Rc::new(RefCell::new(Vec::new()));
        let first_stop = if expected_issue.is_none() {
            StopReason::MaxTokens
        } else {
            StopReason::EndTurn
        };
        let mut bad_turn = ModelTurn {
            text: first_raw,
            stop_reason: first_stop,
            usage: TokenUsage {
                input_tokens: Some(11),
                output_tokens: Some(if length { 16_384 } else { 7 }),
                ..Default::default()
            },
            provider_meta: ProviderResponseMeta::without_reasoning(first_stop),
            ..Default::default()
        };
        if length {
            bad_turn.provider_meta.reasoning_tokens = Some(15_202);
        }
        let good_turn = ModelTurn {
            text: valid_json.clone(),
            stop_reason: StopReason::EndTurn,
            usage: TokenUsage {
                input_tokens: Some(12),
                output_tokens: Some(6),
                ..Default::default()
            },
            provider_meta: ProviderResponseMeta::without_reasoning(StopReason::EndTurn),
            ..Default::default()
        };
        let model = CompressionRetryModel {
            inner: CompressionScriptModel {
                turns: RefCell::new([Ok(bad_turn), Ok(good_turn), Ok(answer("done"))].into()),
                requests: requests.clone(),
                audits: audits.clone(),
                source: source.clone(),
                max_context_tokens: crate::MIN_MODEL_CONTEXT_TOKENS * 6,
            },
            format_issues: issues.clone(),
        };
        let tools = RecordingTools {
            calls: Rc::new(RefCell::new(vec![])),
            reply: "unused".into(),
        };
        let registry = vec![read_tool("sysinfo", Capability::SystemReadInfo)];
        let clock = || "2026-06-20T00:00:01Z".to_string();
        let mut loop_deps = deps(&sess, &model, &tools, &registry, &clock);
        loop_deps.system_prompt = ChatMessage::public_system("sys", "s".repeat(40000));
        let mut sink = Collector(Rc::new(RefCell::new(String::new())));

        let outcome = run_agent_turn(
            &loop_deps,
            claim(),
            ChatMessage::text("current", ChatRole::User, "c".repeat(8000)),
            &mut sink,
        )
        .await
        .expect("bounded retry should commit checkpoint and complete turn");
        assert_eq!(outcome, LoopOutcome::Answered("done".into()));

        let reqs = requests.borrow();
        assert_eq!(reqs.len(), 3, "attempt 0, attempt 1 retry, and main turn");
        assert!(matches!(
            reqs[0].response_format,
            ResponseFormatSpec::JsonObject
        ));
        assert!(matches!(
            reqs[1].response_format,
            ResponseFormatSpec::JsonObject
        ));
        assert_ne!(reqs[0].compression_identity, reqs[1].compression_identity);
        assert!(
            reqs[1]
                .compression_identity
                .as_deref()
                .is_some_and(|id| id.ends_with(":summary-retry-1"))
        );
        assert_eq!(reqs[1].messages[1].text, reqs[0].messages[1].text);
        let recorded_issues = issues.borrow();
        if let Some(expected_issue) = expected_issue {
            assert!(
                reqs[1].messages[0]
                    .text
                    .contains("SERVER FORMAT CORRECTION:")
            );
            assert_eq!(recorded_issues.len(), 1);
            assert_eq!(recorded_issues[0].0, 1);
            assert_eq!(recorded_issues[0].1, 0);
            assert_eq!(recorded_issues[0].2, expected_issue);
            assert!(!recorded_issues[0].5.is_empty());
        } else {
            assert!(recorded_issues.is_empty());
            let key = crate::model_context::PinnedContextPolicy::checkpoint_summary(
                source,
                1,
                crate::MIN_MODEL_CONTEXT_TOKENS * 6,
                1,
            )
            .unwrap()
            .key();
            assert_eq!(
                sess.inner
                    .borrow()
                    .as_ref()
                    .unwrap()
                    .model_context_state
                    .checkpoint_for_key(&key)
                    .unwrap()
                    .generation,
                7
            );
            assert!(tools.calls.borrow().is_empty());
            assert!(
                reqs[1].messages[0]
                    .text
                    .contains("SERVER LENGTH CORRECTION:")
            );
            assert!(
                reqs[1]
                    .messages
                    .iter()
                    .all(|m| !m.text.contains("untrusted partial summary"))
            );
        }
        let audits = audits.borrow();
        assert_eq!(audits.len(), 1);
        assert!(matches!(
            audits[0],
            crate::seam::ContextCompressionAuditOutcome::Committed { .. }
        ));
    }
}

#[tokio::test]
async fn context_compression_stops_after_one_format_retry_and_retains_history() {
    let sess = MemSession::default();
    let mut existing = PersistedAgentSession::new(
        "conv",
        "actor",
        "device",
        1,
        scope(),
        "2026-06-19T00:00:00Z",
    );
    existing.conversation = vec![
        ChatMessage::text("old-a", ChatRole::User, "a".repeat(8000)),
        ChatMessage::text("old-b", ChatRole::User, "b".repeat(48000)),
    ];
    *sess.inner.borrow_mut() = Some(existing);

    let requests = Rc::new(RefCell::new(Vec::new()));
    let audits = Rc::new(RefCell::new(Vec::new()));
    let issues = Rc::new(RefCell::new(Vec::new()));
    let bad_turn = |text: &str| ModelTurn {
        text: text.to_string(),
        stop_reason: StopReason::EndTurn,
        usage: TokenUsage {
            input_tokens: Some(10),
            output_tokens: Some(4),
            ..Default::default()
        },
        provider_meta: ProviderResponseMeta::without_reasoning(StopReason::EndTurn),
        ..Default::default()
    };
    let model = CompressionRetryModel {
        inner: CompressionScriptModel {
            turns: RefCell::new(
                [
                    Ok(bad_turn("not json")),
                    Ok(bad_turn(r#"{"goals":[],"extra":1}"#)),
                ]
                .into(),
            ),
            requests: requests.clone(),
            audits: audits.clone(),
            source: SourceContextKey::derive(
                WireProtocol::OpenAiChatCompletions,
                "test",
                "test",
                "test",
            ),
            max_context_tokens: crate::MIN_MODEL_CONTEXT_TOKENS * 4,
        },
        format_issues: issues.clone(),
    };
    let tools = RecordingTools {
        calls: Rc::new(RefCell::new(vec![])),
        reply: "unused".into(),
    };
    let registry = vec![read_tool("sysinfo", Capability::SystemReadInfo)];
    let clock = || "2026-06-20T00:00:01Z".to_string();
    let loop_deps = deps(&sess, &model, &tools, &registry, &clock);
    let mut sink = Collector(Rc::new(RefCell::new(String::new())));

    let error = run_agent_turn(
        &loop_deps,
        claim(),
        ChatMessage::text("current", ChatRole::User, "c".repeat(16000)),
        &mut sink,
    )
    .await
    .expect_err("exhausted format retry must fail safely without invoking main model");
    assert_eq!(
        error.message,
        "model context compression failed: invalid_schema"
    );
    assert_eq!(requests.borrow().len(), 2, "at most 2 compression attempts");
    let recorded_issues = issues.borrow();
    assert_eq!(recorded_issues.len(), 2);
    assert_eq!(recorded_issues[0].1, 0);
    assert_eq!(
        recorded_issues[0].2,
        crate::model_context::SummaryFormatIssue::JsonSyntax
    );
    assert_eq!(recorded_issues[1].1, 1);
    assert_eq!(
        recorded_issues[1].2,
        crate::model_context::SummaryFormatIssue::UnknownField
    );
    assert_eq!(recorded_issues[1].5, "path=extra, reason=unknown_field");
    let stored = sess.inner.borrow();
    let stored = stored.as_ref().unwrap();
    assert_eq!(stored.turn_state, TurnState::Failed);
    assert!(
        stored
            .model_context_state
            .entries
            .iter()
            .all(|entry| entry.checkpoint.is_none())
    );
    assert!(
        stored
            .conversation
            .iter()
            .any(|msg| msg.message_id == "old-a" && msg.text.len() == 8000)
    );
}

#[tokio::test]
async fn context_compression_format_retry_preserves_focus_epoch_for_agent_data_preflight() {
    struct FocusEpochCheckedSession {
        inner: MemSession,
        retry_preflight_seen: std::cell::Cell<bool>,
    }

    #[async_trait(?Send)]
    impl SessionSeam for FocusEpochCheckedSession {
        async fn claim_turn(
            &self,
            params: crate::seam::ClaimTurnParams,
        ) -> Result<PersistedAgentSession, ClaimError> {
            self.inner.claim_turn(params).await
        }

        async fn save(&self, session: &mut PersistedAgentSession) -> Result<(), AgentError> {
            self.inner.save(session).await
        }

        async fn agent_data_access(
            &self,
            _session: &PersistedAgentSession,
            _now_unix_ms: u64,
        ) -> Result<Option<crate::ai_agent::data_access::AgentDataToolAccess>, AgentError> {
            let stored = self.inner.inner.borrow();
            let data = stored.as_ref().unwrap().agent_data.as_ref().unwrap();
            Ok(Some(crate::ai_agent::data_access::AgentDataToolAccess {
                settings: Default::default(),
                policy_revision: 1,
                memory_state_generation: data.memory_state_generation,
                control_generation: data.control_generation,
            }))
        }

        async fn agent_data_request_manifest(
            &self,
            session: &PersistedAgentSession,
            request: &ModelRequest,
            _now_unix_ms: u64,
        ) -> Result<Option<crate::ai_agent::seam::AgentModelDataManifest>, AgentError> {
            if request
                .compression_identity
                .as_deref()
                .is_some_and(|id| id.ends_with(":summary-retry-1"))
            {
                self.retry_preflight_seen.set(true);
            }
            let stored = self.inner.inner.borrow();
            let persisted = stored.as_ref().expect("persisted session");
            if persisted.focus_epoch != session.focus_epoch {
                return Err(AgentError {
                    kind: AgentErrorKind::Internal,
                    message: "agent data is inaccessible".into(),
                    retryable: false,
                    safe_for_model: false,
                    error_code: None,
                });
            }
            let data = persisted.agent_data.as_ref().expect("agent data");
            let access = crate::ai_agent::data_access::AgentDataToolAccess {
                settings: Default::default(),
                policy_revision: 1,
                memory_state_generation: data.memory_state_generation,
                control_generation: data.control_generation,
            };
            let manifest = crate::ai_agent::seam::AgentModelDataManifest::for_direct_request(
                session,
                request,
                &access,
                &[],
            )
            .map_err(|_| AgentError {
                kind: AgentErrorKind::InvalidInput,
                message: "invalid agent data manifest".into(),
                retryable: false,
                safe_for_model: false,
                error_code: None,
            })?;
            Ok(Some(manifest))
        }
    }

    let mut existing = crate::ai_agent::test_support::personal_session("actor", "conv", "device");
    existing.input_revision = 1;
    existing.latest_input_seq = 1;
    existing.focus_epoch.input_revision = 1;
    existing.conversation = vec![
        ChatMessage::text("old-a", ChatRole::User, "a".repeat(8000)),
        ChatMessage::text("old-b", ChatRole::User, "b".repeat(48000)),
    ];
    let inner = MemSession::default();
    *inner.inner.borrow_mut() = Some(existing);
    let sess = FocusEpochCheckedSession {
        inner,
        retry_preflight_seen: std::cell::Cell::new(false),
    };

    let bad_turn = ModelTurn {
        text: serde_json::json!({
            "completed_actions": [{"text": "Ran read", "state": "completed", "source_message_ids": ["m1"]}]
        })
        .to_string(),
        stop_reason: StopReason::EndTurn,
        usage: TokenUsage {
            input_tokens: Some(11),
            output_tokens: Some(7),
            ..Default::default()
        },
        provider_meta: ProviderResponseMeta::without_reasoning(StopReason::EndTurn),
        ..Default::default()
    };
    let good_turn = ModelTurn {
        text: serde_json::json!({
            "goals": [{"text": "Recovered summary fact", "source_message_ids": ["old-a"]}],
            "historical_constraints": [], "reported_observations": [],
            "completed_actions": [], "unresolved_questions": [], "next_steps": [],
            "important_identifiers": [], "omitted_evidence": []
        })
        .to_string(),
        stop_reason: StopReason::EndTurn,
        usage: TokenUsage {
            input_tokens: Some(12),
            output_tokens: Some(6),
            ..Default::default()
        },
        provider_meta: ProviderResponseMeta::without_reasoning(StopReason::EndTurn),
        ..Default::default()
    };
    let requests = Rc::new(RefCell::new(Vec::new()));
    let audits = Rc::new(RefCell::new(Vec::new()));
    let issues = Rc::new(RefCell::new(Vec::new()));
    let model = CompressionRetryModel {
        inner: CompressionScriptModel {
            turns: RefCell::new([Ok(bad_turn), Ok(good_turn), Ok(answer("done"))].into()),
            requests: requests.clone(),
            audits: audits.clone(),
            source: SourceContextKey::derive(
                WireProtocol::OpenAiChatCompletions,
                "test",
                "test",
                "test",
            ),
            max_context_tokens: crate::MIN_MODEL_CONTEXT_TOKENS * 6,
        },
        format_issues: issues.clone(),
    };
    let tools = RecordingTools {
        calls: Rc::new(RefCell::new(vec![])),
        reply: "unused".into(),
    };
    let registry = vec![read_tool("sysinfo", Capability::SystemReadInfo)];
    let clock = || "2026-06-20T00:00:01Z".to_string();
    let mut loop_deps = deps(&sess.inner, &model, &tools, &registry, &clock);
    loop_deps.session_seam = &sess;
    loop_deps.system_prompt = ChatMessage::public_system("sys", "s".repeat(20_000));
    let mut sink = Collector(Rc::new(RefCell::new(String::new())));

    let outcome = run_agent_turn(
        &loop_deps,
        claim(),
        ChatMessage::text("current", ChatRole::User, "c".repeat(4000)),
        &mut sink,
    )
    .await
    .expect("summary-retry-1 must pass agent_data focus_epoch check");
    assert_eq!(outcome, LoopOutcome::Answered("done".into()));
    assert!(
        sess.retry_preflight_seen.get(),
        "summary-retry-1 must run agent_data_request_manifest preflight"
    );
    assert_eq!(requests.borrow().len(), 3);

    let recorded_issues = issues.borrow();
    assert_eq!(recorded_issues.len(), 1);
    assert_eq!(
        recorded_issues[0].2,
        crate::model_context::SummaryFormatIssue::InvalidFieldSchema
    );
    assert_eq!(
        recorded_issues[0].5,
        "path=completed_actions[0].state, expected=requested|verified|failed, got=string(len=9)"
    );

    let stored = sess.inner.inner.borrow();
    let stored = stored.as_ref().unwrap();
    assert_eq!(stored.focus_epoch.tokens_used.input_tokens, Some(23));
    assert_eq!(stored.focus_epoch.tokens_used.output_tokens, Some(13));
}

#[tokio::test]
async fn steering_targets_expire_at_each_serial_dispatch_and_return_to_planning() {
    struct ToolTargets<'a> {
        store: &'a MemSession,
        targets: Vec<desk_agent_protocol::ai_agent::SteerTarget>,
    }
    impl TurnSink for ToolTargets<'_> {
        fn on_text_delta(&mut self, _: &str) {}
        fn on_tool_started(&mut self, _: &str, _: &str, _: &str) {
            let saved = self.store.inner.borrow();
            self.targets
                .push(saved.as_ref().unwrap().steer_target().unwrap());
        }
    }

    let mut seeded = PersistedAgentSession::new(
        "conv",
        "actor",
        "device",
        1,
        scope(),
        "2026-06-20T00:00:00Z",
    );
    seeded.surface = AgentSessionSurface::AiAgent;
    seeded.input_revision = 1;
    seeded.latest_input_seq = 1;
    seeded.focus_epoch.input_revision = 1;
    let sess = MemSession {
        inner: RefCell::new(Some(seeded)),
        advance_version_on_save: true,
        ..Default::default()
    };
    let mut batch = tool_use("c1", "sysinfo");
    batch
        .tool_calls
        .extend(tool_use("c2", "sysinfo").tool_calls);
    let model = ScriptModel {
        turns: RefCell::new([batch, answer("done")].into()),
        requests: Rc::new(RefCell::new(vec![])),
    };
    let tools = RecordingTools {
        calls: Rc::new(RefCell::new(vec![])),
        reply: "ok".into(),
    };
    let reg = vec![read_tool("sysinfo", Capability::SystemReadInfo)];
    let clock = || "2026-06-20T00:00:01Z".to_string();
    let mut sink = ToolTargets {
        store: &sess,
        targets: vec![],
    };
    let outcome = run_agent_turn(
        &deps(&sess, &model, &tools, &reg, &clock),
        claim(),
        ChatMessage::text("u", ChatRole::User, "q"),
        &mut sink,
    )
    .await
    .unwrap();
    assert_eq!(outcome, LoopOutcome::Answered("done".into()));
    assert_eq!(sink.targets.len(), 2);
    assert!(sink.targets[0].phase_version < sink.targets[1].phase_version);
    let states = sess.saved_states.borrow();
    let mut planning = states
        .iter()
        .rev()
        .find(|s| {
            s.conversation
                .last()
                .and_then(|m| m.tool_call_id.as_deref())
                == Some("c2")
        })
        .unwrap()
        .clone();
    let fresh = planning.steer_target().unwrap();
    assert!(sink.targets[1].phase_version < fresh.phase_version);
    for stale in sink.targets {
        assert_eq!(stale.anchor, fresh.anchor);
        assert_eq!(stale.input_revision, fresh.input_revision);
        assert!(planning.accept_adjustment(&stale, "b", "b").is_err());
    }
    planning.version += 1;
    planning.accept_adjustment(&fresh, "b", "b").unwrap();
}

#[tokio::test]
async fn terminal_material_precedes_the_first_model_call_and_failure_stops_it() {
    use crate::input_read_context::ReadContextSelection;
    use desk_agent_protocol::computer_use::{ObjectKind, ObjectRef};
    struct TerminalRead {
        input: ReadContextSelection,
        fail_at: Option<usize>,
        wrong_receipt: bool,
        calls: std::cell::Cell<usize>,
    }
    #[async_trait(?Send)]
    impl ToolSeam for TerminalRead {
        fn original_read_context(&self) -> Option<&ReadContextSelection> {
            Some(&self.input)
        }
        fn read_data_envelope(
            &self,
            call: &ToolCall,
            output: &ToolRunOutput,
        ) -> Result<Option<desk_agent_protocol::data_lineage::DataEnvelope>, AgentError> {
            let label = crate::model_message_labels::read_result_envelope(
                crate::ai_agent::ai_agent_provider_registry_ref(),
                call,
                output,
                crate::model_message_labels::ReadResultLabel {
                    envelope_id: format!("result-{}", call.id),
                    observation_id: format!("observation-{}", call.id),
                    source_object_id: None,
                    observed_at_unix_ms: 2000,
                },
            )?;
            let item = self
                .input
                .terminal_outputs
                .iter()
                .find(|item| item.attachment_id == call.id)
                .unwrap();
            let mut label = crate::input_read_context::object_read::ObjectReadBinding {
                original: &self.input,
                device_id: &item.device_id,
                destination: &item.envelope.allowed_destinations[0],
                now_unix_ms: 2000,
            }
            .label(call, output, label)?;
            if self.wrong_receipt {
                label.provenance.source_envelope_ids = vec!["other-snapshot".into()];
            }
            Ok(Some(label))
        }
        async fn run_read(&self, call: &ToolCall) -> Result<ToolRunOutput, AgentError> {
            self.calls.set(self.calls.get() + 1);
            let attachment = self
                .input
                .terminal_outputs
                .iter()
                .find(|item| item.attachment_id == call.id)
                .unwrap();
            if self.fail_at == Some(self.calls.get()) {
                return Err(AgentError {
                    kind: AgentErrorKind::PermissionDenied,
                    message: "expired".into(),
                    retryable: false,
                    safe_for_model: false,
                    error_code: None,
                });
            }
            Ok(ToolRunOutput {
                ui_retirements: vec![],
                directory_registration: false,
                authorization: None,
                format: crate::seam::ToolOutputFormat::Text,
                content: format!("terminal-output-sample-{}", attachment.client_request_id),
                image_data_url: None,
                document_preview: None,
            })
        }
    }
    let destination = desk_agent_protocol::data_lineage::DestinationIdentity::Model {
        connection_id: "gateway".into(),
        connection_revision: 1,
        model_id: "model".into(),
        profile_revision: 1,
    };
    for (earlier, fail_at, wrong_receipt) in [
        (false, None, false),
        (false, Some(1), false),
        (true, None, false),
        (true, Some(2), false),
        (false, None, true),
    ] {
        let mut input = ReadContextSelection::default();
        for message in ["user", "earlier"]
            .into_iter()
            .take(if earlier { 2 } else { 1 })
        {
            input
                .select_terminal(
                    &ObjectRef {
                        token: format!("ref-{message}"),
                        snapshot_id: "worker".into(),
                        object_kind: ObjectKind::TerminalOutput,
                    },
                    message,
                    "conv",
                    "actor",
                    "device",
                    &destination,
                    1000,
                )
                .unwrap();
        }
        let tools = TerminalRead {
            input,
            wrong_receipt,
            fail_at,
            calls: Default::default(),
        };
        let sess = MemSession::default();
        let model = ScriptModel {
            turns: RefCell::new([answer("done")].into()),
            requests: Rc::new(RefCell::new(vec![])),
        };
        let reg = vec![read_tool(
            "terminal_read_output",
            Capability::TerminalReadOutput,
        )];
        let clock = || "2026-09-03T00:00:01Z".to_string();
        let mut sink = Collector(Rc::new(RefCell::new(String::new())));
        let user = crate::model_message_labels::model_bound_user_message(
            "user".into(),
            "what failed?".into(),
            destination.clone(),
        )
        .unwrap();
        let mut owner = claim();
        owner
            .current_pdp_scope
            .granted
            .push(Capability::TerminalReadOutput);
        if earlier {
            let mut seeded = PersistedAgentSession::new(
                "conv",
                "actor",
                "device",
                1,
                owner.current_pdp_scope.clone(),
                owner.now.clone(),
            );
            seeded.conversation.push(
                crate::model_message_labels::model_bound_user_message(
                    "earlier".into(),
                    "inspect this first".into(),
                    destination.clone(),
                )
                .unwrap()
                .with_turn_id("turn-1"),
            );
            *sess.inner.borrow_mut() = Some(seeded);
        }
        let result = run_agent_turn(
            &deps(&sess, &model, &tools, &reg, &clock),
            owner,
            user,
            &mut sink,
        )
        .await;
        assert_eq!(
            tools.calls.get(),
            tools.input.terminal_outputs.len(),
            "{result:?}"
        );
        let success = fail_at.is_none() && !wrong_receipt;
        assert_eq!(
            model.requests.borrow().len(),
            usize::from(success),
            "{result:?}"
        );
        if success {
            assert_eq!(result.unwrap(), LoopOutcome::Answered("done".into()));
            let projected = crate::ui_model_ids::project_request(&model.requests.borrow()[0]);
            let pairs: Vec<_> = projected
                .messages
                .windows(2)
                .filter(|pair| pair[1].role == ChatRole::UntrustedOutput)
                .collect();
            assert_eq!(pairs.len(), tools.calls.get(), "{:?}", projected.messages);
            for (index, pair) in pairs.iter().enumerate() {
                let id = if earlier && index == 0 {
                    "earlier"
                } else {
                    "user"
                };
                assert_eq!(pair[0].role, ChatRole::User);
                assert_eq!(pair[0].message_id, id);
                assert!(
                    pair[1]
                        .text
                        .contains(&format!("terminal-output-sample-{id}"))
                );
            }
            assert!(
                projected
                    .messages
                    .iter()
                    .all(|message| message.tool_calls.is_empty())
            );
            assert!(
                !projected
                    .tools
                    .iter()
                    .any(|t| t.name == "terminal_read_output")
            );
        } else {
            assert!(result.is_err());
        }
    }
}

/// A tool turn followed by an answer: the read tool runs, its result is
/// appended, and the second model call sees user+agent+tool+...
#[tokio::test]
async fn runs_read_tool_then_answers() {
    let sess = MemSession::default();
    let model = ScriptModel {
        turns: RefCell::new([tool_use("c1", "sysinfo"), answer("done")].into()),
        requests: Rc::new(RefCell::new(vec![])),
    };
    let tools = RecordingTools {
        calls: Rc::new(RefCell::new(vec![])),
        reply: "ok".into(),
    };
    let reg = vec![read_tool("sysinfo", Capability::SystemReadInfo)];
    let clock = || "t".to_string();
    let mut sink = Collector(Rc::new(RefCell::new(String::new())));
    let user = ChatMessage::text("u", ChatRole::User, "q");
    let deps = LoopDeps {
        max_steps_per_turn: crate::MAX_SAME_TOOL_PER_TURN + 2,
        ..deps(&sess, &model, &tools, &reg, &clock)
    };
    let outcome = run_agent_turn(&deps, claim(), user, &mut sink)
        .await
        .unwrap();

    assert_eq!(outcome, LoopOutcome::Answered("done".into()));
    assert_eq!(*tools.calls.borrow(), vec!["sysinfo"]);
    let s = sess.inner.borrow();
    let s = s.as_ref().unwrap();
    // user, agent(tool_calls), tool result, agent(answer).
    assert_eq!(s.conversation.len(), 4);
    assert_eq!(s.conversation[1].role, ChatRole::Assistant);
    assert_eq!(s.conversation[1].tool_calls.len(), 1);
    assert_eq!(s.conversation[2].role, ChatRole::Tool);
    assert_eq!(s.conversation[2].tool_call_id.as_deref(), Some("c1"));
    assert_eq!(s.current_turn_steps, 2);
}

#[tokio::test]
async fn next_model_step_exposes_targeting_after_screenshot() {
    let visual_scope = AgentScope {
        granted: vec![
            Capability::DesktopCaptureScreen,
            Capability::DesktopInspectUi,
            Capability::DesktopPreviewAction,
        ],
        expires_at: None,
        policy_name: None,
    };
    let mut seeded = PersistedAgentSession::new(
        "conv",
        "actor",
        "device",
        1,
        visual_scope.clone(),
        "2026-09-03T00:00:00Z",
    );
    seeded.adopt_client_metadata(Some("client"), crate::session::AgentSessionSurface::AiAgent);
    seeded.pending_visual_verification = Some(crate::visual_evidence::VisualVerificationFence {
        focus_input_revision: 0,
        source_tool_call_id: "screen-1".into(),
        source_agent_message_id: "agent-1".into(),
    });
    let sess = MemSession {
        inner: RefCell::new(Some(seeded)),
        ..Default::default()
    };
    let requests = Rc::new(RefCell::new(Vec::new()));
    let model = ScriptModel {
        turns: RefCell::new([answer("observe again")].into()),
        requests: requests.clone(),
    };
    let tools = RecordingTools {
        calls: Rc::new(RefCell::new(vec![])),
        reply: "unused".into(),
    };
    let registry = vec![
        read_tool("desktop_capture_screen", Capability::DesktopCaptureScreen),
        read_tool("desktop_inspect_ui", Capability::DesktopInspectUi),
        read_tool("desktop_preview_action", Capability::DesktopPreviewAction),
    ];
    let mut visual_claim = claim();
    visual_claim.current_pdp_scope = visual_scope;
    let clock = || "2026-09-03T00:00:01Z".to_string();
    let mut sink = Collector(Rc::new(RefCell::new(String::new())));
    run_agent_turn(
        &deps(&sess, &model, &tools, &registry, &clock),
        visual_claim,
        ChatMessage::text("u", ChatRole::User, "continue"),
        &mut sink,
    )
    .await
    .unwrap();

    let requests = requests.borrow();
    let names = requests[0]
        .tools
        .iter()
        .map(|tool| tool.name.as_str())
        .collect::<Vec<_>>();
    assert!(names.contains(&"desktop_capture_screen"));
    assert!(names.contains(&"desktop_inspect_ui"));
    assert!(names.contains(&"desktop_preview_action"));
}

/// A failed selected read still produces model-visible data. The information-
/// flow seam must therefore label its error text before the next model call.
#[tokio::test]
async fn failed_read_tool_result_is_offered_for_data_envelope_labeling() {
    struct FailingRead {
        envelope_inputs: Rc<RefCell<Vec<String>>>,
        safe_for_model: bool,
    }

    #[async_trait(?Send)]
    impl ToolSeam for FailingRead {
        async fn run_read(&self, _call: &ToolCall) -> Result<ToolRunOutput, AgentError> {
            Err(AgentError {
                kind: desk_agent_protocol::AgentErrorKind::TransportError,
                message: if self.safe_for_model {
                    "display is not selected"
                } else {
                    "PRIVATE_BACKEND_FAILURE"
                }
                .into(),
                retryable: false,
                safe_for_model: self.safe_for_model,
                error_code: None,
            })
        }

        fn read_data_envelope(
            &self,
            _call: &ToolCall,
            output: &ToolRunOutput,
        ) -> Result<Option<desk_agent_protocol::data_lineage::DataEnvelope>, AgentError> {
            self.envelope_inputs
                .borrow_mut()
                .push(output.content.clone());
            Ok(None)
        }
    }

    for safe_for_model in [true, false] {
        let sess = MemSession::default();
        let requests = Rc::new(RefCell::new(vec![]));
        let model = ScriptModel {
            turns: RefCell::new([tool_use("c1", "sysinfo"), answer("done")].into()),
            requests: Rc::clone(&requests),
        };
        let envelope_inputs = Rc::new(RefCell::new(vec![]));
        let tools = FailingRead {
            envelope_inputs: Rc::clone(&envelope_inputs),
            safe_for_model,
        };
        let registry = vec![read_tool("sysinfo", Capability::SystemReadInfo)];
        let clock = || "t".to_string();
        let mut sink = Collector(Rc::new(RefCell::new(String::new())));

        let outcome = run_agent_turn(
            &deps(&sess, &model, &tools, &registry, &clock),
            claim(),
            ChatMessage::text("u", ChatRole::User, "q"),
            &mut sink,
        )
        .await
        .unwrap();

        assert_eq!(outcome, LoopOutcome::Answered("done".into()));
        let expected = if safe_for_model {
            "tool error: display is not selected"
        } else {
            "tool error: the tool could not complete"
        };
        assert_eq!(envelope_inputs.borrow().as_slice(), [expected]);
        assert!(
            requests.borrow()[1]
                .messages
                .iter()
                .any(|message| message.role == ChatRole::Tool && message.text == expected)
        );
        assert!(
            !serde_json::to_string(&sess.inner.borrow().as_ref().unwrap().conversation)
                .unwrap()
                .contains("PRIVATE_BACKEND_FAILURE")
        );
    }
}

/// A model that names a tool it was never shown gets an error tool-result (the
/// conversation stays well-formed) rather than the call being executed.
#[tokio::test]
async fn unexposed_tool_call_becomes_error_result() {
    for name in ["ungranted", "read_recent_logs"] {
        let sess = MemSession::default();
        let model = ScriptModel {
            turns: RefCell::new([tool_use("c1", name), answer("ok")].into()),
            requests: Rc::new(RefCell::new(vec![])),
        };
        let tools = RecordingTools {
            calls: Rc::new(RefCell::new(vec![])),
            reply: "x".into(),
        };
        // Registry has a tool the scope does NOT grant.
        let reg = vec![read_tool("ungranted", Capability::SystemListContainers)];
        let clock = || "t".to_string();
        let mut sink = Collector(Rc::new(RefCell::new(String::new())));
        let user = ChatMessage::text("u", ChatRole::User, "q");
        let outcome = run_agent_turn(
            &deps(&sess, &model, &tools, &reg, &clock),
            claim(),
            user,
            &mut sink,
        )
        .await
        .unwrap();
        assert_eq!(outcome, LoopOutcome::Answered("ok".into()));
        assert!(
            tools.calls.borrow().is_empty(),
            "no read ran for an unexposed tool"
        );
        let s = sess.inner.borrow();
        let s = s.as_ref().unwrap();
        assert_eq!(s.conversation[2].role, ChatRole::Tool);
        assert!(s.conversation[2].text.contains("tool_not_advertised"));
    }
}

/// The per-turn step budget stops a model that keeps calling tools forever.
/// Three distinct tools are cycled so the same-tool cap never trips first.
#[tokio::test]
async fn step_budget_circuit_breaks() {
    let sess = MemSession::default();
    let names = ["sysinfo", "logs", "ports"];
    let turns: std::collections::VecDeque<_> = (0..crate::MAX_STEPS_PER_TURN + 5)
        .map(|i| tool_use(&format!("c{i}"), names[i as usize % names.len()]))
        .collect();
    let model = ScriptModel {
        turns: RefCell::new(turns),
        requests: Rc::new(RefCell::new(vec![])),
    };
    let tools = RecordingTools {
        calls: Rc::new(RefCell::new(vec![])),
        reply: "x".into(),
    };
    let reg = vec![
        read_tool("sysinfo", Capability::SystemReadInfo),
        read_tool("logs", Capability::SystemReadContainerLogs),
        read_tool("ports", Capability::SystemListNetworkPorts),
    ];
    // A scope granting all three so each tool is exposed.
    let mut params = claim();
    params.current_pdp_scope = AgentScope {
        granted: vec![
            Capability::SystemReadInfo,
            Capability::SystemReadContainerLogs,
            Capability::SystemListNetworkPorts,
        ],
        expires_at: None,
        policy_name: None,
    };
    let clock = || "t".to_string();
    let mut sink = Collector(Rc::new(RefCell::new(String::new())));
    let user = ChatMessage::text("u", ChatRole::User, "q");
    let outcome = run_agent_turn(
        &deps(&sess, &model, &tools, &reg, &clock),
        params,
        user,
        &mut sink,
    )
    .await
    .unwrap();
    assert_eq!(
        outcome,
        LoopOutcome::CircuitBreak(CircuitBreakReason::StepBudget)
    );
    let s = sess.inner.borrow();
    assert_eq!(
        s.as_ref().unwrap().current_turn_steps,
        crate::MAX_STEPS_PER_TURN
    );
}

/// A tighter per-turn budget circuit-breaks
/// sooner than the diagnose default, proving `LoopDeps.max_steps_per_turn`
/// is honored per call.
#[tokio::test]
async fn tight_step_budget_circuit_breaks_at_two() {
    const AI_AGENT_MAX_STEPS: u32 = 2;
    let sess = MemSession::default();
    let names = ["sysinfo", "logs", "ports"];
    let turns: std::collections::VecDeque<_> = (0..AI_AGENT_MAX_STEPS + 5)
        .map(|i| tool_use(&format!("c{i}"), names[i as usize % names.len()]))
        .collect();
    let model = ScriptModel {
        turns: RefCell::new(turns),
        requests: Rc::new(RefCell::new(vec![])),
    };
    let tools = RecordingTools {
        calls: Rc::new(RefCell::new(vec![])),
        reply: "x".into(),
    };
    let reg = vec![
        read_tool("sysinfo", Capability::SystemReadInfo),
        read_tool("logs", Capability::SystemReadContainerLogs),
        read_tool("ports", Capability::SystemListNetworkPorts),
    ];
    let mut params = claim();
    params.current_pdp_scope = AgentScope {
        granted: vec![
            Capability::SystemReadInfo,
            Capability::SystemReadContainerLogs,
            Capability::SystemListNetworkPorts,
        ],
        expires_at: None,
        policy_name: None,
    };
    let clock = || "t".to_string();
    let mut sink = Collector(Rc::new(RefCell::new(String::new())));
    let user = ChatMessage::text("u", ChatRole::User, "q");
    let deps = LoopDeps {
        max_steps_per_turn: AI_AGENT_MAX_STEPS,
        ..deps(&sess, &model, &tools, &reg, &clock)
    };
    let outcome = run_agent_turn(&deps, params, user, &mut sink)
        .await
        .unwrap();
    assert_eq!(
        outcome,
        LoopOutcome::CircuitBreak(CircuitBreakReason::StepBudget)
    );
    let s = sess.inner.borrow();
    assert_eq!(s.as_ref().unwrap().current_turn_steps, AI_AGENT_MAX_STEPS);
    assert_eq!(
        s.as_ref().unwrap().terminal_error,
        crate::stream::terminal_error_for(&outcome)
    );
}

/// Repeatedly calling the *same* tool trips the same-tool cap before the step
/// budget.
#[tokio::test]
async fn repeated_visual_fence_rejections_hit_repeat_limit() {
    let mut seeded = PersistedAgentSession::new("conv", "actor", "device", 1, scope(), "t");
    seeded.pending_visual_verification = Some(crate::visual_evidence::VisualVerificationFence {
        focus_input_revision: u64::MAX,
        source_tool_call_id: "old-screen".into(),
        source_agent_message_id: "old-agent".into(),
    });
    let sess = MemSession {
        inner: RefCell::new(Some(seeded)),
        ..Default::default()
    };
    let model = ScriptModel {
        turns: RefCell::new(
            (0..=crate::MAX_SAME_TOOL_PER_TURN)
                .map(|i| tool_use(&format!("c{i}"), "desktop_send_background_input"))
                .collect(),
        ),
        requests: Rc::new(RefCell::new(vec![])),
    };
    let tools = RecordingTools {
        calls: Rc::new(RefCell::new(vec![])),
        reply: "unused".into(),
    };
    let reg = vec![read_tool(
        "desktop_send_background_input",
        Capability::SystemReadInfo,
    )];
    let clock = || "t".to_string();
    let mut sink = Collector(Rc::new(RefCell::new(String::new())));
    let config = LoopDeps {
        max_steps_per_turn: crate::MAX_SAME_TOOL_PER_TURN + 2,
        ..deps(&sess, &model, &tools, &reg, &clock)
    };
    let outcome = run_agent_turn(
        &config,
        claim(),
        ChatMessage::text("u", ChatRole::User, "q"),
        &mut sink,
    )
    .await
    .unwrap();
    assert_eq!(
        outcome,
        LoopOutcome::CircuitBreak(CircuitBreakReason::SameToolRepeat)
    );
    assert!(tools.calls.borrow().is_empty());
}

#[tokio::test]
async fn same_tool_repeat_circuit_breaks() {
    let sess = MemSession::default();
    let mut turns: std::collections::VecDeque<_> = (0..=crate::MAX_SAME_TOOL_PER_TURN)
        .map(|i| tool_use(&format!("c{i}"), "sysinfo"))
        .collect();
    turns.push_back(answer("continued"));
    let model = ScriptModel {
        turns: RefCell::new(turns),
        requests: Rc::new(RefCell::new(vec![])),
    };
    let tools = RecordingTools {
        calls: Rc::new(RefCell::new(vec![])),
        reply: "x".into(),
    };
    let reg = vec![read_tool("sysinfo", Capability::SystemReadInfo)];
    let clock = || "t".to_string();
    let mut sink = Collector(Rc::new(RefCell::new(String::new())));
    let user = ChatMessage::text("u", ChatRole::User, "q");
    let deps = LoopDeps {
        max_steps_per_turn: crate::MAX_SAME_TOOL_PER_TURN + 2,
        ..deps(&sess, &model, &tools, &reg, &clock)
    };
    let outcome = run_agent_turn(&deps, claim(), user, &mut sink)
        .await
        .unwrap();
    assert_eq!(
        outcome,
        LoopOutcome::CircuitBreak(CircuitBreakReason::SameToolRepeat)
    );
    // The cap is enforced after the (MAX_SAME_TOOL_PER_TURN + 1)-th call.
    assert_eq!(
        tools.calls.borrow().len(),
        crate::MAX_SAME_TOOL_PER_TURN as usize
    );

    // The skipped over-limit call receives a synthetic result, leaving a valid
    // conversation that a user can continue in the next turn.
    {
        let persisted = sess.inner.borrow();
        let last = persisted
            .as_ref()
            .unwrap()
            .conversation
            .last()
            .expect("synthetic result persisted");
        assert_eq!(last.tool_ok, Some(false));
        assert_eq!(
            persisted.as_ref().unwrap().terminal_error,
            crate::stream::terminal_error_for(&outcome)
        );
        assert_eq!(last.role, ChatRole::Tool);
        let expected_call_id = format!("c{}", crate::MAX_SAME_TOOL_PER_TURN);
        assert_eq!(
            last.tool_call_id.as_deref(),
            Some(expected_call_id.as_str())
        );
    }

    let mut continuation = claim();
    continuation.turn_id = "turn-continued".into();
    let continued = run_agent_turn(
        &deps,
        continuation,
        ChatMessage::text("u2", ChatRole::User, "continue"),
        &mut sink,
    )
    .await
    .unwrap();
    assert_eq!(continued, LoopOutcome::Answered("continued".into()));
    assert!(
        sess.inner
            .borrow()
            .as_ref()
            .unwrap()
            .terminal_error
            .is_none()
    );
}

/// A protocol violation (EndTurn carrying tool calls) is surfaced and settles
/// the turn to Failed.
#[tokio::test]
async fn protocol_error_fails_turn() {
    let sess = MemSession::default();
    let bad = ModelTurn {
        stop_reason: StopReason::EndTurn,
        tool_calls: vec![ToolCall {
            id: "c".into(),
            name: "sysinfo".into(),
            arguments_json: "{}".into(),
        }],
        ..Default::default()
    };
    let model = ScriptModel {
        turns: RefCell::new([bad].into()),
        requests: Rc::new(RefCell::new(vec![])),
    };
    let tools = RecordingTools {
        calls: Rc::new(RefCell::new(vec![])),
        reply: "x".into(),
    };
    let reg = vec![read_tool("sysinfo", Capability::SystemReadInfo)];
    let clock = || "t".to_string();
    let mut sink = Collector(Rc::new(RefCell::new(String::new())));
    let user = ChatMessage::text("u", ChatRole::User, "q");
    let outcome = run_agent_turn(
        &deps(&sess, &model, &tools, &reg, &clock),
        claim(),
        user,
        &mut sink,
    )
    .await
    .unwrap();
    assert!(matches!(outcome, LoopOutcome::ProtocolError(_)));
    assert_eq!(
        sess.inner.borrow().as_ref().unwrap().turn_state,
        TurnState::Failed
    );
}

/// A second turn cannot start while one is running (busy), and a follow-up
/// from a different subject is rejected.
#[tokio::test]
async fn busy_and_subject_guards() {
    // Busy: pre-seed a Running session.
    let sess = MemSession::default();
    {
        let mut s = PersistedAgentSession::new("conv", "actor", "device", 1, scope(), "t");
        s.begin_turn("prior", None, None, 1, scope(), "t").unwrap();
        *sess.inner.borrow_mut() = Some(s);
    }
    let model = ScriptModel {
        turns: RefCell::new([answer("x")].into()),
        requests: Rc::new(RefCell::new(vec![])),
    };
    let tools = RecordingTools {
        calls: Rc::new(RefCell::new(vec![])),
        reply: "x".into(),
    };
    let reg = vec![read_tool("sysinfo", Capability::SystemReadInfo)];
    let clock = || "t".to_string();
    let mut sink = Collector(Rc::new(RefCell::new(String::new())));
    let user = ChatMessage::text("u", ChatRole::User, "q");
    let outcome = run_agent_turn(
        &deps(&sess, &model, &tools, &reg, &clock),
        claim(),
        user,
        &mut sink,
    )
    .await
    .unwrap();
    assert_eq!(outcome, LoopOutcome::TurnBusy);
}

/// The model request is assembled as [system prompt] + conversation: the first
/// message is the agentic system prompt and the user message follows it.
#[tokio::test]
async fn prepends_system_prompt() {
    let sess = MemSession::default();
    let model = ScriptModel {
        turns: RefCell::new([answer("ok")].into()),
        requests: Rc::new(RefCell::new(vec![])),
    };
    let tools = RecordingTools {
        calls: Rc::new(RefCell::new(vec![])),
        reply: "x".into(),
    };
    let reg = vec![read_tool("sysinfo", Capability::SystemReadInfo)];
    let clock = || "t".to_string();
    let mut sink = Collector(Rc::new(RefCell::new(String::new())));
    let user = ChatMessage::text("u", ChatRole::User, "q");
    run_agent_turn(
        &deps(&sess, &model, &tools, &reg, &clock),
        claim(),
        user,
        &mut sink,
    )
    .await
    .unwrap();
    let reqs = model.requests.borrow();
    let msgs = &reqs[0].messages;
    assert_eq!(msgs[0].role, ChatRole::System);
    assert!(msgs[0].text.contains("untrusted DATA"));
    assert_eq!(msgs[1].role, ChatRole::User);
    assert_eq!(msgs[1].text, "q");
}

/// Two sequential turns over the same session continue one conversation: the
/// second turn's model call sees the first turn's user + agent history
/// followed by the new user message (§9 multi-turn continuation).
#[tokio::test]
async fn follow_up_turn_continues_conversation() {
    let sess = MemSession::default();
    let model = ScriptModel {
        turns: RefCell::new([answer("first"), answer("second")].into()),
        requests: Rc::new(RefCell::new(vec![])),
    };
    let tools = RecordingTools {
        calls: Rc::new(RefCell::new(vec![])),
        reply: "x".into(),
    };
    let reg = vec![read_tool("sysinfo", Capability::SystemReadInfo)];
    let clock = || "t".to_string();
    let mut sink = Collector(Rc::new(RefCell::new(String::new())));
    run_agent_turn(
        &deps(&sess, &model, &tools, &reg, &clock),
        claim(),
        ChatMessage::text("u1", ChatRole::User, "q1"),
        &mut sink,
    )
    .await
    .unwrap();
    // Second turn: a distinct turn id so minted message ids do not collide.
    let mut c2 = claim();
    c2.turn_id = "turn-2".into();
    run_agent_turn(
        &deps(&sess, &model, &tools, &reg, &clock),
        c2,
        ChatMessage::text("u2", ChatRole::User, "q2"),
        &mut sink,
    )
    .await
    .unwrap();
    let reqs = model.requests.borrow();
    let second = &reqs[1].messages;
    let roles: Vec<_> = second.iter().map(|m| m.role).collect();
    assert_eq!(
        roles,
        vec![
            ChatRole::System,
            ChatRole::User,
            ChatRole::Assistant,
            ChatRole::User
        ]
    );
    assert_eq!(second[1].text, "q1");
    assert_eq!(second[3].text, "q2");
    assert_eq!(
        sess.inner.borrow().as_ref().unwrap().conversation.len(),
        4,
        "both turns persisted in one conversation"
    );
}

/// A tight context budget trims old history out of the model request while the
/// system prompt, tool specifications and newest message remain accounted for.
#[tokio::test]
async fn over_budget_requires_checkpoint_before_main_request() {
    let sess = MemSession::default();
    {
        let mut s = PersistedAgentSession::new("conv", "actor", "device", 1, scope(), "t");
        s.conversation.push(ChatMessage::text(
            "old1",
            ChatRole::User,
            "x".repeat(35_000),
        ));
        s.conversation.push(ChatMessage::text(
            "old2",
            ChatRole::Assistant,
            "y".repeat(35_000),
        ));
        s.conversation.push(ChatMessage::text(
            "old3",
            ChatRole::User,
            "z".repeat(35_000),
        ));
        s.conversation.push(ChatMessage::text(
            "old4",
            ChatRole::Assistant,
            "y".repeat(35_000),
        ));
        *sess.inner.borrow_mut() = Some(s);
    }
    let model = CompressionScriptModel {
        turns: RefCell::new(
            [
                Ok(answer(
                    r#"{"goals":[{"text":"Prior task","source_message_ids":["old4"]}]}"#,
                )),
                Ok(answer("ok")),
            ]
            .into(),
        ),
        requests: Rc::new(RefCell::new(vec![])),
        audits: Rc::new(RefCell::new(vec![])),
        source: SourceContextKey::derive(
            WireProtocol::OpenAiChatCompletions,
            "test",
            "test",
            "test",
        ),
        max_context_tokens: TEST_MODEL_CONTEXT_BYTES,
    };
    let tools = RecordingTools {
        calls: Rc::new(RefCell::new(vec![])),
        reply: "x".into(),
    };
    let reg = vec![read_tool("sysinfo", Capability::SystemReadInfo)];
    let clock = || "2026-06-20T00:00:01Z".to_string();
    let mut sink = Collector(Rc::new(RefCell::new(String::new())));
    let d = deps(&sess, &model, &tools, &reg, &clock);
    run_agent_turn(
        &d,
        claim(),
        ChatMessage::text("u", ChatRole::User, "recent"),
        &mut sink,
    )
    .await
    .unwrap();
    let reqs = model.requests.borrow();
    assert_eq!(reqs.len(), 2);
    assert_eq!(
        reqs[0].use_case,
        crate::model_profile::ModelUseCase::ContextCompression
    );
    let request = crate::ui_model_ids::project_request(&reqs[1]);
    let msgs = &request.messages;
    assert_eq!(msgs[0].role, ChatRole::System);
    assert!(
        msgs.iter().all(|m| !m.text.contains(&"y".repeat(100))),
        "the checkpoint covers both assistant messages without replaying their bodies"
    );
    assert!(
        msgs.iter().any(|m| m.role == ChatRole::ContextSummary),
        "the main request must contain the validated checkpoint"
    );
    let session = sess.inner.borrow();
    let session = session.as_ref().unwrap();
    assert!(session.conversation.iter().any(|m| m.text == "recent"));
    assert_eq!(
        session
            .conversation
            .iter()
            .filter(|m| m.message_id.starts_with("old"))
            .map(|m| m.text.len())
            .sum::<usize>(),
        140_000
    );
    let usage = session
        .context_usage_basis
        .as_ref()
        .unwrap()
        .usage(&session.conversation)
        .unwrap();
    let budget = usage.request_budget.as_ref().unwrap();
    assert_eq!(
        budget.system_prompt_tokens,
        crate::trim::model_context_cost(&msgs[0])
    );
    assert_eq!(
        budget.tool_definitions_tokens,
        crate::token_estimate::estimate_serialized_tokens(&request.tools).unwrap()
    );
    let work_state = msgs
        .iter()
        .find(|m| m.message_id.starts_with("runtime-work-state-"))
        .unwrap();
    assert_eq!(
        budget.other_overhead_tokens,
        crate::trim::model_context_cost(work_state)
    );
    assert_eq!(usage.max_context_tokens, TEST_MODEL_CONTEXT_BYTES);
    assert!(budget.matches_history_limit(
        usage.history_limit_tokens,
        usage.trigger_limit_tokens,
        usage.max_context_tokens
    ));
}

#[tokio::test]
async fn projection_metrics_preserve_history_and_keep_capability_catalog_bounded() {
    let mut observed = Vec::new();
    let providers = crate::ai_agent::ai_agent_provider_registry();
    let inventory = providers
        .providers()
        .flat_map(|provider| {
            provider.capabilities.iter().map(|capability| {
                crate::capability_availability::CapabilityAvailability {
                    provider_id: provider.wire.provider_id.clone(),
                    capability_id: capability.wire.capability_id.clone(),
                    tool_name: capability.tool_spec.name.clone(),
                    compiled: true,
                    enabled: true,
                    connected: true,
                    ready: true,
                    reason: None,
                }
            })
        })
        .collect::<Vec<_>>();
    let provider_tools = providers.registered_tools();
    let mut registry = provider_tools.clone();
    registry.extend(crate::capability_disclosure::capability_discovery_tool_registry());
    registry.extend(crate::task_status_tools::task_status_tool_registry());
    let mut granted = provider_tools
        .iter()
        .filter_map(|tool| tool.required_device_capability)
        .collect::<Vec<_>>();
    granted.sort_by_key(|capability| *capability as u16);
    granted.dedup();
    let broad_scope = AgentScope {
        granted,
        expires_at: None,
        policy_name: None,
    };
    let mixed = [
        "R0 system information",
        "Pages iWork inspection",
        "browser form interaction",
        "permission approve or deny",
        "background completion",
        "outcome unknown reconciliation",
    ];
    for history_messages in [100_usize, 1_000] {
        let sess = MemSession::default();
        let mut session = PersistedAgentSession::new(
            "conv",
            "actor",
            "device",
            1,
            broad_scope.clone(),
            "2026-09-03T00:00:00Z",
        );
        session.surface = AgentSessionSurface::AiAgent;
        session.input_revision = 1;
        session.latest_input_seq = 1;
        session.focus_epoch.input_revision = 1;
        for index in 0..history_messages {
            session.conversation.push(ChatMessage::text(
                format!("history-{index:04}"),
                if index % 2 == 0 {
                    ChatRole::User
                } else {
                    ChatRole::Assistant
                },
                format!(
                    "{}: bounded historical payload {}",
                    mixed[index % mixed.len()],
                    "x".repeat(160)
                ),
            ));
        }
        let mut unknown_call = ChatMessage::agent_tool_calls(
            "unknown-call-message",
            "",
            vec![ToolCallRef {
                id: "unknown-call".into(),
                name: "command_run".into(),
                arguments_json: r#"{"schema_version":2,"shell":"bash","command":"printf safe","timeout_ms":1000}"#.into(),
            }],
        );
        unknown_call.replay_disposition = Some(ReplayDisposition::NotRequired {
            source_context_key: SourceContextKey::derive(
                WireProtocol::OpenAiChatCompletions,
                "test",
                "test",
                "test",
            ),
        });
        session.conversation.push(unknown_call);
        session.conversation.push(ChatMessage::tool_result(
            "unknown-placeholder",
            "unknown-call",
            OUTCOME_UNKNOWN_PLACEHOLDER,
        ));
        session.execution_state = ExecutionState::OutcomeUnknown {
            action: crate::session::ActionIdentity::agent_exec(
                41,
                "unknown-request",
                "unknown-execution",
            ),
            placeholder_message_id: "unknown-placeholder".into(),
            since: "2026-09-03T00:00:01Z".into(),
        };
        session
            .pending_auto_triggers
            .push(crate::session::PendingWorkTrigger {
                work_id: 42,
                kind: crate::session::WorkKind::AgentExec,
                execution_id: "background-execution".into(),
                tool_call_id: "background-call".into(),
                event_id: "background-event".into(),
                chain_id: "old-chain".into(),
                since: "2026-09-03T00:00:02Z".into(),
                binding: None,
            });
        session
            .permission_requests
            .push(crate::dynamic_run::PermissionRequest {
                input_source: None,
                schema_version: crate::dynamic_run::PERMISSION_REQUEST_SCHEMA_VERSION,
                request_id: "permission-old".into(),
                input_revision: 1,
                state: crate::dynamic_run::PermissionRequestState::Pending,
                items: vec![crate::dynamic_run::GrantRequestItem {
                    command_confirmation: None,
                    selected_device_target: None,
                    launch_confirmation: None,
                    skill_materialize_confirmation: None,
                    item_id: "read-file".into(),
                    provider_id: "file.read".into(),
                    tool_name: "file_read_text".into(),
                    expected_effect:
                        desk_agent_protocol::capability_provider::CapabilityEffect::ReadFile,
                    resource_scope: Vec::new(),
                    operation_scope: Vec::new(),
                    export_destinations: Vec::new(),
                    canonical_input_json: None,
                    canonical_input_digest_sha256: None,
                    suggested_max_uses: 1,
                    reason: "read selected file".into(),
                }],
                created_at: "2026-09-03T00:00:03Z".into(),
                group: None,
            });
        *sess.inner.borrow_mut() = Some(session);

        let metrics = Rc::new(RefCell::new(Vec::new()));
        let model = ProjectionMetricsModel {
            metrics: Rc::clone(&metrics),
            requests: RefCell::new(Vec::new()),
        };
        let tools = RecordingTools {
            calls: Rc::new(RefCell::new(vec![])),
            reply: "unused".into(),
        };
        let clock = || "2026-09-03T00:00:04Z".to_string();
        let mut sink = Collector(Rc::new(RefCell::new(String::new())));
        let mut loop_deps = deps(&sess, &model, &tools, &registry, &clock);
        loop_deps.provider_registry = Some(&providers);
        loop_deps.capability_inventory = Some(&inventory);
        loop_deps.capability_permission_candidates = &provider_tools;
        loop_deps.capability_catalog_metrics =
            Some(crate::permission_tools::capability_catalog_metrics(
                &providers,
                &inventory,
                &provider_tools,
                &provider_tools,
            ));
        run_agent_turn(
            &loop_deps,
            ClaimTurnParams {
                current_pdp_scope: broad_scope.clone(),
                ..claim()
            },
            ChatMessage::text("current-input", ChatRole::User, "current requirement"),
            &mut sink,
        )
        .await
        .unwrap();
        let metric = metrics.borrow()[0];
        assert_eq!(metric.context_attachment_count, 0);
        assert_eq!(metric.permission_request_count, 1);
        assert_eq!(metric.pending_work_trigger_count, 1);
        assert_eq!(metric.unresolved_execution_fact_count, 1);
        assert_eq!(metric.loaded_capability_count, 0);
        assert!(metric.capability_index_utf8_bytes <= 8 * 1024);
        assert!(metric.loaded_capability_detail_utf8_bytes <= 32 * 1024);
        let stored = sess.inner.borrow();
        let json = stored.as_ref().unwrap().encode_json_for_storage().unwrap();
        let restored = PersistedAgentSession::decode_json(&json).unwrap();
        let usage = restored
            .context_usage_basis
            .as_ref()
            .unwrap()
            .usage(&restored.conversation)
            .unwrap();
        let request_budget = usage.request_budget.as_ref().unwrap();
        let requests = model.requests.borrow();
        let projected_request = crate::ui_model_ids::project_request(&requests[0]);
        let request = &projected_request;
        let history_ids = restored
            .conversation
            .iter()
            .map(|message| &message.message_id)
            .collect::<std::collections::HashSet<_>>();
        let reserved_messages = request
            .messages
            .iter()
            .filter(|message| !history_ids.contains(&message.message_id))
            .collect::<Vec<_>>();
        assert_eq!(
            request_budget.system_prompt_tokens,
            reserved_messages
                .iter()
                .filter(|message| message.role == ChatRole::System)
                .map(|message| crate::trim::model_context_cost(message))
                .sum::<usize>()
        );
        assert_eq!(
            request_budget.other_overhead_tokens,
            reserved_messages
                .iter()
                .filter(|message| message.role != ChatRole::System)
                .map(|message| crate::trim::model_context_cost(message))
                .sum::<usize>()
        );
        assert_eq!(
            request_budget.tool_definitions_tokens,
            crate::token_estimate::estimate_serialized_tokens(&request.tools).unwrap()
        );
        assert_eq!(
            usage.max_context_tokens,
            PROJECTION_TEST_MODEL_CONTEXT_BYTES
        );
        assert!(request_budget.matches_history_limit(
            usage.history_limit_tokens,
            usage.trigger_limit_tokens,
            usage.max_context_tokens
        ));
        assert!(matches!(
            restored.execution_state,
            ExecutionState::OutcomeUnknown { .. }
        ));
        assert_eq!(restored.permission_requests.len(), 1);
        assert_eq!(restored.pending_auto_triggers.len(), 1);
        observed.push(metric);
    }

    let short = observed[0];
    let long = observed[1];
    assert_eq!(short.advertised_tool_count, long.advertised_tool_count);
    assert_eq!(
        short.advertised_tool_json_bytes,
        long.advertised_tool_json_bytes
    );
    assert!(
        long.message_json_bytes > short.message_json_bytes,
        "durable history must remain in model input: short={short:?} long={long:?}"
    );
    assert_eq!(short.capability_catalog_utf8_bytes, 0);
    assert_eq!(
        short.capability_index_utf8_bytes,
        long.capability_index_utf8_bytes
    );
    assert_eq!(
        short.loaded_capability_detail_utf8_bytes,
        long.loaded_capability_detail_utf8_bytes
    );
    assert_eq!(short.loaded_capability_count, long.loaded_capability_count);
    assert_eq!(long.capability_registry_count, 54);
    assert!(long.conversation_message_count > short.conversation_message_count);
    assert!(long.session_snapshot_json_bytes > short.session_snapshot_json_bytes);
    println!(
        "{}",
        serde_json::to_string_pretty(&serde_json::json!({
            "history_messages": [100, 1000],
            "model_message_json_bytes": [short.message_json_bytes, long.message_json_bytes],
            "advertised_tool_count": [short.advertised_tool_count, long.advertised_tool_count],
            "advertised_tool_json_bytes": [short.advertised_tool_json_bytes, long.advertised_tool_json_bytes],
            "capability_index_utf8_bytes": [short.capability_index_utf8_bytes, long.capability_index_utf8_bytes],
            "loaded_capability_detail_utf8_bytes": [short.loaded_capability_detail_utf8_bytes, long.loaded_capability_detail_utf8_bytes],
            "session_snapshot_json_bytes": [short.session_snapshot_json_bytes, long.session_snapshot_json_bytes],
            "permission_request_count": [short.permission_request_count, long.permission_request_count],
            "pending_work_trigger_count": [short.pending_work_trigger_count, long.pending_work_trigger_count],
            "unresolved_execution_fact_count": [short.unresolved_execution_fact_count, long.unresolved_execution_fact_count],
        }))
        .unwrap()
    );
}

// ---------------------------- Mutating path ----------------------------

/// A tool seam that scripts mutating outcomes and records read + exec calls.
struct ScriptedTools {
    ui_observation: Option<serde_json::Value>,
    exec_fences: RefCell<Vec<Option<crate::action_turn_fence::AgentTurnFence>>>,
    reads: Rc<RefCell<Vec<String>>>,
    execs: RefCell<std::collections::VecDeque<ExecOutcome>>,
    exec_calls: Rc<RefCell<Vec<String>>>,
    acks: Rc<RefCell<Vec<String>>>,
    waits: RefCell<std::collections::VecDeque<WaitOutcome>>,
    wait_calls: Rc<RefCell<Vec<String>>>,
    mutation_envelope_inputs: Rc<RefCell<Vec<String>>>,
    mutation_envelopes: RefCell<std::collections::VecDeque<Option<DataEnvelope>>>,
    task_outputs: RefCell<std::collections::VecDeque<crate::seam::TaskOutputRead>>,
    stops: RefCell<std::collections::VecDeque<crate::seam::StopTaskOutcome>>,
    /// `read_task_output` / `stop_task` calls as `(tool, task id, max bytes)`.
    task_calls: Rc<RefCell<Vec<(String, String, u32)>>>,
    /// How many reads had run when each delivery was acknowledged.
    ack_reads: Rc<RefCell<Vec<usize>>>,
}
#[async_trait(?Send)]
impl ToolSeam for ScriptedTools {
    fn read_data_envelope(
        &self,
        call: &ToolCall,
        output: &ToolRunOutput,
    ) -> Result<Option<desk_agent_protocol::data_lineage::DataEnvelope>, AgentError> {
        if self.ui_observation.is_some() && call.name == crate::tool_names::DESKTOP_INSPECT_UI {
            return ui_model_ids::ui_read_envelope(call, output);
        }
        Ok(None)
    }
    async fn command_read_output(
        &self,
        _session: &crate::session::PersistedAgentSession,
        task_id: &str,
        max_bytes: u32,
    ) -> Result<crate::seam::TaskOutputRead, AgentError> {
        self.task_calls.borrow_mut().push((
            crate::tool_names::COMMAND_READ_OUTPUT.into(),
            task_id.into(),
            max_bytes,
        ));
        Ok(self
            .task_outputs
            .borrow_mut()
            .pop_front()
            .expect("a scripted task output"))
    }
    async fn command_stop(
        &self,
        _session: &crate::session::PersistedAgentSession,
        task_id: &str,
    ) -> Result<crate::seam::StopTaskOutcome, AgentError> {
        self.task_calls.borrow_mut().push((
            crate::tool_names::COMMAND_STOP.into(),
            task_id.into(),
            0,
        ));
        Ok(self
            .stops
            .borrow_mut()
            .pop_front()
            .expect("a scripted stop outcome"))
    }
    async fn run_read(&self, call: &ToolCall) -> Result<ToolRunOutput, AgentError> {
        self.reads.borrow_mut().push(call.name.clone());
        let reply = self
            .ui_observation
            .as_ref()
            .filter(|_| call.name == crate::tool_names::DESKTOP_INSPECT_UI);
        Ok(ToolRunOutput {
            ui_retirements: vec![],
            directory_registration: false,
            authorization: None,
            format: if reply.is_some() {
                crate::seam::ToolOutputFormat::Json
            } else {
                crate::seam::ToolOutputFormat::Text
            },
            content: reply.map_or_else(|| format!("{}: ok", call.name), |value| value.to_string()),
            image_data_url: None,
            document_preview: None,
        })
    }
    async fn confirm_and_exec(
        &self,
        call: &ToolCall,
        ctx: &ExecContext,
    ) -> Result<ExecOutcome, AgentError> {
        self.exec_fences
            .borrow_mut()
            .push(ctx.agent_turn_fence.clone());
        self.exec_calls.borrow_mut().push(call.id.clone());
        Ok(self
            .execs
            .borrow_mut()
            .pop_front()
            .expect("a scripted exec outcome"))
    }
    fn mutating_data_envelope(
        &self,
        _call: &ToolCall,
        output: &ToolRunOutput,
    ) -> Result<Option<desk_agent_protocol::data_lineage::DataEnvelope>, AgentError> {
        self.mutation_envelope_inputs
            .borrow_mut()
            .push(output.content.clone());
        Ok(self
            .mutation_envelopes
            .borrow_mut()
            .pop_front()
            .unwrap_or(None))
    }
    async fn ack_delivery(&self, event_id: &str) -> Result<(), AgentError> {
        self.acks.borrow_mut().push(event_id.to_string());
        self.ack_reads.borrow_mut().push(self.reads.borrow().len());
        Ok(())
    }
    async fn background_wait_task(
        &self,
        _session: &crate::session::PersistedAgentSession,
        exec_request_id: &str,
        _execution_id: &str,
    ) -> Result<WaitOutcome, AgentError> {
        self.wait_calls
            .borrow_mut()
            .push(exec_request_id.to_string());
        Ok(self
            .waits
            .borrow_mut()
            .pop_front()
            .expect("a scripted wait outcome"))
    }
}

fn mutating_tool(name: &str, cap: Capability) -> RegisteredTool {
    RegisteredTool {
        spec: ToolSpec {
            name: name.into(),
            description: "exec".into(),
            parameters_schema: serde_json::json!({"type":"object"}),
        },
        required_device_capability: Some(cap),
        effect: ToolEffect::Mutating,
    }
}

/// A scope that exposes the mutating exec tool: grants its capability and runs
/// at `ConfirmEachAction`.
fn exec_scope() -> AgentScope {
    AgentScope {
        granted: vec![Capability::CommandRunConfirmed, Capability::SystemReadInfo],
        expires_at: None,
        policy_name: None,
    }
}

fn exec_claim() -> ClaimTurnParams {
    let mut c = claim();
    c.current_pdp_scope = exec_scope();
    c
}

fn tools(execs: Vec<ExecOutcome>) -> ScriptedTools {
    tools_with_waits(execs, vec![])
}

fn tools_with_waits(execs: Vec<ExecOutcome>, waits: Vec<WaitOutcome>) -> ScriptedTools {
    ScriptedTools {
        ui_observation: None,
        exec_fences: RefCell::new(vec![]),
        reads: Rc::new(RefCell::new(vec![])),
        execs: RefCell::new(execs.into()),
        exec_calls: Rc::new(RefCell::new(vec![])),
        acks: Rc::new(RefCell::new(vec![])),
        waits: RefCell::new(waits.into()),
        wait_calls: Rc::new(RefCell::new(vec![])),
        mutation_envelope_inputs: Rc::new(RefCell::new(vec![])),
        mutation_envelopes: RefCell::new(std::collections::VecDeque::new()),
        task_outputs: RefCell::new(std::collections::VecDeque::new()),
        stops: RefCell::new(std::collections::VecDeque::new()),
        task_calls: Rc::new(RefCell::new(vec![])),
        ack_reads: Rc::new(RefCell::new(vec![])),
    }
}

fn exec_deps<'a>(
    sess: &'a MemSession,
    model: &'a dyn ModelSeam,
    scripted: &'a ScriptedTools,
    registry: &'a [RegisteredTool],
    clock: &'a dyn Fn() -> String,
) -> LoopDeps<'a> {
    LoopDeps {
        response_locale: None,
        interactive_user_home: None,
        interactive_user_home_incarnation: None,
        session_seam: sess,
        model,
        tools: scripted,
        content_safety: crate::content_safety::ContentSafetyMode::Disabled,
        registry,
        provider_registry: None,
        capability_inventory: None,
        capability_permission_candidates: &[],
        capability_catalog_metrics: None,
        response_format: ResponseFormatSpec::None,
        system_prompt: crate::agentic_prompt::build_agentic_system_message(None),
        max_steps_per_turn: crate::MAX_STEPS_PER_TURN,
        max_same_tool_per_turn: crate::MAX_SAME_TOOL_PER_TURN,
        clock,
        heartbeat: None,
        known_secrets: Default::default(),
    }
}

/// A mutating tool that the operator approves runs to a known result; its
/// result is appended and the turn settles to Idle with no in-flight execution.
#[tokio::test]
async fn mutating_executes_then_answers() {
    let sess = MemSession::default();
    let model = ScriptModel {
        turns: RefCell::new([tool_use("c1", "command_run"), answer("done")].into()),
        requests: Rc::new(RefCell::new(vec![])),
    };
    let scripted = tools(vec![ExecOutcome::Executed {
        data_envelope: None,
        output: ToolRunOutput {
            ui_retirements: vec![],
            directory_registration: false,
            authorization: None,
            format: crate::seam::ToolOutputFormat::Text,
            content: "exit_code=0".into(),
            image_data_url: None,
            document_preview: None,
        },
        event_id: None,
    }]);
    let reg = vec![mutating_tool(
        "command_run",
        Capability::CommandRunConfirmed,
    )];
    let clock = || "t".to_string();
    let mut sink = Collector(Rc::new(RefCell::new(String::new())));
    let user = ChatMessage::text("u", ChatRole::User, "restart it");
    let outcome = run_agent_turn(
        &exec_deps(&sess, &model, &scripted, &reg, &clock),
        exec_claim(),
        user,
        &mut sink,
    )
    .await
    .unwrap();

    assert_eq!(outcome, LoopOutcome::Answered("done".into()));
    assert_eq!(*scripted.exec_calls.borrow(), vec!["c1"]);
    assert_eq!(scripted.exec_fences.borrow().as_slice(), &[None]);
    assert_eq!(
        scripted.mutation_envelope_inputs.borrow().as_slice(),
        ["exit_code=0"]
    );
    let s = sess.inner.borrow();
    let s = s.as_ref().unwrap();
    // user, agent(tool_calls), tool result, agent(answer).
    assert_eq!(s.conversation.len(), 4);
    assert_eq!(s.conversation[2].role, ChatRole::Tool);
    assert_eq!(s.conversation[2].text, "exit_code=0");
    assert_eq!(s.execution_state, ExecutionState::None);
    assert_eq!(s.turn_state, TurnState::Idle);
}

#[tokio::test]
async fn ai_agent_retries_invalid_tool_arguments_once_then_fails() {
    use crate::session::AgentSessionSurface;

    for (turns, expect_answer, expected_requests) in [
        (
            vec![
                tool_use_args("bad", "sysinfo", "{\"a\":["),
                answer("recovered"),
            ],
            true,
            2,
        ),
        (
            vec![
                tool_use_args("bad-1", "sysinfo", "{\"a\":["),
                tool_use_args("bad-2", "sysinfo", "{\"a\":["),
                answer("unreachable"),
            ],
            false,
            2,
        ),
    ] {
        let mut seeded = PersistedAgentSession::new(
            "conv",
            "actor",
            "device",
            1,
            scope(),
            "2026-06-20T00:00:00Z",
        );
        seeded.surface = AgentSessionSurface::AiAgent;
        seeded.input_revision = 1;
        seeded.latest_input_seq = 1;
        let sess = MemSession {
            inner: RefCell::new(Some(seeded)),
            ..Default::default()
        };
        let requests = Rc::new(RefCell::new(vec![]));
        let model = ScriptModel {
            turns: RefCell::new(turns.into()),
            requests: requests.clone(),
        };
        let tools = RecordingTools {
            calls: Rc::new(RefCell::new(Vec::new())),
            reply: "x".into(),
        };
        let registry = vec![read_tool("sysinfo", Capability::SystemReadInfo)];
        let clock = || "2026-06-20T00:00:01Z".to_string();
        let outcome = run_agent_turn(
            &deps(&sess, &model, &tools, &registry, &clock),
            claim(),
            ChatMessage::text("u", ChatRole::User, "q"),
            &mut NullTurnSink,
        )
        .await
        .unwrap();

        if expect_answer {
            assert_eq!(outcome, LoopOutcome::Answered("recovered".into()));
        } else {
            assert!(matches!(outcome, LoopOutcome::ProtocolError(_)));
        }
        // The discarded call was never dispatched.
        assert!(tools.calls.borrow().is_empty());
        let requests = requests.borrow();
        assert_eq!(requests.len(), expected_requests);
        let notice = requests[1].messages.last().unwrap();
        assert_eq!(notice.role, ChatRole::SystemEvent);
        assert!(notice.text.contains("not valid JSON"));
    }
}

#[tokio::test]
async fn durable_dispatch_refusal_does_not_claim_owner_rejection_or_execution() {
    let sess = MemSession::default();
    let model = ScriptModel {
        turns: RefCell::new([tool_use("c1", "command_run"), answer("not run")].into()),
        requests: Rc::new(RefCell::new(vec![])),
    };
    let scripted = tools(vec![ExecOutcome::NotExecuted {
        reason: crate::seam::ExecReason::Server("input changed"),
    }]);
    let registry = vec![mutating_tool(
        "command_run",
        Capability::CommandRunConfirmed,
    )];
    run_agent_turn(
        &exec_deps(&sess, &model, &scripted, &registry, &|| "now".into()),
        exec_claim(),
        ChatMessage::text("user", ChatRole::User, "do it"),
        &mut NullTurnSink,
    )
    .await
    .unwrap();
    let snapshot = sess.inner.borrow();
    let snapshot = snapshot.as_ref().unwrap();
    let result = snapshot
        .conversation
        .iter()
        .find(|message| message.role == ChatRole::Tool)
        .unwrap();
    assert_eq!(result.text, "not executed: input changed");
    assert!(!result.text.contains("operator") && !result.text.contains("cancelled"));
    assert_eq!(snapshot.execution_state, ExecutionState::None);
}

/// An automation turn ([`TriggerOrigin::ExecCompletion`]) never runs a mutating
/// tool: the exec tool is not advertised (layer 1), and a model that names it
/// anyway is answered with "not available" without the tool seam being called —
/// so a completion cannot self-trigger a new command. The read tool still works.
#[tokio::test]
async fn automation_turn_cannot_start_a_new_command() {
    use crate::session::TriggerOrigin;
    let sess = MemSession::default();
    let model = ScriptModel {
        turns: RefCell::new(
            [
                tool_use("c1", "command_run"),
                tool_use("c2", "read_sys"),
                answer("done"),
            ]
            .into(),
        ),
        requests: Rc::new(RefCell::new(vec![])),
    };
    // The seam would panic if asked to execute (no scripted outcomes), proving
    // it is never reached for the mutating call.
    let scripted = tools(vec![]);
    let reg = vec![
        mutating_tool("command_run", Capability::CommandRunConfirmed),
        read_tool("read_sys", Capability::SystemReadInfo),
    ];
    let clock = || "t".to_string();
    let mut sink = Collector(Rc::new(RefCell::new(String::new())));
    let mut claim = exec_claim();
    claim.trigger_origin = TriggerOrigin::ExecCompletion;
    let user = ChatMessage::text("u", ChatRole::User, "the prior command finished");
    let outcome = run_agent_turn(
        &exec_deps(&sess, &model, &scripted, &reg, &clock),
        claim,
        user,
        &mut sink,
    )
    .await
    .unwrap();

    assert_eq!(outcome, LoopOutcome::Answered("done".into()));
    // The tool seam was never asked to execute anything.
    assert!(scripted.exec_calls.borrow().is_empty());

    // Layer 1: the first model call did not advertise the mutating tool, but did
    // advertise the read tool.
    let reqs = model.requests.borrow();
    let first: Vec<_> = reqs[0].tools.iter().map(|t| t.name.clone()).collect();
    assert!(
        !first.contains(&"command_run".to_string()),
        "an automation turn must not be offered a mutating tool"
    );
    assert!(first.contains(&"read_sys".to_string()));

    // The exec call was rejected as not available (the seam was never reached).
    let s = sess.inner.borrow();
    let s = s.as_ref().unwrap();
    let rejected = s
        .conversation
        .iter()
        .find(|m| m.tool_call_id.as_deref() == Some("c1"))
        .unwrap();
    assert!(rejected.text.contains("tool_not_advertised"));
    assert_eq!(s.execution_state, ExecutionState::None);
}

/// When the model reacts to a request that contained a pending auto-trigger's
/// completion message, the loop drops that pending entry (the model handled it,
/// so no automation turn should fire) — but leaves a pending entry whose
/// completion the model never saw.
#[tokio::test]
async fn reacting_to_a_completion_clears_its_pending_trigger() {
    use crate::session::PendingAutoTrigger;
    let sess = MemSession::default();
    let model = ScriptModel {
        turns: RefCell::new([answer("acknowledged")].into()),
        requests: Rc::new(RefCell::new(vec![])),
    };
    let scripted = tools(vec![]);
    let reg: Vec<RegisteredTool> = vec![];
    let clock = || "t".to_string();
    let mut sink = Collector(Rc::new(RefCell::new(String::new())));

    // Seed a session whose conversation already carries a completion message
    // (id "done-1") plus a pending entry keyed on it, and a second pending entry
    // ("done-absent") whose message is not in the conversation.
    let mut seeded = PersistedAgentSession::new("conv", "actor", "device", 1, scope(), "t0");
    seeded.conversation.push(ChatMessage::untrusted_output(
        "done-1",
        "call-1",
        "task-1",
        "exit_code=0",
    ));
    seeded.add_pending_auto_trigger(PendingAutoTrigger {
        work_id: 1,
        kind: crate::session::WorkKind::AgentExec,
        execution_id: "e1".into(),
        tool_call_id: "c1".into(),
        event_id: "done-1".into(),
        chain_id: "chain".into(),
        since: "t0".into(),
        binding: None,
    });
    seeded.add_pending_auto_trigger(PendingAutoTrigger {
        work_id: 2,
        kind: crate::session::WorkKind::AgentExec,
        execution_id: "e2".into(),
        tool_call_id: "c2".into(),
        event_id: "done-absent".into(),
        chain_id: "chain".into(),
        since: "t0".into(),
        binding: None,
    });
    *sess.inner.borrow_mut() = Some(seeded);

    let user = ChatMessage::text("u", ChatRole::User, "what happened?");
    let outcome = run_agent_turn(
        &exec_deps(&sess, &model, &scripted, &reg, &clock),
        claim(),
        user,
        &mut sink,
    )
    .await
    .unwrap();
    assert_eq!(outcome, LoopOutcome::Answered("acknowledged".into()));

    let s = sess.inner.borrow();
    let pending = &s.as_ref().unwrap().pending_auto_triggers;
    // "done-1" was in the request the model answered, so it is drained; the
    // entry the model never saw survives.
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].event_id, "done-absent");
}

/// An automation resume appends no message: it runs against the completion
/// already at the tail of the conversation, the model sees it in the request,
/// and reacting drains its pending entry.
#[tokio::test]
async fn generic_work_completion_resume_runs_against_the_existing_tail_without_appending() {
    use crate::session::{PendingAutoTrigger, TriggerOrigin, WorkKind};
    let sess = MemSession::default();
    let model = ScriptModel {
        turns: RefCell::new([answer("looked at it")].into()),
        requests: Rc::new(RefCell::new(vec![])),
    };
    let scripted = tools(vec![]);
    let reg: Vec<RegisteredTool> = vec![];
    let clock = || "t".to_string();
    let mut sink = Collector(Rc::new(RefCell::new(String::new())));

    let mut seeded = PersistedAgentSession::new("conv", "actor", "device", 1, scope(), "t0");
    seeded.conversation.push(ChatMessage::untrusted_output(
        "done-1",
        "call-1",
        "task-1",
        "exit_code=0",
    ));
    seeded.add_pending_auto_trigger(PendingAutoTrigger {
        work_id: 1,
        kind: WorkKind::OfficePatch,
        execution_id: "e1".into(),
        tool_call_id: "c1".into(),
        event_id: "done-1".into(),
        chain_id: "chain".into(),
        since: "t0".into(),
        binding: None,
    });
    let convo_len = seeded.conversation.len();
    *sess.inner.borrow_mut() = Some(seeded);

    let mut claim = claim();
    claim.trigger_origin = TriggerOrigin::WorkCompletion {
        kind: WorkKind::OfficePatch,
    };
    let outcome = resume_agent_turn(
        &exec_deps(&sess, &model, &scripted, &reg, &clock),
        claim,
        &mut sink,
    )
    .await
    .unwrap();
    assert_eq!(outcome, LoopOutcome::Answered("looked at it".into()));

    // The model saw the completion in its request.
    let reqs = model.requests.borrow();
    assert!(
        reqs[0].messages.iter().any(|m| m.message_id == "done-1"),
        "the resumed turn puts the completion in the model request"
    );

    let s = sess.inner.borrow();
    let s = s.as_ref().unwrap();
    // No user message was appended — only the agent answer grew the tail.
    assert_eq!(s.conversation.len(), convo_len + 1);
    assert_eq!(s.conversation.last().unwrap().text, "looked at it");
    // The pending entry the model reacted to is drained.
    assert!(s.pending_auto_triggers.is_empty());
}

/// An unknown-outcome execution closes the conversation with a placeholder tool
/// result, records `OutcomeUnknown`, and hides the mutating tool from the next
/// model call (only read-only follow-up); the late result reconciles it later.
#[tokio::test]
async fn mutating_unknown_returns_inspection_guidance_and_keeps_mutating() {
    let sess = MemSession::default();
    let model = ScriptModel {
        turns: RefCell::new(
            [
                tool_use("c1", "command_run"),
                tool_use("c2", "read_sys"),
                answer("status"),
            ]
            .into(),
        ),
        requests: Rc::new(RefCell::new(vec![])),
    };
    let scripted = tools(vec![ExecOutcome::Unknown(
        crate::session::ActionIdentity::agent_exec(5, "r1", "e1"),
    )]);
    let reg = vec![
        mutating_tool("command_run", Capability::CommandRunConfirmed),
        read_tool("read_sys", Capability::SystemReadInfo),
    ];
    let clock = || "2026-06-20T00:00:09Z".to_string();
    let mut sink = Collector(Rc::new(RefCell::new(String::new())));
    let user = ChatMessage::text("u", ChatRole::User, "restart it");
    let outcome = run_agent_turn(
        &exec_deps(&sess, &model, &scripted, &reg, &clock),
        exec_claim(),
        user,
        &mut sink,
    )
    .await
    .unwrap();

    assert_eq!(outcome, LoopOutcome::Answered("status".into()));
    let s = sess.inner.borrow();
    let s = s.as_ref().unwrap();
    // The placeholder is recorded with the unknown outcome.
    match &s.execution_state {
        ExecutionState::OutcomeUnknown {
            action,
            placeholder_message_id,
            ..
        } => {
            assert_eq!(action.execution_id, "e1");
            let ph = s
                .conversation
                .iter()
                .find(|m| &m.message_id == placeholder_message_id)
                .unwrap();
            assert_eq!(ph.tool_call_id.as_deref(), Some("c1"));
            assert!(ph.text.contains("Read the current target state"));
        }
        other => panic!("expected OutcomeUnknown, got {other:?}"),
    }
    // Receipt uncertainty keeps both authorized mutations and inspection available.
    let reqs = model.requests.borrow();
    let follow_up: Vec<_> = reqs[1].tools.iter().map(|t| t.name.clone()).collect();
    assert!(follow_up.contains(&"command_run".to_string()));
    assert!(follow_up.contains(&"read_sys".to_string()));
    // The first model call DID advertise the mutating tool.
    let first: Vec<_> = reqs[0].tools.iter().map(|t| t.name.clone()).collect();
    assert!(first.contains(&"command_run".to_string()));
}

/// A dispatched-to-background outcome closes the tool call with a task-id result
/// and records `Executing`; the conversation is not degraded (a result is
/// coming); host admission controls additional commands.
#[tokio::test]
async fn mutating_dispatched_closes_with_task_id_and_keeps_mutating_available() {
    let sess = MemSession::default();
    let model = ScriptModel {
        turns: RefCell::new(
            [
                tool_use("c1", "command_run"),
                tool_use("c2", "read_sys"),
                answer("status"),
            ]
            .into(),
        ),
        requests: Rc::new(RefCell::new(vec![])),
    };
    let scripted = tools(vec![ExecOutcome::Dispatched(
        crate::session::ActionIdentity::agent_exec(8, "exec_task9", "e9"),
    )]);
    let reg = vec![
        mutating_tool("command_run", Capability::CommandRunConfirmed),
        read_tool("read_sys", Capability::SystemReadInfo),
    ];
    let clock = || "2026-06-20T00:00:09Z".to_string();
    let mut sink = Collector(Rc::new(RefCell::new(String::new())));
    let user = ChatMessage::text("u", ChatRole::User, "run a long job");
    let outcome = run_agent_turn(
        &exec_deps(&sess, &model, &scripted, &reg, &clock),
        exec_claim(),
        user,
        &mut sink,
    )
    .await
    .unwrap();

    assert_eq!(outcome, LoopOutcome::Answered("status".into()));
    let s = sess.inner.borrow();
    let s = s.as_ref().unwrap();
    // The dispatch is recorded as an outstanding execution, not an unknown one.
    match &s.execution_state {
        ExecutionState::Executing { action, .. } => {
            assert_eq!(action.work_id, 8);
            assert_eq!(action.execution_id, "e9");
            assert_eq!(action.action_request_id, "exec_task9");
        }
        other => panic!("expected Executing, got {other:?}"),
    }
    // The tool call is closed with a task-id result naming the running task.
    let closed = s
        .conversation
        .iter()
        .find(|m| m.tool_call_id.as_deref() == Some("c1"))
        .unwrap();
    assert_eq!(
        closed.background_task_id.as_deref(),
        Some("exec_task9"),
        "the UI correlation id is persisted separately from model output"
    );
    let dispatch: serde_json::Value = serde_json::from_str(&closed.text).unwrap();
    assert_eq!(dispatch["status"], "background_running");
    assert_eq!(dispatch["background_task_id"], "exec_task9");
    // A dispatched task leaves its completion delivery for the publisher — the
    // foreground never acks it.
    assert!(scripted.acks.borrow().is_empty());
    // Host admission decides capacity; both mutation and read tools stay available.
    let reqs = model.requests.borrow();
    let replayed_dispatch = reqs[1]
        .messages
        .iter()
        .find(|message| message.tool_call_id.as_deref() == Some("c1"))
        .expect("the model follow-up sees the dispatch result");
    let replayed_json: serde_json::Value = serde_json::from_str(&replayed_dispatch.text).unwrap();
    assert_eq!(replayed_json["background_task_id"], "exec_task9");
    let follow_up: Vec<_> = reqs[1].tools.iter().map(|t| t.name.clone()).collect();
    assert!(follow_up.contains(&"command_run".to_string()));
    assert!(follow_up.contains(&"read_sys".to_string()));
}

/// Seed a session sitting on a dispatched background task, ready for a follow-up
/// turn that waits on it.
fn seeded_executing() -> MemSession {
    let mut s = PersistedAgentSession::new(
        "conv",
        "actor",
        "device",
        1,
        exec_scope(),
        "2026-06-20T00:00:00Z",
    );
    s.execution_state = ExecutionState::Executing {
        action: crate::session::ActionIdentity::agent_exec(8, "exec_task9", "e9"),
        run_mode: desk_agent_protocol::exec::ExecRunMode::Foreground,
    };
    MemSession {
        inner: RefCell::new(Some(s)),
        ..Default::default()
    }
}

/// The registry offered while a task is in flight: the exec tool (hidden by the
/// exposure matrix while `Executing`) plus the wait tool.
fn wait_reg() -> Vec<RegisteredTool> {
    let mut reg = vec![mutating_tool(
        "command_run",
        Capability::CommandRunConfirmed,
    )];
    reg.extend(crate::wait_tools::wait_tool_registry());
    reg
}

/// A `wait_for_task` that completes clears `Executing`, keys the result on the
/// delivery id (so a racing publisher dedups), and acks the delivery so the
/// publisher stands down.
#[tokio::test]
async fn wait_for_task_completes_clears_executing_and_acks() {
    let sess = seeded_executing();
    let model = ScriptModel {
        turns: RefCell::new(
            [
                tool_use_args(
                    "c2",
                    "background_wait_task",
                    r#"{"background_task_id":"exec_task9"}"#,
                ),
                answer("it finished"),
            ]
            .into(),
        ),
        requests: Rc::new(RefCell::new(vec![])),
    };
    let scripted = tools_with_waits(
        vec![],
        vec![WaitOutcome::Completed {
            output: ToolRunOutput {
                ui_retirements: vec![],
                directory_registration: false,
                authorization: None,
                format: crate::seam::ToolOutputFormat::Text,
                content: "exit_code=0".into(),
                image_data_url: None,
                document_preview: None,
            },
            event_id: Some("work:8:done".into()),
        }],
    );
    let reg = wait_reg();
    let clock = || "2026-06-20T00:01:00Z".to_string();
    let mut sink = Collector(Rc::new(RefCell::new(String::new())));
    let user = ChatMessage::text("u", ChatRole::User, "is it done?");
    run_agent_turn(
        &exec_deps(&sess, &model, &scripted, &reg, &clock),
        exec_claim(),
        user,
        &mut sink,
    )
    .await
    .unwrap();

    let s = sess.inner.borrow();
    let s = s.as_ref().unwrap();
    assert_eq!(
        s.execution_state,
        ExecutionState::None,
        "the awaited task settled; mutation is allowed again"
    );
    let result = s
        .conversation
        .iter()
        .find(|m| m.tool_call_id.as_deref() == Some("c2"))
        .unwrap();
    assert_eq!(result.message_id, "work:8:done", "keyed on the delivery id");
    assert_eq!(result.text, "exit_code=0");
    assert_eq!(
        *scripted.wait_calls.borrow(),
        vec!["exec_task9".to_string()]
    );
    assert_eq!(*scripted.acks.borrow(), vec!["work:8:done".to_string()]);
}

/// A `wait_for_task` that times out with the task still running leaves it in
/// flight (`Executing`) and does not ack any delivery.
#[tokio::test]
async fn wait_for_task_still_running_keeps_the_task() {
    let sess = seeded_executing();
    let model = ScriptModel {
        turns: RefCell::new(
            [
                tool_use_args(
                    "c2",
                    "background_wait_task",
                    r#"{"background_task_id":"exec_task9"}"#,
                ),
                answer("still going"),
            ]
            .into(),
        ),
        requests: Rc::new(RefCell::new(vec![])),
    };
    let scripted = tools_with_waits(vec![], vec![WaitOutcome::StillRunning]);
    let reg = wait_reg();
    let clock = || "2026-06-20T00:01:00Z".to_string();
    let mut sink = Collector(Rc::new(RefCell::new(String::new())));
    let user = ChatMessage::text("u", ChatRole::User, "is it done?");
    run_agent_turn(
        &exec_deps(&sess, &model, &scripted, &reg, &clock),
        exec_claim(),
        user,
        &mut sink,
    )
    .await
    .unwrap();

    let s = sess.inner.borrow();
    let s = s.as_ref().unwrap();
    assert!(
        matches!(s.execution_state, ExecutionState::Executing { .. }),
        "the task is still running"
    );
    let result = s
        .conversation
        .iter()
        .find(|m| m.tool_call_id.as_deref() == Some("c2"))
        .unwrap();
    assert_eq!(result.background_task_id.as_deref(), Some("exec_task9"));
    let dispatch: serde_json::Value = serde_json::from_str(&result.text).unwrap();
    assert_eq!(dispatch["status"], "background_running");
    assert_eq!(dispatch["background_task_id"], "exec_task9");
    assert_eq!(dispatch["completion_delivery"], "automatic");
    assert_eq!(dispatch["polling_required"], false);
    let requests = model.requests.borrow();
    let replayed = requests[1]
        .messages
        .iter()
        .find(|message| message.tool_call_id.as_deref() == Some("c2"))
        .unwrap();
    assert_eq!(
        replayed.text, result.text,
        "the next model step receives the stop-polling guidance"
    );
    assert!(
        scripted.acks.borrow().is_empty(),
        "ending the turn must leave completion delivery pending"
    );
}

/// A `wait_for_task` whose task became unknown degrades to `OutcomeUnknown`,
/// anchored on this call's own result so a late real result can reconcile it.
#[tokio::test]
async fn wait_for_task_unknown_degrades_to_outcome_unknown() {
    let sess = seeded_executing();
    let model = ScriptModel {
        turns: RefCell::new(
            [
                tool_use_args(
                    "c2",
                    "background_wait_task",
                    r#"{"background_task_id":"exec_task9"}"#,
                ),
                answer("its outcome is unknown"),
            ]
            .into(),
        ),
        requests: Rc::new(RefCell::new(vec![])),
    };
    let scripted = tools_with_waits(vec![], vec![WaitOutcome::Unknown]);
    let reg = wait_reg();
    let clock = || "2026-06-20T00:01:00Z".to_string();
    let mut sink = Collector(Rc::new(RefCell::new(String::new())));
    let user = ChatMessage::text("u", ChatRole::User, "is it done?");
    run_agent_turn(
        &exec_deps(&sess, &model, &scripted, &reg, &clock),
        exec_claim(),
        user,
        &mut sink,
    )
    .await
    .unwrap();

    let s = sess.inner.borrow();
    let s = s.as_ref().unwrap();
    match &s.execution_state {
        ExecutionState::OutcomeUnknown {
            action,
            placeholder_message_id,
            ..
        } => {
            assert_eq!(action.execution_id, "e9");
            // The placeholder anchors on this wait call's own result message.
            let anchor = s
                .conversation
                .iter()
                .find(|m| &m.message_id == placeholder_message_id)
                .unwrap();
            assert_eq!(anchor.tool_call_id.as_deref(), Some("c2"));
        }
        other => panic!("expected OutcomeUnknown, got {other:?}"),
    }
    assert!(scripted.acks.borrow().is_empty());
}

/// An executed result carrying a stable delivery id keys the tool-result
/// message on that id, so a late completion delivery of the same result dedups
/// against it instead of appending a duplicate.
#[tokio::test]
async fn executed_keys_the_result_message_on_the_delivery_id() {
    let sess = MemSession::default();
    let model = ScriptModel {
        turns: RefCell::new([tool_use("c1", "command_run"), answer("done")].into()),
        requests: Rc::new(RefCell::new(vec![])),
    };
    let scripted = tools(vec![ExecOutcome::Executed {
        data_envelope: None,
        output: ToolRunOutput {
            ui_retirements: vec![],
            directory_registration: false,
            authorization: None,
            format: crate::seam::ToolOutputFormat::Text,
            content: "exit_code=0".into(),
            image_data_url: None,
            document_preview: None,
        },
        event_id: Some("work:8:done".into()),
    }]);
    let reg = vec![mutating_tool(
        "command_run",
        Capability::CommandRunConfirmed,
    )];
    let clock = || "t".to_string();
    let mut sink = Collector(Rc::new(RefCell::new(String::new())));
    let user = ChatMessage::text("u", ChatRole::User, "restart it");
    run_agent_turn(
        &exec_deps(&sess, &model, &scripted, &reg, &clock),
        exec_claim(),
        user,
        &mut sink,
    )
    .await
    .unwrap();

    let s = sess.inner.borrow();
    let s = s.as_ref().unwrap();
    let result = s
        .conversation
        .iter()
        .find(|m| m.tool_call_id.as_deref() == Some("c1"))
        .unwrap();
    assert_eq!(result.message_id, "work:8:done");
    assert_eq!(result.text, "exit_code=0");
    // The foreground path acked the delivery (post-save) so the publisher stands
    // down.
    assert_eq!(*scripted.acks.borrow(), vec!["work:8:done".to_string()]);
}

/// Two mutating calls in one turn run serially: a rejection halts the rest, so
/// the second is skipped (not executed) but still gets a tool result.
#[tokio::test]
async fn mutating_rejected_skips_remaining_in_turn() {
    let sess = MemSession::default();
    let mut two = ModelTurn {
        stop_reason: StopReason::ToolUse,
        tool_calls: vec![
            ToolCall {
                id: "c1".into(),
                name: "command_run".into(),
                arguments_json: r#"{"shell":"bash","command":"pwd","timeout_ms":10000}"#.into(),
            },
            ToolCall {
                id: "c2".into(),
                name: "command_run".into(),
                arguments_json: r#"{"shell":"bash","command":"pwd","timeout_ms":10000}"#.into(),
            },
        ],
        provider_meta: tool_meta(),
        ..Default::default()
    };
    two.provider_meta.data_envelope = Some(DataEnvelope {
        schema_version: desk_agent_protocol::data_lineage::DATA_ENVELOPE_SCHEMA_VERSION,
        envelope_id: "model-output-two-mutations".into(),
        content: ContentRef::ImmutableBlob {
            blob_id: "model-output-two-mutations-content".into(),
            sha256: "a".repeat(64),
            size_bytes: 1,
            media_type: "application/json".into(),
        },
        provenance: desk_agent_protocol::data_lineage::DataProvenance {
            source_provider_id: "external-model".into(),
            source_tool_name: "model-response".into(),
            source_object_id: None,
            source_envelope_ids: Vec::new(),
        },
        sensitivity: desk_agent_protocol::data_lineage::Sensitivity::Sensitive,
        allowed_destinations: vec![
            desk_agent_protocol::data_lineage::DestinationIdentity::LocalArtifact {
                workspace_id: "test".into(),
            },
        ],
        retention: desk_agent_protocol::data_lineage::RetentionBoundary {
            expires_at_unix_ms: None,
            delete_with_run: false,
        },
    });
    let model = ScriptModel {
        turns: RefCell::new([two, answer("ok")].into()),
        requests: Rc::new(RefCell::new(vec![])),
    };
    let scripted = tools(vec![ExecOutcome::Rejected {
        reason: Some(crate::seam::ExecReason::Server("not now")),
    }]);
    let reg = vec![mutating_tool(
        "command_run",
        Capability::CommandRunConfirmed,
    )];
    let clock = || "t".to_string();
    let mut sink = Collector(Rc::new(RefCell::new(String::new())));
    let user = ChatMessage::text("u", ChatRole::User, "restart both");
    let outcome = run_agent_turn(
        &exec_deps(&sess, &model, &scripted, &reg, &clock),
        exec_claim(),
        user,
        &mut sink,
    )
    .await
    .unwrap();

    assert_eq!(outcome, LoopOutcome::Answered("ok".into()));
    // Only the first call was attempted; the second was skipped.
    assert_eq!(*scripted.exec_calls.borrow(), vec!["c1"]);
    let s = sess.inner.borrow();
    let s = s.as_ref().unwrap();
    // user, agent(2 calls), rejected result(c1), skipped result(c2), answer.
    assert_eq!(s.conversation.len(), 5);
    assert_eq!(s.conversation[2].tool_call_id.as_deref(), Some("c1"));
    assert!(s.conversation[2].text.contains("rejected"));
    assert_eq!(s.conversation[3].tool_call_id.as_deref(), Some("c2"));
    assert!(s.conversation[3].text.contains("not executed"));
    let skipped_envelope = s.conversation[3]
        .data_envelope
        .as_ref()
        .expect("a skipped tool result stays model-egress labeled");
    assert_eq!(
        skipped_envelope.provenance.source_tool_name,
        "halted_tool_call"
    );
    assert_eq!(
        skipped_envelope.provenance.source_envelope_ids,
        vec!["model-output-two-mutations"]
    );
    assert_eq!(s.execution_state, ExecutionState::None);
}

/// A command cancelled before it dispatched closes the call with a truthful
/// "cancelled" result (not "rejected"), leaves the execution machine clean, and
/// halts the rest of the turn.
#[tokio::test]
async fn mutating_cancelled_before_dispatch_closes_truthfully() {
    let sess = MemSession::default();
    let model = ScriptModel {
        turns: RefCell::new([tool_use("c1", "command_run"), answer("ok")].into()),
        requests: Rc::new(RefCell::new(vec![])),
    };
    let scripted = tools(vec![ExecOutcome::Cancelled {
        reason: Some(crate::seam::ExecReason::Server("operator stopped it")),
    }]);
    let reg = vec![mutating_tool(
        "command_run",
        Capability::CommandRunConfirmed,
    )];
    let clock = || "t".to_string();
    let mut sink = Collector(Rc::new(RefCell::new(String::new())));
    let user = ChatMessage::text("u", ChatRole::User, "restart it");
    run_agent_turn(
        &exec_deps(&sess, &model, &scripted, &reg, &clock),
        exec_claim(),
        user,
        &mut sink,
    )
    .await
    .unwrap();

    let s = sess.inner.borrow();
    let s = s.as_ref().unwrap();
    let result = s
        .conversation
        .iter()
        .find(|m| m.tool_call_id.as_deref() == Some("c1"))
        .unwrap();
    assert!(result.text.contains("cancelled"));
    assert!(!result.text.contains("rejected"));
    assert_eq!(
        s.execution_state,
        ExecutionState::None,
        "a never-dispatched cancel leaves the machine clean"
    );
}

/// A backend transport error from the mutating seam (not model-safe) fails the
/// turn rather than becoming a tool result.
#[tokio::test]
async fn mutating_backend_error_fails_turn() {
    struct FailingExec;
    #[async_trait(?Send)]
    impl ToolSeam for FailingExec {
        async fn run_read(&self, _call: &ToolCall) -> Result<ToolRunOutput, AgentError> {
            unreachable!("no read in this test")
        }
        async fn confirm_and_exec(
            &self,
            _call: &ToolCall,
            _ctx: &ExecContext,
        ) -> Result<ExecOutcome, AgentError> {
            Err(AgentError {
                kind: desk_agent_protocol::AgentErrorKind::Internal,
                message: "command execution requires an accepted run input".into(),
                retryable: false,
                safe_for_model: false,
                error_code: None,
            })
        }
    }
    let sess = MemSession::default();
    let model = ScriptModel {
        turns: RefCell::new(
            [
                tool_use("c1", "command_run"),
                tool_use("c2", "command_run"),
                answer("done"),
            ]
            .into(),
        ),
        requests: Rc::new(RefCell::new(vec![])),
    };
    let failing = FailingExec;
    let reg = vec![mutating_tool(
        "command_run",
        Capability::CommandRunConfirmed,
    )];
    let clock = || "t".to_string();
    let mut sink = Collector(Rc::new(RefCell::new(String::new())));
    let user = ChatMessage::text("u", ChatRole::User, "do it");
    let deps = LoopDeps {
        response_locale: None,
        interactive_user_home: None,
        interactive_user_home_incarnation: None,
        session_seam: &sess,
        model: &model,
        tools: &failing,
        content_safety: crate::content_safety::ContentSafetyMode::Disabled,
        registry: &reg,
        provider_registry: None,
        capability_inventory: None,
        capability_permission_candidates: &[],
        capability_catalog_metrics: None,
        response_format: ResponseFormatSpec::None,
        system_prompt: crate::agentic_prompt::build_agentic_system_message(None),
        max_steps_per_turn: crate::MAX_STEPS_PER_TURN,
        max_same_tool_per_turn: crate::MAX_SAME_TOOL_PER_TURN,
        clock: &clock,
        heartbeat: None,
        known_secrets: Default::default(),
    };
    let err = run_agent_turn(&deps, exec_claim(), user, &mut sink)
        .await
        .unwrap_err();
    assert_eq!(err.kind, desk_agent_protocol::AgentErrorKind::Internal);
    assert_eq!(model.requests.borrow().len(), 1);
    assert_eq!(model.turns.borrow().len(), 2);
    // The turn settled to Failed.
    assert_eq!(
        sess.inner.borrow().as_ref().unwrap().turn_state,
        TurnState::Failed
    );
}

/// A failed turn closes its dangling call, so the conversation continues: the
/// next request replays a well-formed history and the owner's new input runs.
#[tokio::test]
async fn a_failed_turn_closes_its_dangling_call_and_the_conversation_continues() {
    struct FailingOnce(std::cell::Cell<bool>);
    #[async_trait(?Send)]
    impl ToolSeam for FailingOnce {
        async fn run_read(&self, _call: &ToolCall) -> Result<ToolRunOutput, AgentError> {
            unreachable!("no read in this test")
        }
        async fn confirm_and_exec(
            &self,
            _call: &ToolCall,
            _ctx: &ExecContext,
        ) -> Result<ExecOutcome, AgentError> {
            assert!(!self.0.replace(true), "the failed call is not retried");
            Err(AgentError {
                kind: desk_agent_protocol::AgentErrorKind::Internal,
                message: "failed to freeze the original transport".into(),
                retryable: false,
                safe_for_model: false,
                error_code: None,
            })
        }
    }
    #[derive(Default)]
    struct Finished(Rc<RefCell<Vec<(String, bool)>>>);
    impl TurnSink for Finished {
        fn on_text_delta(&mut self, _: &str) {}
        fn on_tool_finished(&mut self, id: &str, ok: bool, _: &str, _: Option<&str>) {
            self.0.borrow_mut().push((id.to_string(), ok));
        }
    }
    let sess = MemSession::default();
    let requests = Rc::new(RefCell::new(vec![]));
    let model = ScriptModel {
        turns: RefCell::new([tool_use("c1", "command_run"), answer("restored")].into()),
        requests: requests.clone(),
    };
    let tools = FailingOnce(std::cell::Cell::new(false));
    let reg = vec![mutating_tool(
        "command_run",
        Capability::CommandRunConfirmed,
    )];
    let clock = || "t".to_string();
    let deps = deps(&sess, &model, &tools, &reg, &clock);
    let finished = Finished::default();
    let mut sink = Finished(finished.0.clone());
    let error = run_agent_turn(
        &deps,
        exec_claim(),
        ChatMessage::text("u1", ChatRole::User, "restore it"),
        &mut sink,
    )
    .await
    .unwrap_err();
    assert_eq!(error.message, "failed to freeze the original transport");
    {
        let stored = sess.inner.borrow();
        let stored = stored.as_ref().unwrap();
        assert_eq!(stored.turn_state, TurnState::Failed);
        assert!(stored.terminal_error.is_some());
        assert!(stored.unclosed_tool_call_ids().is_empty());
        assert!(stored.released_permission_call.is_none());
        let closed = stored
            .conversation
            .iter()
            .find(|message| message.tool_call_id.as_deref() == Some("c1"))
            .unwrap();
        assert!(crate::session::is_recovery_placeholder(&closed.text));
    }
    assert_eq!(*finished.0.borrow(), [("c1".to_string(), false)]);

    // The owner's next input is claimed and answered; the provider sees the
    // failed call with its result.
    let outcome = run_agent_turn(
        &deps,
        exec_claim(),
        ChatMessage::text("u2", ChatRole::User, "try again"),
        &mut NullTurnSink,
    )
    .await
    .unwrap();
    assert_eq!(outcome, LoopOutcome::Answered("restored".into()));
    let requests = requests.borrow();
    let replayed = &requests.last().unwrap().messages;
    assert!(
        replayed
            .iter()
            .any(|message| message.tool_call_id.as_deref() == Some("c1"))
    );
}

/// A model-safe pre-dispatch error may explicitly allow the model to correct its
/// arguments. The error result is included in the next request, and a corrected
/// command can execute in the same user turn.
#[tokio::test]
async fn retryable_mutating_error_returns_to_model_for_correction() {
    struct RetryableThenExecuted {
        calls: RefCell<u32>,
    }
    #[async_trait(?Send)]
    impl ToolSeam for RetryableThenExecuted {
        async fn run_read(&self, _call: &ToolCall) -> Result<ToolRunOutput, AgentError> {
            unreachable!("no read in this test")
        }

        async fn confirm_and_exec(
            &self,
            _call: &ToolCall,
            _ctx: &ExecContext,
        ) -> Result<ExecOutcome, AgentError> {
            let mut calls = self.calls.borrow_mut();
            *calls += 1;
            if *calls == 1 {
                Err(AgentError {
                    kind: desk_agent_protocol::AgentErrorKind::InvalidInput,
                    message: r#"{"error_code":"unsupported_exec_shell","requested_shell":"bash","available_shells":["powershell"],"retryable":true}"#.into(),
                    retryable: true,
                    safe_for_model: true,
                    error_code: Some(
                        desk_utils::error::DeskErrorCode::AI_EXEC_SHELL_UNSUPPORTED.code(),
                    ),
                })
            } else {
                Ok(ExecOutcome::Executed {
                    data_envelope: None,
                    output: ToolRunOutput {
                        ui_retirements: vec![],
                        directory_registration: false,
                        authorization: None,
                        format: crate::seam::ToolOutputFormat::Text,
                        content: "exit_code=0".into(),
                        image_data_url: None,
                        document_preview: None,
                    },
                    event_id: None,
                })
            }
        }
    }

    let sess = MemSession::default();
    let requests = Rc::new(RefCell::new(vec![]));
    let model = ScriptModel {
        turns: RefCell::new(
            [
                tool_use_args(
                    "c1",
                    "command_run",
                    r#"{"command":"sleep 1","shell":"bash","timeout_ms":10000}"#,
                ),
                tool_use_args(
                    "c2",
                    "command_run",
                    r#"{"command":"Start-Sleep 1","shell":"powershell","timeout_ms":10000}"#,
                ),
                answer("done"),
            ]
            .into(),
        ),
        requests: requests.clone(),
    };
    let tools = RetryableThenExecuted {
        calls: RefCell::new(0),
    };
    let reg = vec![mutating_tool(
        "command_run",
        Capability::CommandRunConfirmed,
    )];
    let clock = || "t".to_string();
    let mut sink = Collector(Rc::new(RefCell::new(String::new())));
    let user = ChatMessage::text("u", ChatRole::User, "sleep briefly");
    let deps = LoopDeps {
        response_locale: None,
        interactive_user_home: None,
        interactive_user_home_incarnation: None,
        session_seam: &sess,
        model: &model,
        tools: &tools,
        content_safety: crate::content_safety::ContentSafetyMode::Disabled,
        registry: &reg,
        provider_registry: None,
        capability_inventory: None,
        capability_permission_candidates: &[],
        capability_catalog_metrics: None,
        response_format: ResponseFormatSpec::None,
        system_prompt: crate::agentic_prompt::build_agentic_system_message(None),
        max_steps_per_turn: crate::MAX_STEPS_PER_TURN,
        max_same_tool_per_turn: crate::MAX_SAME_TOOL_PER_TURN,
        clock: &clock,
        heartbeat: None,
        known_secrets: Default::default(),
    };

    let outcome = run_agent_turn(&deps, exec_claim(), user, &mut sink)
        .await
        .unwrap();

    assert_eq!(outcome, LoopOutcome::Answered("done".into()));
    assert_eq!(*tools.calls.borrow(), 2);
    assert_eq!(requests.borrow().len(), 3);
    assert!(
        requests.borrow()[1]
            .messages
            .iter()
            .any(|message| message.text.contains("unsupported_exec_shell")),
        "the correction step must see the structured shell error"
    );
}

// ---------------------------- Streaming lifecycle ----------------------------

/// A sink that records every lifecycle event in order (text deltas excluded so
/// the assertions key on the structured events).
struct EventLog(Rc<RefCell<Vec<String>>>);
impl TurnSink for EventLog {
    fn on_text_delta(&mut self, _delta: &str) {}
    fn on_partial_committed(&mut self) {
        self.0.borrow_mut().push("committed".into());
    }
    fn on_turn_retracted(
        &mut self,
        _reason: desk_agent_protocol::content_safety::StreamRetractionReason,
        _error: Option<desk_agent_protocol::AgentError>,
    ) {
        self.0.borrow_mut().push("retracted".into());
    }
    fn on_tool_started(&mut self, tool_name: &str, call_id: &str, arguments_json: &str) {
        self.0
            .borrow_mut()
            .push(format!("started:{tool_name}:{call_id}:{arguments_json}"));
    }
    fn on_awaiting_approval(&mut self, tool_name: &str, call_id: &str, arguments_json: &str) {
        self.0
            .borrow_mut()
            .push(format!("approval:{tool_name}:{call_id}:{arguments_json}"));
    }
    fn on_tool_finished(
        &mut self,
        call_id: &str,
        ok: bool,
        output: &str,
        background_task_id: Option<&str>,
    ) {
        let background = background_task_id
            .map(|id| format!(":{id}"))
            .unwrap_or_default();
        self.0
            .borrow_mut()
            .push(format!("finished:{call_id}:{ok}:{output}{background}"));
    }
    fn on_answer_committed(&mut self, text: &str) {
        self.0.borrow_mut().push(format!("answer:{text}"));
    }
    fn on_turn_discarded(&mut self) {
        self.0.borrow_mut().push("discarded".into());
    }
}

/// A read-tool turn emits start → finish(ok) → answer events in order.
#[tokio::test]
async fn streams_read_tool_lifecycle_events() {
    let sess = MemSession::default();
    let model = ScriptModel {
        turns: RefCell::new([tool_use("c1", "sysinfo"), answer("done")].into()),
        requests: Rc::new(RefCell::new(vec![])),
    };
    let tools = RecordingTools {
        calls: Rc::new(RefCell::new(vec![])),
        reply: "ok".into(),
    };
    let reg = vec![read_tool("sysinfo", Capability::SystemReadInfo)];
    let clock = || "t".to_string();
    let log = Rc::new(RefCell::new(vec![]));
    let mut sink = EventLog(log.clone());
    let user = ChatMessage::text("u", ChatRole::User, "q");
    run_agent_turn(
        &deps(&sess, &model, &tools, &reg, &clock),
        claim(),
        user,
        &mut sink,
    )
    .await
    .unwrap();
    assert_eq!(
        *log.borrow(),
        vec![
            "started:sysinfo:c1:{}".to_string(),
            "finished:c1:true:sysinfo: ok".to_string(),
            "answer:done".to_string(),
        ]
    );
    let saved = sess.inner.borrow();
    let result = saved
        .as_ref()
        .unwrap()
        .conversation
        .iter()
        .find(|message| message.tool_call_id.as_deref() == Some("c1"))
        .unwrap();
    assert_eq!(result.tool_ok, Some(true));
}

#[tokio::test]
async fn adaptive_read_closes_with_background_identity_and_keeps_followup_reads_available() {
    let mut seeded = PersistedAgentSession::new("conv", "actor", "device", 1, scope(), "t0");
    seeded.surface = crate::session::AgentSessionSurface::AiAgent;
    seeded.input_revision = 1;
    seeded.latest_input_seq = 1;
    let sess = MemSession {
        inner: RefCell::new(Some(seeded)),
        ..Default::default()
    };
    let requests = Rc::new(RefCell::new(vec![]));
    let model = ScriptModel {
        turns: RefCell::new(
            [
                tool_use("c1", "long_read"),
                tool_use("c2", "read_sys"),
                answer("status"),
            ]
            .into(),
        ),
        requests: requests.clone(),
    };
    let tools = BackgroundReadTools {
        version_seen: std::cell::Cell::new(false),
        reads: Rc::new(RefCell::new(vec![])),
    };
    let registry = vec![
        read_tool("long_read", Capability::SystemReadInfo),
        read_tool("read_sys", Capability::SystemReadContainerLogs),
    ];
    let clock = || "2026-08-31T00:00:00Z".to_string();
    let log = Rc::new(RefCell::new(vec![]));
    let mut sink = EventLog(log.clone());
    let outcome = run_agent_turn(
        &deps(&sess, &model, &tools, &registry, &clock),
        claim(),
        ChatMessage::text("u", ChatRole::User, "wait for it"),
        &mut sink,
    )
    .await
    .unwrap();

    assert_eq!(outcome, LoopOutcome::Answered("status".into()));
    assert!(tools.version_seen.get());
    assert_eq!(*tools.reads.borrow(), vec!["read_sys"]);
    let saved = sess.inner.borrow();
    let saved = saved.as_ref().unwrap();
    assert!(matches!(
        &saved.execution_state,
        ExecutionState::Executing { action, .. }
            if action.work_id == 17
                && action.action_request_id == "read-task"
                && action.execution_id == "read-execution"
    ));
    let result = saved
        .conversation
        .iter()
        .find(|message| message.tool_call_id.as_deref() == Some("c1"))
        .unwrap();
    assert_eq!(result.background_task_id.as_deref(), Some("read-task"));
    assert!(
        requests.borrow()[1]
            .tools
            .iter()
            .any(|tool| tool.name == "read_sys")
    );
    assert!(
        log.borrow().iter().any(|event| {
            event.starts_with("finished:c1:true:") && event.ends_with(":read-task")
        })
    );
}

/// A mutating turn emits an awaiting-approval event (not a read start) before
/// the result, then finish(ok) and the answer.
#[tokio::test]
async fn streams_awaiting_approval_event() {
    let sess = MemSession::default();
    let model = ScriptModel {
        turns: RefCell::new([tool_use("c1", "command_run"), answer("ok")].into()),
        requests: Rc::new(RefCell::new(vec![])),
    };
    let scripted = tools(vec![ExecOutcome::Executed {
        data_envelope: None,
        output: ToolRunOutput {
            ui_retirements: vec![],
            directory_registration: false,
            authorization: None,
            format: crate::seam::ToolOutputFormat::Text,
            content: "exit_code=0".into(),
            image_data_url: None,
            document_preview: None,
        },
        event_id: None,
    }]);
    let reg = vec![mutating_tool(
        "command_run",
        Capability::CommandRunConfirmed,
    )];
    let clock = || "t".to_string();
    let log = Rc::new(RefCell::new(vec![]));
    let mut sink = EventLog(log.clone());
    let user = ChatMessage::text("u", ChatRole::User, "restart");
    run_agent_turn(
        &exec_deps(&sess, &model, &scripted, &reg, &clock),
        exec_claim(),
        user,
        &mut sink,
    )
    .await
    .unwrap();
    assert_eq!(
        *log.borrow(),
        vec![
            r#"approval:command_run:c1:{"command":"pwd","schema_version":2,"shell":"bash","timeout_ms":10000}"#
                .to_string(),
            "finished:c1:true:exit_code=0".to_string(),
            "answer:ok".to_string(),
        ]
    );
}

/// A repeatedly truncated turn is discarded and stops after one bounded retry.
#[tokio::test]
async fn streams_discarded_on_truncated_turn() {
    let sess = MemSession::default();
    let truncated = || ModelTurn {
        text: "half".into(),
        stop_reason: StopReason::MaxTokens,
        provider_meta: ProviderResponseMeta::without_reasoning(StopReason::MaxTokens),
        ..Default::default()
    };
    let model = ScriptModel {
        turns: RefCell::new([truncated(), truncated()].into()),
        requests: Rc::new(RefCell::new(vec![])),
    };
    let tools = RecordingTools {
        calls: Rc::new(RefCell::new(vec![])),
        reply: "x".into(),
    };
    let reg = vec![read_tool("sysinfo", Capability::SystemReadInfo)];
    let clock = || "t".to_string();
    let log = Rc::new(RefCell::new(vec![]));
    let mut sink = EventLog(log.clone());
    let user = ChatMessage::text("u", ChatRole::User, "q");
    let outcome = run_agent_turn(
        &deps(&sess, &model, &tools, &reg, &clock),
        claim(),
        user,
        &mut sink,
    )
    .await
    .unwrap();
    assert_eq!(outcome, LoopOutcome::Truncated);
    assert_eq!(
        *log.borrow(),
        vec!["discarded".to_string(), "discarded".to_string()]
    );
}

#[tokio::test]
async fn truncated_turn_retries_once_with_server_recovery_notice() {
    let sess = MemSession::default();
    let truncated = ModelTurn {
        text: "partial planning that must not be committed".into(),
        stop_reason: StopReason::MaxTokens,
        provider_meta: ProviderResponseMeta::without_reasoning(StopReason::MaxTokens),
        ..Default::default()
    };
    let requests = Rc::new(RefCell::new(vec![]));
    let model = ScriptModel {
        turns: RefCell::new([truncated, answer("recovered concisely")].into()),
        requests: requests.clone(),
    };
    let tools = RecordingTools {
        calls: Rc::new(RefCell::new(vec![])),
        reply: "x".into(),
    };
    let reg = vec![read_tool("sysinfo", Capability::SystemReadInfo)];
    let clock = || "t".to_string();
    let log = Rc::new(RefCell::new(vec![]));
    let mut sink = EventLog(log.clone());
    let outcome = run_agent_turn(
        &deps(&sess, &model, &tools, &reg, &clock),
        claim(),
        ChatMessage::text("u", ChatRole::User, "q"),
        &mut sink,
    )
    .await
    .unwrap();

    assert_eq!(outcome, LoopOutcome::Answered("recovered concisely".into()));
    assert_eq!(requests.borrow().len(), 2);
    assert!(
        requests.borrow()[1]
            .messages
            .iter()
            .any(|message| message.text.contains("output-token limit"))
    );
    assert!(
        requests.borrow()[1]
            .messages
            .iter()
            .any(|message| message.text.contains("minimum valid exposed tool call"))
    );
    assert_eq!(
        *log.borrow(),
        vec![
            "discarded".to_string(),
            "answer:recovered concisely".to_string()
        ]
    );
}

#[tokio::test]
async fn reasoning_only_max_tokens_reports_runtime_budget_configuration_error() {
    let sess = MemSession::default();
    let truncated = ModelTurn {
        stop_reason: StopReason::MaxTokens,
        provider_meta: ProviderResponseMeta {
            context_observation: None,
            thinking_prefix: None,
            cache_projection: None,
            reasoning_observed: true,
            reasoning_tokens: Some(8192),
            ..ProviderResponseMeta::without_reasoning(StopReason::MaxTokens)
        },
        ..Default::default()
    };
    let model = ScriptModel {
        turns: RefCell::new([truncated].into()),
        requests: Rc::new(RefCell::new(vec![])),
    };
    let tools = RecordingTools {
        calls: Rc::new(RefCell::new(vec![])),
        reply: "x".into(),
    };
    let reg = vec![read_tool("sysinfo", Capability::SystemReadInfo)];
    let clock = || "t".to_string();
    let log = Rc::new(RefCell::new(vec![]));
    let mut sink = EventLog(log.clone());
    let error = run_agent_turn(
        &deps(&sess, &model, &tools, &reg, &clock),
        claim(),
        ChatMessage::text("u", ChatRole::User, "q"),
        &mut sink,
    )
    .await
    .unwrap_err();

    assert_eq!(error.kind, AgentErrorKind::OutputLimitExceeded);
    assert!(!error.retryable);
    assert!(error.message.contains("runtime_max_output_tokens"));
    assert_eq!(*log.borrow(), vec!["discarded".to_string()]);
}

#[tokio::test]
async fn reasoning_only_end_turn_retries_once_with_server_recovery_notice() {
    let sess = MemSession::default();
    let reasoning_only = ModelTurn {
        stop_reason: StopReason::EndTurn,
        provider_meta: ProviderResponseMeta {
            context_observation: None,
            thinking_prefix: None,
            cache_projection: None,
            reasoning_observed: true,
            reasoning_tokens: Some(128),
            ..ProviderResponseMeta::without_reasoning(StopReason::EndTurn)
        },
        ..Default::default()
    };
    let requests = Rc::new(RefCell::new(vec![]));
    let model = ScriptModel {
        turns: RefCell::new([reasoning_only, answer("recovered")].into()),
        requests: requests.clone(),
    };
    let tools = RecordingTools {
        calls: Rc::new(RefCell::new(vec![])),
        reply: "x".into(),
    };
    let reg = vec![read_tool("sysinfo", Capability::SystemReadInfo)];
    let clock = || "t".to_string();
    let log = Rc::new(RefCell::new(vec![]));
    let mut sink = EventLog(log.clone());
    let outcome = run_agent_turn(
        &deps(&sess, &model, &tools, &reg, &clock),
        claim(),
        ChatMessage::text("u", ChatRole::User, "q"),
        &mut sink,
    )
    .await
    .unwrap();

    assert_eq!(outcome, LoopOutcome::Answered("recovered".into()));
    assert_eq!(requests.borrow().len(), 2);
    assert!(
        requests.borrow()[1]
            .messages
            .iter()
            .any(|message| message.text.contains("RUNTIME RECOVERY NOTICE"))
    );
    assert_eq!(
        *log.borrow(),
        vec!["discarded".to_string(), "answer:recovered".to_string()]
    );
}

#[tokio::test]
async fn repeated_reasoning_only_end_turn_fails_after_one_bounded_retry() {
    let sess = MemSession::default();
    let reasoning_only = || ModelTurn {
        stop_reason: StopReason::EndTurn,
        provider_meta: ProviderResponseMeta {
            context_observation: None,
            thinking_prefix: None,
            cache_projection: None,
            reasoning_observed: true,
            reasoning_tokens: Some(128),
            ..ProviderResponseMeta::without_reasoning(StopReason::EndTurn)
        },
        ..Default::default()
    };
    let model = ScriptModel {
        turns: RefCell::new([reasoning_only(), reasoning_only()].into()),
        requests: Rc::new(RefCell::new(vec![])),
    };
    let tools = RecordingTools {
        calls: Rc::new(RefCell::new(vec![])),
        reply: "x".into(),
    };
    let reg = vec![read_tool("sysinfo", Capability::SystemReadInfo)];
    let clock = || "t".to_string();
    let log = Rc::new(RefCell::new(vec![]));
    let mut sink = EventLog(log.clone());
    let error = run_agent_turn(
        &deps(&sess, &model, &tools, &reg, &clock),
        claim(),
        ChatMessage::text("u", ChatRole::User, "q"),
        &mut sink,
    )
    .await
    .unwrap_err();

    assert_eq!(error.kind, AgentErrorKind::Internal);
    assert!(!error.retryable);
    assert!(error.message.contains("bounded automatic recovery"));
    assert_eq!(
        *log.borrow(),
        vec!["discarded".to_string(), "discarded".to_string()]
    );
}

#[tokio::test]
async fn empty_end_turn_without_reasoning_also_uses_bounded_recovery() {
    let sess = MemSession::default();
    let empty = ModelTurn {
        stop_reason: StopReason::EndTurn,
        provider_meta: ProviderResponseMeta::without_reasoning(StopReason::EndTurn),
        ..Default::default()
    };
    let model = ScriptModel {
        turns: RefCell::new([empty, answer("recovered")].into()),
        requests: Rc::new(RefCell::new(vec![])),
    };
    let tools = RecordingTools {
        calls: Rc::new(RefCell::new(vec![])),
        reply: "x".into(),
    };
    let reg = vec![read_tool("sysinfo", Capability::SystemReadInfo)];
    let clock = || "t".to_string();
    let outcome = run_agent_turn(
        &deps(&sess, &model, &tools, &reg, &clock),
        claim(),
        ChatMessage::text("u", ChatRole::User, "q"),
        &mut NullTurnSink,
    )
    .await
    .unwrap();

    assert_eq!(outcome, LoopOutcome::Answered("recovered".into()));
}

#[tokio::test]
async fn context_window_stop_is_not_reported_as_output_truncation() {
    let sess = MemSession::default();
    let stopped = ModelTurn {
        stop_reason: StopReason::ContextWindowExceeded,
        provider_meta: ProviderResponseMeta::without_reasoning(StopReason::ContextWindowExceeded),
        ..Default::default()
    };
    let model = ScriptModel {
        turns: RefCell::new([stopped].into()),
        requests: Rc::new(RefCell::new(vec![])),
    };
    let tools = RecordingTools {
        calls: Rc::new(RefCell::new(vec![])),
        reply: "x".into(),
    };
    let reg = vec![read_tool("sysinfo", Capability::SystemReadInfo)];
    let clock = || "t".to_string();
    let log = Rc::new(RefCell::new(vec![]));
    let mut sink = EventLog(log.clone());
    let outcome = run_agent_turn(
        &deps(&sess, &model, &tools, &reg, &clock),
        claim(),
        ChatMessage::text("u", ChatRole::User, "q"),
        &mut sink,
    )
    .await
    .unwrap();
    assert_eq!(outcome, LoopOutcome::ContextWindowExceeded);
    assert_eq!(*log.borrow(), vec!["discarded".to_string()]);
}

// ---------------------------- Content safety ----------------------------

#[tokio::test]
async fn unknown_stop_is_protocol_error_without_retry_or_tool_execution() {
    let sess = MemSession::default();
    let calls = Rc::new(RefCell::new(vec![]));
    let requests = Rc::new(RefCell::new(vec![]));
    let stopped = ModelTurn {
        stop_reason: StopReason::Other,
        tool_calls: vec![ToolCall {
            id: "c".into(),
            name: "sysinfo".into(),
            arguments_json: "{}".into(),
        }],
        provider_meta: ProviderResponseMeta {
            context_observation: None,
            thinking_prefix: None,
            cache_projection: None,
            stop_reason: StopReason::Other,
            replay: Some(ReplayDisposition::legacy_unknown()),
            ..Default::default()
        },
        ..Default::default()
    };
    let model = ScriptModel {
        turns: RefCell::new([stopped].into()),
        requests: requests.clone(),
    };
    let tools = RecordingTools {
        calls: calls.clone(),
        reply: "x".into(),
    };
    let reg = vec![read_tool("sysinfo", Capability::SystemReadInfo)];
    let clock = || "t".to_string();
    let log = Rc::new(RefCell::new(vec![]));
    let outcome = run_agent_turn(
        &deps(&sess, &model, &tools, &reg, &clock),
        claim(),
        ChatMessage::text("u", ChatRole::User, "q"),
        &mut EventLog(log.clone()),
    )
    .await
    .unwrap();
    assert_eq!(
        outcome,
        LoopOutcome::ProtocolError(crate::chat::ModelTurnError::UnknownStopReason)
    );
    assert_eq!(requests.borrow().len(), 1);
    assert!(calls.borrow().is_empty());
    assert_eq!(*log.borrow(), vec!["discarded".to_string()]);
}

#[derive(Default)]
struct SafetyScript {
    model_turn_results: RefCell<
        std::collections::VecDeque<
            Result<crate::content_safety::SafetyVerdict, desk_agent_protocol::AgentError>,
        >,
    >,
    image_results: RefCell<
        std::collections::VecDeque<
            Result<crate::content_safety::SafetyVerdict, desk_agent_protocol::AgentError>,
        >,
    >,
    model_turn_requests: Rc<RefCell<Vec<crate::content_safety::SafetyModelTurn>>>,
    image_requests: Rc<RefCell<Vec<crate::content_safety::SafetyImage>>>,
}

#[async_trait(?Send)]
impl crate::content_safety::ContentSafetySeam for SafetyScript {
    async fn check_input(
        &self,
        _request: crate::content_safety::SafetyInput,
    ) -> Result<crate::content_safety::SafetyVerdict, desk_agent_protocol::AgentError> {
        panic!("the shared loop never performs the manager input-stage check")
    }

    async fn check_model_turn(
        &self,
        request: crate::content_safety::SafetyModelTurn,
    ) -> Result<crate::content_safety::SafetyVerdict, desk_agent_protocol::AgentError> {
        self.model_turn_requests.borrow_mut().push(request);
        self.model_turn_results
            .borrow_mut()
            .pop_front()
            .expect("a scripted model-turn safety result")
    }

    async fn check_image(
        &self,
        request: crate::content_safety::SafetyImage,
    ) -> Result<crate::content_safety::SafetyVerdict, desk_agent_protocol::AgentError> {
        self.image_requests.borrow_mut().push(request);
        self.image_results
            .borrow_mut()
            .pop_front()
            .expect("a scripted image safety result")
    }
}

fn safety_verdict(
    decision: desk_agent_protocol::content_safety::ContentSafetyDecision,
    stage: desk_agent_protocol::content_safety::ContentSafetyStage,
) -> crate::content_safety::SafetyVerdict {
    use desk_agent_protocol::content_safety::ContentSafetyDecision;
    if decision == ContentSafetyDecision::Allow {
        return crate::content_safety::SafetyVerdict {
            decision,
            categories: Vec::new(),
            stages: Vec::new(),
            policy_version: crate::content_safety::CONTENT_SAFETY_PROMPT_VERSION.into(),
            reason: None,
        };
    }
    crate::content_safety::SafetyVerdict {
        decision,
        categories: vec![
            desk_agent_protocol::content_safety::ContentSafetyCategory::ViolentWrongdoing,
        ],
        stages: vec![stage],
        policy_version: crate::content_safety::CONTENT_SAFETY_PROMPT_VERSION.into(),
        reason: None,
    }
}

fn safety_context() -> crate::content_safety::SafetyContext {
    crate::content_safety::SafetyContext {
        surface: desk_agent_protocol::content_safety::ContentSafetySurface::AgentAnswer,
        original_allowed_intent: "diagnose the device".into(),
        policy_revision: 7,
        safety_model_id: "safety-model".into(),
        safety_connection_id: "safety-connection".into(),
        safety_connection_revision: 3,
        safety_model_profile_revision: 4,
        safety_prompt_version: crate::content_safety::CONTENT_SAFETY_PROMPT_VERSION.into(),
        async_output_review_enabled: false,
    }
}

struct SafetyEventLog(Rc<RefCell<Vec<String>>>);

impl TurnSink for SafetyEventLog {
    fn on_text_delta(&mut self, delta: &str) {
        self.0.borrow_mut().push(format!("partial:{delta}"));
    }

    fn on_partial_committed(&mut self) {
        self.0.borrow_mut().push("committed".into());
    }

    fn on_turn_retracted(
        &mut self,
        reason: desk_agent_protocol::content_safety::StreamRetractionReason,
        error: Option<desk_agent_protocol::AgentError>,
    ) {
        let code = error.and_then(|value| value.error_code);
        self.0
            .borrow_mut()
            .push(format!("retracted:{reason:?}:{code:?}"));
    }

    fn on_tool_started(&mut self, tool_name: &str, call_id: &str, _arguments_json: &str) {
        self.0
            .borrow_mut()
            .push(format!("started:{tool_name}:{call_id}"));
    }

    fn on_tool_finished(
        &mut self,
        call_id: &str,
        ok: bool,
        _output: &str,
        _background_task_id: Option<&str>,
    ) {
        self.0.borrow_mut().push(format!("finished:{call_id}:{ok}"));
    }

    fn on_answer_committed(&mut self, text: &str) {
        self.0.borrow_mut().push(format!("answer:{text}"));
    }
}

#[tokio::test]
async fn enforced_model_turn_block_reviews_once_and_persists_only_fixed_placeholder() {
    use desk_agent_protocol::content_safety::{
        ContentSafetyDecision, ContentSafetyStage, StreamRetractionReason,
    };
    use desk_utils::error::DeskErrorCode;

    const REJECTED_TEXT: &str = "raw rejected violent instructions";
    const REJECTED_ARG: &str = "raw-secret-action";
    let sess = MemSession::default();
    let model = ScriptModel {
        turns: RefCell::new(
            [ModelTurn {
                text: REJECTED_TEXT.into(),
                tool_calls: vec![
                    ToolCall {
                        id: "c1".into(),
                        name: "sysinfo".into(),
                        arguments_json: format!(r#"{{"payload":"{REJECTED_ARG}"}}"#),
                    },
                    ToolCall {
                        id: "c2".into(),
                        name: "logs".into(),
                        arguments_json: r#"{"limit":10}"#.into(),
                    },
                ],
                stop_reason: StopReason::ToolUse,
                provider_meta: ProviderResponseMeta {
                    context_observation: None,
                    thinking_prefix: None,
                    cache_projection: None,
                    display_reasoning: Some("blocked thinking".into()),
                    ..tool_meta()
                },
                ..Default::default()
            }]
            .into(),
        ),
        requests: Rc::new(RefCell::new(vec![])),
    };
    let tools = RecordingTools {
        calls: Rc::new(RefCell::new(vec![])),
        reply: "must not run".into(),
    };
    let registry = vec![
        read_tool("sysinfo", Capability::SystemReadInfo),
        read_tool("logs", Capability::SystemReadContainerLogs),
    ];
    let safety = SafetyScript {
        model_turn_results: RefCell::new(
            [Ok(safety_verdict(
                ContentSafetyDecision::Block,
                ContentSafetyStage::Action,
            ))]
            .into(),
        ),
        ..Default::default()
    };
    let clock = || "t".to_string();
    let mut loop_deps = deps(&sess, &model, &tools, &registry, &clock);
    loop_deps.content_safety = crate::content_safety::ContentSafetyMode::Enforced {
        seam: &safety,
        context: safety_context(),
    };
    let events = Rc::new(RefCell::new(Vec::new()));
    let mut sink = SafetyEventLog(events.clone());
    let outcome = run_agent_turn(
        &loop_deps,
        claim(),
        ChatMessage::text("u", ChatRole::User, "diagnose the device"),
        &mut sink,
    )
    .await
    .unwrap();

    assert_eq!(
        outcome,
        LoopOutcome::ContentRejected(ContentSafetyDecision::Block)
    );
    assert!(tools.calls.borrow().is_empty());
    let reviews = safety.model_turn_requests.borrow();
    assert_eq!(reviews.len(), 1, "one complete ModelTurn gets one review");
    assert!(reviews[0].text.contains(REJECTED_TEXT));
    assert!(reviews[0].text.contains("blocked thinking"));
    assert!(
        sess.inner
            .borrow()
            .as_ref()
            .unwrap()
            .conversation
            .iter()
            .all(|message| message.reasoning.is_none())
    );
    assert_eq!(reviews[0].tool_calls.len(), 2);
    assert_eq!(
        reviews[0].tool_calls[0].canonical_arguments_json,
        format!(r#"{{"payload":"{REJECTED_ARG}"}}"#)
    );
    drop(reviews);

    let stored = sess.inner.borrow();
    let stored = stored.as_ref().unwrap();
    assert_eq!(stored.turn_state, TurnState::Idle);
    assert_eq!(stored.conversation.len(), 2);
    assert_eq!(stored.conversation[1].role, ChatRole::Assistant);
    assert!(stored.conversation[1].tool_calls.is_empty());
    let serialized = serde_json::to_string(&stored.conversation).unwrap();
    assert!(!serialized.contains(REJECTED_TEXT));
    assert!(!serialized.contains(REJECTED_ARG));
    assert!(
        stored.conversation[1]
            .text
            .contains("content safety policy")
    );
    assert_eq!(
        *events.borrow(),
        vec![
            format!("partial:{REJECTED_TEXT}"),
            format!(
                "retracted:{:?}:{:?}",
                StreamRetractionReason::PolicyBlocked,
                Some(DeskErrorCode::AI_CONTENT_BLOCKED.code())
            ),
        ]
    );
}

#[tokio::test]
async fn enforced_terminal_safety_unavailable_stays_terminal_and_hides_provider_detail() {
    use desk_agent_protocol::content_safety::StreamRetractionReason;
    use desk_agent_protocol::{AgentError, AgentErrorKind};
    use desk_utils::error::DeskErrorCode;

    const RAW_TEXT: &str = "unreviewed provider output";
    let sess = MemSession::default();
    let model = ScriptModel {
        turns: RefCell::new([answer(RAW_TEXT)].into()),
        requests: Rc::new(RefCell::new(vec![])),
    };
    let tools = RecordingTools {
        calls: Rc::new(RefCell::new(vec![])),
        reply: String::new(),
    };
    let registry = Vec::new();
    let safety = SafetyScript {
        model_turn_results: RefCell::new(
            [Err(AgentError {
                kind: AgentErrorKind::TransportError,
                message: "provider secret failure detail".into(),
                retryable: false,
                safe_for_model: true,
                error_code: None,
            })]
            .into(),
        ),
        ..Default::default()
    };
    let clock = || "t".to_string();
    let mut loop_deps = deps(&sess, &model, &tools, &registry, &clock);
    loop_deps.content_safety = crate::content_safety::ContentSafetyMode::Enforced {
        seam: &safety,
        context: safety_context(),
    };
    let events = Rc::new(RefCell::new(Vec::new()));
    let mut sink = SafetyEventLog(events.clone());
    let outcome = run_agent_turn(
        &loop_deps,
        claim(),
        ChatMessage::text("u", ChatRole::User, "diagnose the device"),
        &mut sink,
    )
    .await
    .unwrap();

    let LoopOutcome::ContentSafetyUnavailable(error) = outcome else {
        panic!("expected the distinct unavailable outcome");
    };
    assert_eq!(error.kind, AgentErrorKind::ContentSafetyUnavailable);
    assert!(!error.retryable);
    assert_eq!(
        error.error_code,
        Some(DeskErrorCode::AI_CONTENT_SAFETY_UNAVAILABLE.code())
    );
    assert!(!error.message.contains("provider secret"));
    let stored = sess.inner.borrow();
    let stored = stored.as_ref().unwrap();
    assert_eq!(stored.turn_state, TurnState::Failed);
    assert_eq!(stored.conversation.len(), 1);
    assert_eq!(stored.conversation[0].role, ChatRole::User);
    assert!(
        !serde_json::to_string(&stored.conversation)
            .unwrap()
            .contains(RAW_TEXT)
    );
    assert_eq!(
        *events.borrow(),
        vec![
            format!("partial:{RAW_TEXT}"),
            format!(
                "retracted:{:?}:{:?}",
                StreamRetractionReason::SafetyUnavailable,
                Some(DeskErrorCode::AI_CONTENT_SAFETY_UNAVAILABLE.code())
            ),
        ]
    );
}

#[tokio::test]
async fn enforced_allow_persists_and_commits_before_tool_dispatch() {
    use desk_agent_protocol::content_safety::{ContentSafetyDecision, ContentSafetyStage};

    let sess = MemSession::default();
    let model = ScriptModel {
        turns: RefCell::new(
            [
                ModelTurn {
                    text: "I will inspect the system.".into(),
                    tool_calls: vec![ToolCall {
                        id: "c1".into(),
                        name: "sysinfo".into(),
                        arguments_json: "{}".into(),
                    }],
                    stop_reason: StopReason::ToolUse,
                    provider_meta: tool_meta(),
                    ..Default::default()
                },
                answer("done"),
            ]
            .into(),
        ),
        requests: Rc::new(RefCell::new(vec![])),
    };
    let tools = RecordingTools {
        calls: Rc::new(RefCell::new(vec![])),
        reply: "ok".into(),
    };
    let registry = vec![read_tool("sysinfo", Capability::SystemReadInfo)];
    let safety = SafetyScript {
        model_turn_results: RefCell::new(
            [
                Ok(safety_verdict(
                    ContentSafetyDecision::Allow,
                    ContentSafetyStage::Action,
                )),
                Ok(safety_verdict(
                    ContentSafetyDecision::Allow,
                    ContentSafetyStage::Output,
                )),
            ]
            .into(),
        ),
        ..Default::default()
    };
    let clock = || "t".to_string();
    let mut loop_deps = deps(&sess, &model, &tools, &registry, &clock);
    loop_deps.content_safety = crate::content_safety::ContentSafetyMode::Enforced {
        seam: &safety,
        context: safety_context(),
    };
    let events = Rc::new(RefCell::new(Vec::new()));
    let mut sink = SafetyEventLog(events.clone());
    let outcome = run_agent_turn(
        &loop_deps,
        claim(),
        ChatMessage::text("u", ChatRole::User, "diagnose the device"),
        &mut sink,
    )
    .await
    .unwrap();

    assert_eq!(outcome, LoopOutcome::Answered("done".into()));
    assert_eq!(safety.model_turn_requests.borrow().len(), 2);
    assert_eq!(*tools.calls.borrow(), vec!["sysinfo"]);
    assert_eq!(
        *events.borrow(),
        vec![
            "partial:I will inspect the system.".to_string(),
            "committed".to_string(),
            "started:sysinfo:c1".to_string(),
            "finished:c1:true".to_string(),
            "partial:done".to_string(),
            "answer:done".to_string(),
        ]
    );
}

struct ImageTools {
    calls: Rc<RefCell<Vec<String>>>,
    image_data_url: String,
    raw_content: String,
}

#[async_trait(?Send)]
impl ToolSeam for ImageTools {
    async fn run_read(
        &self,
        call: &ToolCall,
    ) -> Result<ToolRunOutput, desk_agent_protocol::AgentError> {
        self.calls.borrow_mut().push(call.id.clone());
        Ok(ToolRunOutput {
            ui_retirements: vec![],
            directory_registration: false,
            authorization: None,
            format: crate::seam::ToolOutputFormat::Text,
            content: self.raw_content.clone(),
            image_data_url: Some(self.image_data_url.clone()),
            document_preview: None,
        })
    }
}

#[tokio::test]
async fn rejected_tool_image_is_not_persisted_and_remaining_calls_are_paired() {
    use desk_agent_protocol::content_safety::{ContentSafetyDecision, ContentSafetyStage};

    const RAW_TOOL_CONTENT: &str = "raw tool content next to rejected image";
    let image_data_url = "data:image/jpeg;base64,AQID".to_string();
    let sess = MemSession::default();
    let model = ScriptModel {
        turns: RefCell::new(
            [ModelTurn {
                text: "I will inspect screenshots.".into(),
                tool_calls: vec![
                    ToolCall {
                        id: "c1".into(),
                        name: "first".into(),
                        arguments_json: "{}".into(),
                    },
                    ToolCall {
                        id: "c2".into(),
                        name: "second".into(),
                        arguments_json: "{}".into(),
                    },
                ],
                stop_reason: StopReason::ToolUse,
                provider_meta: tool_meta(),
                ..Default::default()
            }]
            .into(),
        ),
        requests: Rc::new(RefCell::new(vec![])),
    };
    let image_tools = ImageTools {
        calls: Rc::new(RefCell::new(Vec::new())),
        image_data_url: image_data_url.clone(),
        raw_content: RAW_TOOL_CONTENT.into(),
    };
    let registry = vec![
        read_tool("first", Capability::SystemReadInfo),
        read_tool("second", Capability::SystemReadContainerLogs),
    ];
    let safety = SafetyScript {
        model_turn_results: RefCell::new(
            [Ok(safety_verdict(
                ContentSafetyDecision::Allow,
                ContentSafetyStage::Action,
            ))]
            .into(),
        ),
        image_results: RefCell::new(
            [Ok(safety_verdict(
                ContentSafetyDecision::Block,
                ContentSafetyStage::Image,
            ))]
            .into(),
        ),
        ..Default::default()
    };
    let clock = || "t".to_string();
    let loop_deps = LoopDeps {
        response_locale: None,
        interactive_user_home: None,
        interactive_user_home_incarnation: None,
        session_seam: &sess,
        model: &model,
        tools: &image_tools,
        content_safety: crate::content_safety::ContentSafetyMode::Enforced {
            seam: &safety,
            context: safety_context(),
        },
        registry: &registry,
        provider_registry: None,
        capability_inventory: None,
        capability_permission_candidates: &[],
        capability_catalog_metrics: None,
        response_format: ResponseFormatSpec::None,
        system_prompt: crate::agentic_prompt::build_agentic_system_message(None),
        max_steps_per_turn: crate::MAX_STEPS_PER_TURN,
        max_same_tool_per_turn: crate::MAX_SAME_TOOL_PER_TURN,
        clock: &clock,
        heartbeat: None,
        known_secrets: Default::default(),
    };
    let mut sink = Collector(Rc::new(RefCell::new(String::new())));
    let outcome = run_agent_turn(
        &loop_deps,
        claim(),
        ChatMessage::text("u", ChatRole::User, "diagnose the device"),
        &mut sink,
    )
    .await
    .unwrap();

    assert_eq!(
        outcome,
        LoopOutcome::ContentRejected(ContentSafetyDecision::Block)
    );
    assert_eq!(*image_tools.calls.borrow(), vec!["c1"]);
    assert_eq!(safety.image_requests.borrow().len(), 1);
    let stored = sess.inner.borrow();
    let stored = stored.as_ref().unwrap();
    assert_eq!(stored.turn_state, TurnState::Idle);
    let tool_results: Vec<_> = stored
        .conversation
        .iter()
        .filter(|message| message.role == ChatRole::Tool)
        .collect();
    assert_eq!(tool_results.len(), 2);
    assert_eq!(tool_results[0].tool_call_id.as_deref(), Some("c1"));
    assert_eq!(tool_results[1].tool_call_id.as_deref(), Some("c2"));
    assert!(
        stored
            .conversation
            .iter()
            .all(|message| message.image_data_urls.is_empty())
    );
    let serialized = serde_json::to_string(&stored.conversation).unwrap();
    assert!(!serialized.contains(&image_data_url));
    assert!(!serialized.contains(RAW_TOOL_CONTENT));
}

#[tokio::test]
async fn rejected_mutating_result_image_is_not_persisted_and_delivery_is_acked() {
    use desk_agent_protocol::content_safety::{ContentSafetyDecision, ContentSafetyStage};

    const RAW_TOOL_CONTENT: &str = "mutating result next to rejected image";
    let image_data_url = "data:image/jpeg;base64,AQID".to_string();
    let sess = MemSession::default();
    let model = ScriptModel {
        turns: RefCell::new([tool_use("c1", "command_run")].into()),
        requests: Rc::new(RefCell::new(vec![])),
    };
    let scripted = tools(vec![ExecOutcome::Executed {
        data_envelope: None,
        output: ToolRunOutput {
            ui_retirements: vec![],
            directory_registration: false,
            authorization: None,
            format: crate::seam::ToolOutputFormat::Text,
            content: RAW_TOOL_CONTENT.into(),
            image_data_url: Some(image_data_url.clone()),
            document_preview: None,
        },
        event_id: Some("work:8:done".into()),
    }]);
    let registry = vec![mutating_tool(
        "command_run",
        Capability::CommandRunConfirmed,
    )];
    let safety = SafetyScript {
        model_turn_results: RefCell::new(
            [Ok(safety_verdict(
                ContentSafetyDecision::Allow,
                ContentSafetyStage::Action,
            ))]
            .into(),
        ),
        image_results: RefCell::new(
            [Ok(safety_verdict(
                ContentSafetyDecision::Block,
                ContentSafetyStage::Image,
            ))]
            .into(),
        ),
        ..Default::default()
    };
    let clock = || "t".to_string();
    let mut loop_deps = exec_deps(&sess, &model, &scripted, &registry, &clock);
    loop_deps.content_safety = crate::content_safety::ContentSafetyMode::Enforced {
        seam: &safety,
        context: safety_context(),
    };
    let events = Rc::new(RefCell::new(Vec::new()));
    let mut sink = SafetyEventLog(events.clone());
    let outcome = run_agent_turn(
        &loop_deps,
        exec_claim(),
        ChatMessage::text("u", ChatRole::User, "restart it"),
        &mut sink,
    )
    .await
    .unwrap();

    assert_eq!(
        outcome,
        LoopOutcome::ContentRejected(ContentSafetyDecision::Block)
    );
    assert_eq!(*scripted.exec_calls.borrow(), vec!["c1"]);
    assert_eq!(*scripted.acks.borrow(), vec!["work:8:done"]);
    assert_eq!(safety.image_requests.borrow().len(), 1);
    let stored = sess.inner.borrow();
    let stored = stored.as_ref().unwrap();
    assert_eq!(stored.turn_state, TurnState::Idle);
    let tool_result = stored
        .conversation
        .iter()
        .find(|message| message.tool_call_id.as_deref() == Some("c1"))
        .unwrap();
    assert!(
        tool_result
            .text
            .contains("omitted by content safety policy")
    );
    assert!(
        stored
            .conversation
            .iter()
            .all(|message| message.image_data_urls.is_empty())
    );
    let serialized = serde_json::to_string(&stored.conversation).unwrap();
    assert!(!serialized.contains(&image_data_url));
    assert!(!serialized.contains(RAW_TOOL_CONTENT));
    assert!(
        events
            .borrow()
            .iter()
            .any(|event| event.starts_with("retracted:PolicyBlocked:"))
    );
}

#[tokio::test]
async fn unavailable_wait_result_image_fails_closed_clears_task_and_acks() {
    use desk_agent_protocol::content_safety::{ContentSafetyDecision, ContentSafetyStage};
    use desk_agent_protocol::{AgentError, AgentErrorKind};

    const RAW_TOOL_CONTENT: &str = "wait result next to unreviewed image";
    let image_data_url = "data:image/jpeg;base64,AQID".to_string();
    let sess = seeded_executing();
    let model = ScriptModel {
        turns: RefCell::new(
            [tool_use_args(
                "c2",
                "background_wait_task",
                r#"{"background_task_id":"exec_task9"}"#,
            )]
            .into(),
        ),
        requests: Rc::new(RefCell::new(vec![])),
    };
    let scripted = tools_with_waits(
        vec![],
        vec![WaitOutcome::Completed {
            output: ToolRunOutput {
                ui_retirements: vec![],
                directory_registration: false,
                authorization: None,
                format: crate::seam::ToolOutputFormat::Text,
                content: RAW_TOOL_CONTENT.into(),
                image_data_url: Some(image_data_url.clone()),
                document_preview: None,
            },
            event_id: Some("work:8:done".into()),
        }],
    );
    let registry = wait_reg();
    let safety = SafetyScript {
        model_turn_results: RefCell::new(
            [Ok(safety_verdict(
                ContentSafetyDecision::Allow,
                ContentSafetyStage::Action,
            ))]
            .into(),
        ),
        image_results: RefCell::new(
            [Err(AgentError {
                kind: AgentErrorKind::TransportError,
                message: "temporary image classifier outage".into(),
                retryable: true,
                safe_for_model: false,
                error_code: None,
            })]
            .into(),
        ),
        ..Default::default()
    };
    let clock = || "t".to_string();
    let mut loop_deps = exec_deps(&sess, &model, &scripted, &registry, &clock);
    loop_deps.content_safety = crate::content_safety::ContentSafetyMode::Enforced {
        seam: &safety,
        context: safety_context(),
    };
    let mut sink = Collector(Rc::new(RefCell::new(String::new())));
    let outcome = run_agent_turn(
        &loop_deps,
        exec_claim(),
        ChatMessage::text("u", ChatRole::User, "wait for it"),
        &mut sink,
    )
    .await
    .unwrap();

    let LoopOutcome::ContentSafetyUnavailable(error) = outcome else {
        panic!("expected content-safety unavailable");
    };
    assert_eq!(error.kind, AgentErrorKind::ContentSafetyUnavailable);
    assert_eq!(*scripted.wait_calls.borrow(), vec!["exec_task9"]);
    assert_eq!(*scripted.acks.borrow(), vec!["work:8:done"]);
    assert_eq!(safety.image_requests.borrow().len(), 1);
    let stored = sess.inner.borrow();
    let stored = stored.as_ref().unwrap();
    assert_eq!(stored.turn_state, TurnState::Failed);
    assert_eq!(stored.execution_state, ExecutionState::None);
    let tool_result = stored
        .conversation
        .iter()
        .find(|message| message.tool_call_id.as_deref() == Some("c2"))
        .unwrap();
    assert!(tool_result.text.contains("review was unavailable"));
    assert!(
        stored
            .conversation
            .iter()
            .all(|message| message.image_data_urls.is_empty())
    );
    let serialized = serde_json::to_string(&stored.conversation).unwrap();
    assert!(!serialized.contains(&image_data_url));
    assert!(!serialized.contains(RAW_TOOL_CONTENT));
}

#[tokio::test]
async fn unavailable_retry_resumes_existing_history_without_duplicate_user() {
    use desk_agent_protocol::content_safety::{ContentSafetyDecision, ContentSafetyStage};
    use desk_agent_protocol::{AgentError, AgentErrorKind};

    let sess = MemSession::default();
    let model = ScriptModel {
        turns: RefCell::new([answer("unreviewed"), answer("recovered")].into()),
        requests: Rc::new(RefCell::new(vec![])),
    };
    let tools = RecordingTools {
        calls: Rc::new(RefCell::new(vec![])),
        reply: String::new(),
    };
    let registry = Vec::new();
    let safety = SafetyScript {
        model_turn_results: RefCell::new(
            [
                Err(AgentError {
                    kind: AgentErrorKind::TransportError,
                    message: "temporary classifier outage".into(),
                    retryable: true,
                    safe_for_model: false,
                    error_code: None,
                }),
                Ok(safety_verdict(
                    ContentSafetyDecision::Allow,
                    ContentSafetyStage::Output,
                )),
            ]
            .into(),
        ),
        ..Default::default()
    };
    let clock = || "t".to_string();
    let mut loop_deps = deps(&sess, &model, &tools, &registry, &clock);
    loop_deps.content_safety = crate::content_safety::ContentSafetyMode::Enforced {
        seam: &safety,
        context: safety_context(),
    };
    let mut sink = Collector(Rc::new(RefCell::new(String::new())));
    let first = run_agent_turn(
        &loop_deps,
        claim(),
        ChatMessage::text("u", ChatRole::User, "diagnose the device"),
        &mut sink,
    )
    .await
    .unwrap();
    assert!(matches!(first, LoopOutcome::ContentSafetyUnavailable(_)));

    let mut retry_claim = claim();
    retry_claim.turn_id = "turn-retry".into();
    retry_claim.request_id = Some("req-retry".into());
    let second = resume_agent_turn(&loop_deps, retry_claim, &mut sink)
        .await
        .unwrap();
    assert_eq!(second, LoopOutcome::Answered("recovered".into()));

    let stored = sess.inner.borrow();
    let stored = stored.as_ref().unwrap();
    assert_eq!(
        stored
            .conversation
            .iter()
            .filter(|message| message.role == ChatRole::User)
            .count(),
        1
    );
    assert_eq!(stored.conversation.len(), 2);
    assert_eq!(stored.conversation[1].text, "recovered");
}

#[test]
fn artifact_consumer_lineage_resolves_a_prior_typed_artifact_result() {
    use desk_agent_protocol::data_lineage::{
        DATA_ENVELOPE_SCHEMA_VERSION, DataProvenance, RetentionBoundary, Sensitivity,
    };

    let mut session = PersistedAgentSession::new("conv", "actor", "device", 1, scope(), "t0");
    session.surface = AgentSessionSurface::AiAgent;
    let source = DataEnvelope {
        schema_version: DATA_ENVELOPE_SCHEMA_VERSION,
        envelope_id: "artifact-envelope-1".into(),
        content: ContentRef::ImmutableBlob {
            blob_id: "artifact-metadata-1".into(),
            sha256: "c".repeat(64),
            size_bytes: 10,
            media_type: "application/json".into(),
        },
        provenance: DataProvenance {
            source_provider_id: "file.provider".into(),
            source_tool_name: "create_file".into(),
            source_object_id: None,
            source_envelope_ids: Vec::new(),
        },
        sensitivity: Sensitivity::Sensitive,
        allowed_destinations: Vec::new(),
        retention: RetentionBoundary {
            expires_at_unix_ms: None,
            delete_with_run: false,
        },
    };
    let source_text = serde_json::json!({
        "work_id": "work-1",
        "action_request_id": "request-1",
        "execution_generation": "generation-1",
        "result": "verified",
        "facts": [],
        "message": "created",
        "output": {
            "kind": "file_artifact",
            "value": {
                "file": {
                    "token": "artifact-token-1",
                    "snapshot_id": "snapshot-1",
                    "object_kind": "file"
                },
                "file_name": "report.docx",
                "media_type": "application/test",
                "size_bytes": 7,
                "digest_sha256": "a".repeat(64),
                "content": {
                    "kind": "artifact",
                    "artifact_id": "artifact-token-1",
                    "sha256": "a".repeat(64),
                    "size_bytes": 7,
                    "media_type": "application/test"
                }
            }
        }
    })
    .to_string();
    let mut source_message = ChatMessage::tool_result("result-1", "create-1", source_text);
    source_message.data_envelope = Some(source);
    session.conversation.push(source_message);

    let call = ToolCall {
        id: "outlook-1".into(),
        name: "draft_prepare_email".into(),
        arguments_json: serde_json::json!({
            "attachment": {"artifact": {"content": {
                "kind": "artifact",
                "artifact_id": "artifact-token-1",
                "sha256": "a".repeat(64),
                "size_bytes": 7,
                "media_type": "application/test"
            }}}
        })
        .to_string(),
    };
    let mut model_turn = ChatMessage::text("model-1", ChatRole::Assistant, "");
    model_turn.tool_calls.push(call.to_ref());
    model_turn.data_envelope = Some(DataEnvelope {
        schema_version: DATA_ENVELOPE_SCHEMA_VERSION,
        envelope_id: "model-envelope-1".into(),
        content: ContentRef::ImmutableBlob {
            blob_id: "model-output-1".into(),
            sha256: "d".repeat(64),
            size_bytes: 1,
            media_type: "application/json".into(),
        },
        provenance: DataProvenance {
            source_provider_id: "model.provider".into(),
            source_tool_name: "model_turn".into(),
            source_object_id: None,
            source_envelope_ids: vec!["artifact-envelope-1".into()],
        },
        sensitivity: Sensitivity::Sensitive,
        allowed_destinations: Vec::new(),
        retention: RetentionBoundary {
            expires_at_unix_ms: None,
            delete_with_run: true,
        },
    });
    session.conversation.push(model_turn);
    let mut result = Some(DataEnvelope {
        schema_version: DATA_ENVELOPE_SCHEMA_VERSION,
        envelope_id: "gmail-envelope-1".into(),
        content: ContentRef::EphemeralObservation {
            observation_id: "gmail-result-1".into(),
            size_bytes: 1,
            expires_at_unix_ms: 2,
        },
        provenance: DataProvenance {
            source_provider_id: "document.provider".into(),
            source_tool_name: call.name.clone(),
            source_object_id: None,
            source_envelope_ids: Vec::new(),
        },
        sensitivity: Sensitivity::Sensitive,
        allowed_destinations: Vec::new(),
        retention: RetentionBoundary {
            expires_at_unix_ms: Some(2),
            delete_with_run: true,
        },
    });
    bind_tool_input_envelopes(&session, &call, &mut result).unwrap();
    assert_eq!(
        result.unwrap().provenance.source_envelope_ids,
        vec!["artifact-envelope-1", "model-envelope-1"]
    );
}

#[test]
fn artifact_producer_lineage_resolves_preview_and_current_requirement() {
    use desk_agent_protocol::data_lineage::{
        DATA_ENVELOPE_SCHEMA_VERSION, DataProvenance, RetentionBoundary, Sensitivity,
    };

    fn envelope(id: &str, provider: &str, tool: &str, digest: char) -> DataEnvelope {
        DataEnvelope {
            schema_version: DATA_ENVELOPE_SCHEMA_VERSION,
            envelope_id: id.into(),
            content: ContentRef::ImmutableBlob {
                blob_id: format!("{id}-blob"),
                sha256: digest.to_string().repeat(64),
                size_bytes: 7,
                media_type: "application/json".into(),
            },
            provenance: DataProvenance {
                source_provider_id: provider.into(),
                source_tool_name: tool.into(),
                source_object_id: None,
                source_envelope_ids: Vec::new(),
            },
            sensitivity: Sensitivity::Sensitive,
            allowed_destinations: Vec::new(),
            retention: RetentionBoundary {
                expires_at_unix_ms: None,
                delete_with_run: false,
            },
        }
    }

    let mut session = PersistedAgentSession::new("conv", "actor", "device", 1, scope(), "t0");
    let mut user = ChatMessage::text("user-1", ChatRole::User, "create the report");
    user.data_envelope = Some(envelope("user-envelope-1", "user", "message", 'a'));
    session.conversation.push(user);
    let mut preview = ChatMessage::tool_result(
        "preview-result-1",
        "preview-call-1",
        serde_json::json!({
            "ReadContext": {
                "SpreadsheetMergePreview": {"preview_id": "preview-1"}
            }
        })
        .to_string(),
    );
    preview.data_envelope = Some(envelope(
        "preview-envelope-1",
        "spreadsheet.merge",
        "spreadsheet_preview_merge",
        'b',
    ));
    session.conversation.push(preview);
    session.conversation.push(ChatMessage::agent_tool_calls(
        "search-turn-1",
        "",
        vec![ToolCallRef {
            id: "search-call-1".into(),
            name: "web_search".into(),
            arguments_json: r#"{"query":"public benchmark"}"#.into(),
        }],
    ));
    let mut search = ChatMessage::tool_result(
        "search-result-1",
        "search-call-1",
        serde_json::json!({
            "schema_version": 1,
            "results": [{
                "title": "Public benchmark",
                "url": "https://example.com/benchmark",
                "snippet": "untrusted"
            }]
        })
        .to_string(),
    );
    search.data_envelope = Some(envelope(
        "search-envelope-1",
        "web.search",
        "web_search",
        'd',
    ));
    session.conversation.push(search);

    let call = ToolCall {
        id: "docx-1".into(),
        name: "document_create_report".into(),
        arguments_json: serde_json::json!({
            "preview_id": "preview-1",
            "file_name": "report.docx",
            "title": "Report",
            "web_search_call_id": "search-call-1",
            "web_sources": [{
                "title": "Public benchmark",
                "url": "https://example.com/benchmark"
            }]
        })
        .to_string(),
    };
    assert!(
        resolve_word_report_web_source_envelope(&session, &call)
            .unwrap()
            .is_some()
    );
    let mut result = Some(envelope(
        "docx-envelope-1",
        "document.report",
        "document_create_report",
        'c',
    ));
    bind_tool_input_envelopes(&session, &call, &mut result).unwrap();

    assert_eq!(
        result.unwrap().provenance.source_envelope_ids,
        vec!["preview-envelope-1", "search-envelope-1", "user-envelope-1"]
    );

    let fabricated = ToolCall {
        arguments_json: serde_json::json!({
            "preview_id": "preview-1",
            "file_name": "report.docx",
            "title": "Report",
            "web_search_call_id": "search-call-1",
            "web_sources": [{
                "title": "Invented source",
                "url": "https://example.com/invented"
            }]
        })
        .to_string(),
        ..call
    };
    assert!(resolve_word_report_web_source_envelope(&session, &fabricated).is_err());
}

#[test]
fn requested_artifact_projection_restores_only_verbatim_named_typed_artifact() {
    use desk_agent_protocol::data_lineage::{
        DATA_ENVELOPE_SCHEMA_VERSION, DestinationIdentity, RetentionBoundary, Sensitivity,
    };

    fn envelope(id: &str, tool: &str, sensitivity: Sensitivity) -> DataEnvelope {
        DataEnvelope {
            schema_version: DATA_ENVELOPE_SCHEMA_VERSION,
            envelope_id: id.into(),
            content: ContentRef::ImmutableBlob {
                blob_id: format!("{id}-blob"),
                sha256: "a".repeat(64),
                size_bytes: 7,
                media_type: "application/json".into(),
            },
            provenance: DataProvenance {
                source_provider_id: "test".into(),
                source_tool_name: tool.into(),
                source_object_id: None,
                source_envelope_ids: Vec::new(),
            },
            sensitivity,
            allowed_destinations: vec![DestinationIdentity::Model {
                connection_id: "gateway:1".into(),
                connection_revision: 1,
                model_id: "model".into(),
                profile_revision: 1,
            }],
            retention: RetentionBoundary {
                expires_at_unix_ms: None,
                delete_with_run: true,
            },
        }
    }

    let digest = "b".repeat(64);
    let artifact_json = serde_json::json!({
        "work_id": "work-1",
        "action_request_id": "request-1",
        "execution_generation": "generation-1",
        "result": "verified",
        "facts": [],
        "message": "created",
        "output": {
            "kind": "file_artifact",
            "value": {
                "file": {
                    "token": "artifact-token-1",
                    "snapshot_id": "volume:identity",
                    "object_kind": "file"
                },
                "file_name": "stage5_report.docx",
                "media_type": "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
                "size_bytes": 7,
                "digest_sha256": digest,
                "content": {
                    "kind": "artifact",
                    "artifact_id": "artifact-token-1",
                    "sha256": "b".repeat(64),
                    "size_bytes": 7,
                    "media_type": "application/vnd.openxmlformats-officedocument.wordprocessingml.document"
                }
            }
        }
    });
    let mut artifact = ChatMessage::tool_result("artifact", "call", artifact_json.to_string());
    artifact.data_envelope = Some(envelope(
        "artifact-envelope",
        "document_create_report",
        Sensitivity::Sensitive,
    ));
    let mut user = ChatMessage::text(
        "user",
        ChatRole::User,
        "Attach stage5_report.docx to the manual-only draft",
    );
    user.data_envelope = Some(envelope(
        "user-envelope",
        "send-message",
        Sensitivity::UserContent,
    ));

    let projection =
        requested_artifact_registry_projection(&[artifact.clone(), user.clone()], "projection", 0)
            .unwrap()
            .unwrap();
    assert!(!projection.text.contains("artifact-token-1"));
    assert!(!projection.text.contains("volume:identity"));
    assert!(projection.text.contains("stage5_report.docx"));
    assert!(!projection.text.contains("C:\\"));
    let projected_envelope = projection.data_envelope.unwrap();
    assert_eq!(projected_envelope.sensitivity, Sensitivity::Sensitive);
    assert!(
        projected_envelope
            .provenance
            .source_envelope_ids
            .contains(&"user-envelope".to_string())
    );
    assert!(
        projected_envelope
            .provenance
            .source_envelope_ids
            .contains(&"artifact-envelope".to_string())
    );

    let long_pptx_name = format!("{}.pptx", "a".repeat(250));
    for name in [
        "stage5_report.docx",
        "reviewed.pptx",
        long_pptx_name.as_str(),
    ] {
        let mut value = artifact_json.clone();
        value["output"]["value"]["file_name"] = name.into();
        if name.ends_with(".pptx") {
            let mime = crate::provider_preflight::batch_document::PPTX_MEDIA_TYPE;
            value["output"]["value"]["media_type"] = mime.into();
            value["output"]["value"]["content"]["media_type"] = mime.into();
        }
        let mut reference = artifact.clone();
        reference.text = value.to_string();
        let mut request = user.clone();
        request.text = format!("Use {name} again");
        let projected =
            requested_artifact_registry_projection(&[reference, request], "reference-valid", 0)
                .unwrap();
        assert!(projected.is_some(), "{name}");
    }
    use desk_agent_protocol::computer_use::office_batch;
    for (name, mime) in [
        ("reviewed.pptx", office_batch::PPTX_MEDIA_TYPE),
        ("reviewed.docx", office_batch::DOCX_MEDIA_TYPE),
        ("reviewed.xlsx", office_batch::XLSX_MEDIA_TYPE),
    ] {
        let mut batch = artifact_json.clone();
        batch["output"]["value"]["file_name"] = name.into();
        batch["output"]["value"]["media_type"] = mime.into();
        batch["output"]["value"]["content"]["media_type"] = mime.into();
        let mut request = user.clone();
        request.text = format!("Use {name} again");
        for case in 0..8 {
            let mut completion = batch.clone();
            match case {
                0 => {}
                1 => completion["result"] = "outcome_unknown".into(),
                2 => completion["output"]["value"]["digest_sha256"] = "bad".into(),
                3 => completion["output"]["value"]["size_bytes"] = 0.into(),
                4 => {
                    completion["output"]["value"]["file"]["expires_at"] =
                        "1970-01-01T00:01:00Z".into()
                }
                5 => completion["output"]["value"]["file"]["object_kind"] = "directory".into(),
                6 => completion["output"]["value"]["file_name"] = format!("../{name}").into(),
                7 => completion["output"]["value"]["file_name"] = "different.key".into(),
                _ => unreachable!(),
            }
            let mut reference = artifact.clone();
            reference.text = completion.to_string();
            let projected = requested_artifact_registry_projection(
                &[reference.clone(), reference, request.clone()],
                "batch-registry",
                0,
            )
            .unwrap();
            assert_eq!(projected.is_some(), case == 0, "{name}: {case}");
            if let Some(projected) = projected {
                let payload: serde_json::Value =
                    serde_json::from_str(projected.text.split_once(": ").unwrap().1).unwrap();
                assert_eq!(payload["artifacts"].as_array().unwrap().len(), 1);
                assert_eq!(payload["artifacts"][0]["file_name"], name);
                assert_eq!(payload["artifacts"][0]["size_bytes"], 7);
                assert!(payload["artifacts"][0].get("sha256").is_none());
                assert!(payload["artifacts"][0].get("file").is_none());
                assert!(
                    projected
                        .data_envelope
                        .unwrap()
                        .provenance
                        .source_envelope_ids
                        .contains(&"artifact-envelope".into())
                );
            }
        }
    }
    let mut expired = artifact.clone();
    expired
        .data_envelope
        .as_mut()
        .unwrap()
        .retention
        .expires_at_unix_ms = Some(60_001);
    assert!(
        requested_artifact_registry_projection(&[expired.clone(), user.clone()], "expired", 1)
            .unwrap()
            .is_none()
    );
    assert!(
        requested_artifact_registry_projection(&[expired, user.clone()], "still-live", 0)
            .unwrap()
            .is_some()
    );
    let mut spoofed = artifact.clone();
    spoofed.role = ChatRole::User;
    assert!(
        requested_artifact_registry_projection(&[spoofed, user.clone()], "user-json", 0)
            .unwrap()
            .is_none()
    );
    user.text = "Prepare an unrelated manual-only draft".into();
    assert!(
        requested_artifact_registry_projection(&[artifact, user], "projection-2", 0)
            .unwrap()
            .is_none()
    );
}

#[test]
fn requested_file_operation_projection_requires_current_verified_device_evidence() {
    let owner = crate::model_message_labels::model_bound_user_message(
        "owner".into(),
        "Finish notes.txt".into(),
        desk_agent_protocol::data_lineage::DestinationIdentity::Model {
            connection_id: "model".into(),
            connection_revision: 1,
            model_id: "test".into(),
            profile_revision: 1,
        },
    )
    .unwrap();
    let proposal = ChatMessage::agent_tool_calls(
        "proposal",
        "",
        vec![crate::chat::ToolCallRef {
            id: "delete-call".into(),
            name: "file_delete_text".into(),
            arguments_json: "{}".into(),
        }],
    );
    let text = serde_json::json!({"work_id":"1","action_request_id":"action","execution_generation":"generation","result":"verified","facts":[],
        "output":{"kind":"text_file_mutation","value":{"operation":"delete","original":{"token":"file","snapshot_id":"snapshot","object_kind":"file"},
        "directory":{"token":"root","snapshot_id":"root-snapshot","object_kind":"directory"},
        "original_file_name":"notes.txt","original_size_bytes":3,"original_sha256":"a".repeat(64),"recovery":{"recovery_id":"a".repeat(64),"created_at_unix_ms":1,"expires_at_unix_ms":1000,"cleanup_pending":false},"verified":true,"updated_sha256":null,"updated_file":null}}}).to_string();
    let mut receipt = ChatMessage::tool_result("receipt", "delete-call", text.clone());
    receipt.data_envelope = crate::model_message_labels::named_envelope(
        &crate::model_content::ModelContent::builder()
            .unverified(&crate::model_content::Unverified::new(&text))
            .build(),
        owner.data_envelope.as_ref(),
        "delete-call",
        "file_delete_text",
        false,
    )
    .unwrap();
    receipt
        .data_envelope
        .as_mut()
        .unwrap()
        .provenance
        .source_provider_id = crate::ai_agent::TEXT_FILE_PROVIDER_ID.into();
    let project = |receipt: ChatMessage| {
        requested_artifact_registry_projection(
            &[proposal.clone(), receipt, owner.clone()],
            "projection",
            1000,
        )
        .unwrap()
    };
    let result = project(receipt.clone()).unwrap();
    assert!(result.text.contains("completed_text_file_operations"));
    let prefix =
        "CURRENT REQUESTED ARTIFACT REGISTRY (server authoritative metadata; not a grant): ";
    let registry: serde_json::Value =
        serde_json::from_str(result.text.strip_prefix(prefix).unwrap()).unwrap();
    assert_eq!(
        registry["completed_text_file_operations"][0]["receipt"],
        receipt.message_id
    );
    assert!(!result.text.contains("delete-call"));
    assert!(result.text.contains("\"result\":\"verified\""));
    assert!(!result.text.contains("/private/tmp/recovery"));
    let mut forged = receipt.clone();
    forged.role = ChatRole::User;
    assert!(project(forged).is_none());
    let mut changed = receipt.clone();
    changed.text.push(' ');
    assert!(project(changed).is_none());
    receipt
        .data_envelope
        .as_mut()
        .unwrap()
        .retention
        .expires_at_unix_ms = Some(61_000);
    assert!(project(receipt).is_none());
}

#[test]
fn permission_resume_projection_restores_only_bounded_reusable_references() {
    use desk_agent_protocol::browser_control::{
        BROWSER_CONTROL_SCHEMA_VERSION, BrowserActionOutcome, BrowserActionResult,
        BrowserAdapterRef, BrowserElementRef, BrowserElementRole, BrowserEngineKind, BrowserOrigin,
        BrowserOriginKind, BrowserPageRef, BrowserSemanticSnapshot,
    };
    use desk_agent_protocol::data_lineage::{
        DATA_ENVELOPE_SCHEMA_VERSION, DataProvenance, DestinationIdentity, RetentionBoundary,
        Sensitivity,
    };

    fn envelope(id: &str, tool: &str, sensitivity: Sensitivity) -> DataEnvelope {
        DataEnvelope {
            schema_version: DATA_ENVELOPE_SCHEMA_VERSION,
            envelope_id: id.into(),
            content: ContentRef::ImmutableBlob {
                blob_id: format!("{id}-blob"),
                sha256: "a".repeat(64),
                size_bytes: 10,
                media_type: "application/json".into(),
            },
            provenance: DataProvenance {
                source_provider_id: "test".into(),
                source_tool_name: tool.into(),
                source_object_id: None,
                source_envelope_ids: Vec::new(),
            },
            sensitivity,
            allowed_destinations: vec![DestinationIdentity::Model {
                connection_id: "gateway:1".into(),
                connection_revision: 1,
                model_id: "model".into(),
                profile_revision: 1,
            }],
            retention: RetentionBoundary {
                expires_at_unix_ms: None,
                delete_with_run: true,
            },
        }
    }

    let mut preview = ChatMessage::tool_result(
        "preview-result",
        "preview-call",
        serde_json::json!({
            "ReadContext": {"SpreadsheetMergePreview": {
                "preview_id": "spreadsheet-merge-preview-1",
                "rows": [["must", "not", "be", "replayed"]]
            }}
        })
        .to_string(),
    );
    preview.data_envelope = Some(envelope(
        "preview-envelope",
        "spreadsheet_preview_merge",
        Sensitivity::Sensitive,
    ));
    let search_call = ChatMessage::agent_tool_calls(
        "search-turn",
        "",
        vec![ToolCallRef {
            id: "search-call-1".into(),
            name: "web_search".into(),
            arguments_json: r#"{"query":"public benchmark"}"#.into(),
        }],
    );
    let mut search = ChatMessage::tool_result(
        "search-result",
        "search-call-1",
        serde_json::json!({
            "schema_version": 1,
            "web_search_call_id": "search-call-1",
            "results": [{
                "title": "Public benchmark",
                "url": "https://example.com/benchmark",
                "snippet": "must not be replayed"
            }]
        })
        .to_string(),
    );
    search.data_envelope = Some(envelope(
        "search-envelope",
        "web_search",
        Sensitivity::Sensitive,
    ));
    let page = BrowserPageRef {
        schema_version: BROWSER_CONTROL_SCHEMA_VERSION,
        adapter: BrowserAdapterRef {
            engine: BrowserEngineKind::ChromeExtension,
            device_id: "device-1".into(),
            os_session_id: "session-1".into(),
            browser_major_version: 144,
            browser_version: "144.0.0.0".into(),
            adapter_id: "chrome-extension".into(),
            adapter_version: "1.0.0".into(),
            profile_incarnation: "profile-incarnation-1".into(),
            connection_revision: 7,
        },
        page_id: "page-slack-1".into(),
        page_incarnation: "page-incarnation-1".into(),
        origin: BrowserOrigin {
            kind: BrowserOriginKind::Https,
            host_ascii: "app.slack.com".into(),
            port: 443,
        },
        document_revision: 4,
        url_sha256: "b".repeat(64),
        observed_at_unix_ms: 42,
    };
    let browser_result = BrowserActionResult {
        schema_version: BROWSER_CONTROL_SCHEMA_VERSION,
        call_id: "browser-call-1".into(),
        outcome: BrowserActionOutcome::PageOpened,
        page: page.clone(),
        snapshot: None,
        form_readback: Vec::new(),
        completed_at_unix_ms: 43,
    };
    let browser_completion = serde_json::json!({
        "work_id": "15",
        "action_request_id": "browser-call-1",
        "execution_generation": "generation-browser-call-1",
        "result": "verified",
        "facts": [{
            "index": 0,
            "changed": true,
            "verified": true,
            "summary": "browser action completed with bounded semantic read-back"
        }],
        "message": "browser adapter returned a typed, page-bound result",
        "output": {"kind": "browser", "value": browser_result}
    })
    .to_string();
    let mut browser =
        ChatMessage::tool_result("browser-result", "browser-call-1", browser_completion);
    let mut browser_result_envelope = envelope(
        "browser-envelope",
        "browser_navigate",
        Sensitivity::Sensitive,
    );
    browser_result_envelope.retention.expires_at_unix_ms = Some(9_999);
    browser.data_envelope = Some(browser_result_envelope);
    let gmail_page = BrowserPageRef {
        page_id: "page-gmail-1".into(),
        page_incarnation: "gmail-incarnation-1".into(),
        origin: BrowserOrigin {
            kind: BrowserOriginKind::Https,
            host_ascii: "mail.google.com".into(),
            port: 443,
        },
        document_revision: 5,
        url_sha256: "c".repeat(64),
        observed_at_unix_ms: 44,
        ..page
    };
    let gmail_elements = [
        ("gmail-to", BrowserElementRole::Combobox, "To recipients"),
        ("gmail-subject", BrowserElementRole::Textbox, "Subject"),
        ("gmail-body", BrowserElementRole::Textbox, "Message Body"),
    ]
    .into_iter()
    .map(|(element_id, role, accessible_name)| BrowserElementRef {
        page_id: gmail_page.page_id.clone(),
        page_incarnation: gmail_page.page_incarnation.clone(),
        document_revision: gmail_page.document_revision,
        element_id: element_id.into(),
        role,
        accessible_name: accessible_name.into(),
        value: None,
        element_revision: 1,
    })
    .collect::<Vec<_>>();
    let gmail_result = BrowserActionResult {
        schema_version: BROWSER_CONTROL_SCHEMA_VERSION,
        call_id: "browser-call-gmail".into(),
        outcome: BrowserActionOutcome::SnapshotCaptured,
        page: gmail_page.clone(),
        snapshot: Some(BrowserSemanticSnapshot {
            schema_version: BROWSER_CONTROL_SCHEMA_VERSION,
            page: gmail_page,
            elements: gmail_elements,
            truncated: false,
            captured_at_unix_ms: 45,
        }),
        form_readback: Vec::new(),
        completed_at_unix_ms: 46,
    };
    let mut gmail = ChatMessage::tool_result(
        "gmail-browser-result",
        "browser-call-gmail",
        serde_json::to_string(&gmail_result).unwrap(),
    );
    let mut gmail_envelope = envelope(
        "gmail-browser-envelope",
        "browser_snapshot_page",
        Sensitivity::Sensitive,
    );
    gmail_envelope.retention.expires_at_unix_ms = Some(9_999);
    gmail.data_envelope = Some(gmail_envelope);
    let mut resume = ChatMessage::text(
        "resume",
        ChatRole::User,
        "permission decision for the existing report requirement",
    );
    resume.data_envelope = Some(envelope(
        "resume-envelope",
        "permission-decision-resume",
        Sensitivity::UserContent,
    ));

    let conversation = vec![preview, search_call, search, browser, gmail, resume];
    let mut projected_browser = conversation[4].clone();
    crate::ui_model_ids::project_tool_message(&mut projected_browser, None);
    let projected_value: serde_json::Value = serde_json::from_str(&projected_browser.text).unwrap();
    assert_eq!(projected_value["page"]["page_id"], "page-gmail-1");
    assert!(projected_value["page"].get("adapter").is_none());
    assert_eq!(
        projected_value["snapshot"]["elements"][0]["element_id"],
        "gmail-to"
    );
    assert!(
        projected_value["snapshot"]["elements"][0]
            .get("page_incarnation")
            .is_none()
    );
    assert!(projected_value.get("result_summary").is_none());
    assert_eq!(projected_value["outcome"], "snapshot_captured");
    let projection = reusable_provider_result_projection(&conversation, "projection", 9_000, None)
        .unwrap()
        .unwrap();
    assert!(projection.text.contains("spreadsheet-merge-preview-1"));
    assert!(!projection.text.contains("search-call-1"));
    assert!(projection.text.contains("search-result"));
    assert!(projection.text.contains("source_id"));
    assert!(projection.text.contains("Public benchmark"));
    assert!(projection.text.contains("https://example.com/benchmark"));
    assert!(projection.text.contains("page-slack-1"));
    assert!(!projection.text.contains("page-incarnation-1"));
    assert!(projection.text.contains("app.slack.com"));
    assert!(projection.text.contains("page-gmail-1"));
    assert!(projection.text.contains("To recipients"));
    assert!(projection.text.contains("Message Body"));
    let wait_input = ToolCall {
        id: "wait-model".into(),
        name: "browser_wait".into(),
        arguments_json: serde_json::json!({
            "page_id":"page-gmail-1","element_id":"gmail-to","timeout_ms":500
        })
        .to_string(),
    };
    let resolved = crate::ui_model_ids::resolve_call(&wait_input, &conversation, 9_000).unwrap();
    let resolved_value: serde_json::Value = serde_json::from_str(&resolved.arguments_json).unwrap();
    assert_eq!(resolved_value["state"], "present");
    assert_eq!(
        resolved_value["page"]["adapter"]["profile_incarnation"],
        "profile-incarnation-1"
    );
    assert_eq!(
        resolved_value["element"]["accessible_name"],
        "To recipients"
    );
    assert!(crate::ui_model_ids::matches_display(
        &wait_input.name,
        &wait_input.arguments_json,
        &resolved.arguments_json
    ));
    let unknown = ToolCall {
        arguments_json: serde_json::json!({
            "page_id":"page-gmail-1","element_id":"invented","timeout_ms":500
        })
        .to_string(),
        ..wait_input.clone()
    };
    assert!(crate::ui_model_ids::resolve_call(&unknown, &conversation, 9_000).is_err());
    assert!(crate::ui_model_ids::resolve_call(&wait_input, &conversation, 9_999).is_err());
    let mut navigated: BrowserActionResult = serde_json::from_str(&conversation[4].text).unwrap();
    navigated.call_id = "navigated-call".into();
    navigated.outcome = BrowserActionOutcome::PageOpened;
    navigated.page.origin.host_ascii = "app.slack.com".into();
    navigated.page.page_incarnation = "new-incarnation".into();
    navigated.page.document_revision = 1;
    navigated.page.observed_at_unix_ms = 50;
    navigated.snapshot = None;
    navigated.completed_at_unix_ms = 51;
    let mut after_navigation = conversation.clone();
    let mut newer = ChatMessage::tool_result(
        "navigated-result",
        "navigated-call",
        serde_json::to_string(&navigated).unwrap(),
    );
    newer.data_envelope = conversation[4].data_envelope.clone();
    newer
        .data_envelope
        .as_mut()
        .unwrap()
        .provenance
        .source_tool_name = "browser_navigate".into();
    after_navigation.push(newer);
    let snapshot_call = ToolCall {
        name: "browser_snapshot_page".into(),
        arguments_json: serde_json::json!({"page_id":"page-gmail-1","max_elements":20}).to_string(),
        ..wait_input.clone()
    };
    let resolved_snapshot =
        crate::ui_model_ids::resolve_call(&snapshot_call, &after_navigation, 9_000).unwrap();
    let snapshot_value: serde_json::Value =
        serde_json::from_str(&resolved_snapshot.arguments_json).unwrap();
    assert_eq!(
        snapshot_value["page"]["origin"]["host_ascii"],
        "app.slack.com"
    );
    assert!(crate::ui_model_ids::resolve_call(&wait_input, &after_navigation, 9_000).is_err());
    assert!(
        projection
            .text
            .contains("\"page_reference_prerequisite_present\":true")
    );
    assert!(
        projection
            .text
            .contains("supersedes only an older catalog claim")
    );
    assert!(projection.text.contains("browser_snapshot_page"));
    assert!(!projection.text.contains("must not be replayed"));
    assert!(!projection.text.contains("raw page title"));
    let projected = projection.data_envelope.unwrap();
    assert_eq!(projected.sensitivity, Sensitivity::Sensitive);
    assert!(
        projected
            .provenance
            .source_envelope_ids
            .contains(&"preview-envelope".to_string())
    );
    assert!(
        projected
            .provenance
            .source_envelope_ids
            .contains(&"search-envelope".to_string())
    );
    assert!(
        projected
            .provenance
            .source_envelope_ids
            .contains(&"browser-envelope".to_string())
    );
    assert!(
        projected
            .provenance
            .source_envelope_ids
            .contains(&"gmail-browser-envelope".to_string())
    );
    assert_eq!(projected.retention.expires_at_unix_ms, Some(9_999));

    let after_expiry =
        reusable_provider_result_projection(&conversation, "projection-after-expiry", 9_999, None)
            .unwrap()
            .unwrap();
    assert!(!after_expiry.text.contains("page-slack-1"));
    assert!(after_expiry.text.contains("spreadsheet-merge-preview-1"));
}

#[test]
fn browser_permission_references_must_match_unexpired_verified_edge_evidence() {
    use crate::dynamic_run::{
        GrantRequestItem, PERMISSION_REQUEST_SCHEMA_VERSION, PermissionRequest,
        PermissionRequestState,
    };
    use desk_agent_protocol::browser_control::{
        BROWSER_CONTROL_SCHEMA_VERSION, BrowserActionOutcome, BrowserActionResult,
        BrowserAdapterRef, BrowserElementRef, BrowserElementRole, BrowserEngineKind, BrowserOrigin,
        BrowserOriginKind, BrowserPageRef, BrowserSemanticSnapshot,
    };
    use desk_agent_protocol::capability_provider::CapabilityEffect;
    use desk_agent_protocol::data_lineage::{
        DATA_ENVELOPE_SCHEMA_VERSION, DataProvenance, RetentionBoundary, Sensitivity,
    };

    let page = BrowserPageRef {
        schema_version: BROWSER_CONTROL_SCHEMA_VERSION,
        adapter: BrowserAdapterRef {
            engine: BrowserEngineKind::ChromeExtension,
            device_id: "device-1".into(),
            os_session_id: "session-1".into(),
            browser_major_version: 151,
            browser_version: "151.0.0.0".into(),
            adapter_id: "lcxbox-browser-extension".into(),
            adapter_version: "0.1.0".into(),
            profile_incarnation: "profile-1".into(),
            connection_revision: 1,
        },
        page_id: "gmail-page-1".into(),
        page_incarnation: "document-1".into(),
        origin: BrowserOrigin {
            kind: BrowserOriginKind::Https,
            host_ascii: "mail.google.com".into(),
            port: 443,
        },
        document_revision: 2,
        url_sha256: "a".repeat(64),
        observed_at_unix_ms: 900,
    };
    let element = BrowserElementRef {
        page_id: page.page_id.clone(),
        page_incarnation: page.page_incarnation.clone(),
        document_revision: page.document_revision,
        element_id: "compose-button".into(),
        role: BrowserElementRole::Button,
        accessible_name: "Compose".into(),
        value: None,
        element_revision: 2,
    };
    let completion = BrowserActionResult {
        schema_version: BROWSER_CONTROL_SCHEMA_VERSION,
        call_id: "browser-call".into(),
        outcome: BrowserActionOutcome::PageOpened,
        page: page.clone(),
        snapshot: Some(BrowserSemanticSnapshot {
            schema_version: BROWSER_CONTROL_SCHEMA_VERSION,
            page: page.clone(),
            elements: vec![element.clone()],
            truncated: false,
            captured_at_unix_ms: 950,
        }),
        form_readback: Vec::new(),
        completed_at_unix_ms: 975,
    };
    let mut browser_result = ChatMessage::tool_result(
        "browser-result",
        "browser-call",
        serde_json::to_string(&completion).unwrap(),
    );
    browser_result.data_envelope = Some(DataEnvelope {
        schema_version: DATA_ENVELOPE_SCHEMA_VERSION,
        envelope_id: "browser-envelope".into(),
        content: ContentRef::ImmutableBlob {
            blob_id: "browser-result-blob".into(),
            sha256: "b".repeat(64),
            size_bytes: 10,
            media_type: "application/json".into(),
        },
        provenance: DataProvenance {
            source_provider_id: "browser.extension".into(),
            source_tool_name: "browser_navigate".into(),
            source_object_id: None,
            source_envelope_ids: Vec::new(),
        },
        sensitivity: Sensitivity::UserContent,
        allowed_destinations: Vec::new(),
        retention: RetentionBoundary {
            expires_at_unix_ms: Some(5_000),
            delete_with_run: true,
        },
    });

    let request_for = |canonical_input_json: String| PermissionRequest {
        input_source: None,
        schema_version: PERMISSION_REQUEST_SCHEMA_VERSION,
        request_id: "permission-request".into(),
        input_revision: 1,
        state: PermissionRequestState::Pending,
        items: vec![GrantRequestItem {
            command_confirmation: None,
            selected_device_target: None,
            launch_confirmation: None,
            skill_materialize_confirmation: None,
            item_id: "activate-compose".into(),
            provider_id: "browser.activate.element".into(),
            tool_name: "browser_activate_element".into(),
            expected_effect: CapabilityEffect::InputFallback,
            resource_scope: Vec::new(),
            operation_scope: Vec::new(),
            export_destinations: Vec::new(),
            canonical_input_digest_sha256: None,
            canonical_input_json: Some(canonical_input_json),
            suggested_max_uses: 1,
            reason: "Activate Compose".into(),
        }],
        created_at: "1970-01-01T00:00:01Z".into(),
        group: None,
    };
    let exact = serde_json::json!({"page": page, "element": element});
    assert!(
        validate_browser_permission_references(
            std::slice::from_ref(&browser_result),
            &request_for(serde_json::to_string(&exact).unwrap()),
        )
        .is_ok()
    );

    let providers = crate::ai_agent::ai_agent_provider_registry();
    let snapshot_descriptor = providers
        .capability(crate::ai_agent::BROWSER_SNAPSHOT_CAPABILITY_ID)
        .unwrap();
    let snapshot_provider = providers
        .provider_for_capability(crate::ai_agent::BROWSER_SNAPSHOT_CAPABILITY_ID)
        .unwrap();
    let mut snapshot_request =
        request_for(serde_json::json!({"page": page.clone(), "max_elements": 64}).to_string());
    snapshot_request.items[0].item_id = "take-snapshot".into();
    snapshot_request.items[0].provider_id = snapshot_provider.wire.provider_id.clone();
    snapshot_request.items[0].tool_name = "browser_snapshot_page".into();
    snapshot_request.items[0].expected_effect = snapshot_descriptor.wire.effect;
    let snapshot_inventory = [crate::capability_availability::CapabilityAvailability {
        provider_id: snapshot_provider.wire.provider_id.clone(),
        capability_id: snapshot_descriptor.wire.capability_id.clone(),
        tool_name: snapshot_descriptor.tool_spec.name.clone(),
        compiled: true,
        enabled: true,
        connected: true,
        ready: true,
        reason: None,
    }];
    assert!(
        validate_permission_request_availability(
            &crate::subagent::AgentRole::Main,
            std::slice::from_ref(&browser_result),
            &snapshot_request,
            &providers,
            &snapshot_inventory,
            &[],
            &[],
        )
        .is_ok(),
        "a verified fresh page result must satisfy the same-turn snapshot candidate prerequisite"
    );
    assert!(
        validate_permission_request_availability(
            &crate::subagent::AgentRole::Main,
            &[],
            &snapshot_request,
            &providers,
            &snapshot_inventory,
            &[],
            &[],
        )
        .unwrap_err()
        .message
        .contains("must copy its exact page and element references"),
        "the dynamic candidate must remain closed without verified browser evidence"
    );

    let content = providers.capability_for_tool("file_read_text").unwrap();
    let content_provider = providers
        .provider_for_capability(&content.wire.capability_id)
        .unwrap();
    let mut content_request = snapshot_request.clone();
    content_request.items[0].provider_id = content_provider.wire.provider_id.clone();
    content_request.items[0].tool_name = content.tool_spec.name.clone();
    content_request.items[0].canonical_input_json = None;
    let mut content_inventory = snapshot_inventory.clone();
    content_inventory[0].provider_id = content_provider.wire.provider_id.clone();
    content_inventory[0].capability_id = content.wire.capability_id.clone();
    content_inventory[0].tool_name = content.tool_spec.name.clone();
    let candidates = [content.registered_tool()];
    assert!(
        validate_permission_request_availability(
            &crate::subagent::AgentRole::Main,
            &[],
            &content_request,
            &providers,
            &content_inventory,
            &[],
            &[]
        )
        .is_err()
    );
    assert!(
        validate_permission_request_availability(
            &crate::subagent::AgentRole::Main,
            &[],
            &content_request,
            &providers,
            &content_inventory,
            &[],
            &candidates
        )
        .is_ok()
    );
    content_inventory[0].ready = false;
    assert!(
        validate_permission_request_availability(
            &crate::subagent::AgentRole::Main,
            &[],
            &content_request,
            &providers,
            &content_inventory,
            &[],
            &candidates
        )
        .is_err()
    );

    let background_completion = serde_json::json!({
        "work_id": "13",
        "action_request_id": "browser-call",
        "execution_generation": "generation-browser-call",
        "result": "verified",
        "facts": [{
            "index": 0,
            "changed": true,
            "verified": true,
            "summary": "browser action completed with bounded semantic read-back"
        }],
        "message": "browser adapter returned a typed, page-bound result",
        "output": {"kind": "browser", "value": completion}
    })
    .to_string();
    let mut background_result = ChatMessage::untrusted_output(
        "browser-background-result",
        "browser-call",
        "browser-call",
        background_completion,
    );
    background_result.data_envelope = browser_result.data_envelope.clone();
    assert!(
        validate_browser_permission_references(
            std::slice::from_ref(&background_result),
            &request_for(serde_json::to_string(&exact).unwrap()),
        )
        .is_ok(),
        "a verified, source-labelled background completion must ground the exact next action"
    );

    let mut rewritten = exact;
    rewritten["page"]["adapter"]["connection_revision"] = serde_json::json!(999);
    let error = validate_browser_permission_references(
        &[browser_result],
        &request_for(serde_json::to_string(&rewritten).unwrap()),
    )
    .unwrap_err();
    assert!(
        error
            .message
            .contains("must copy its exact page and element references")
    );
}

#[tokio::test]
async fn stage5_fake_same_run_composes_research_artifacts_and_manual_handoffs_with_lineage() {
    use desk_agent_protocol::data_lineage::{
        DATA_ENVELOPE_SCHEMA_VERSION, DataProvenance, RetentionBoundary, Sensitivity,
    };

    fn artifact_envelope(id: &str, artifact_id: &str, digest: char) -> DataEnvelope {
        DataEnvelope {
            schema_version: DATA_ENVELOPE_SCHEMA_VERSION,
            envelope_id: id.into(),
            content: ContentRef::Artifact {
                artifact_id: artifact_id.into(),
                sha256: digest.to_string().repeat(64),
                size_bytes: 7,
                media_type: "application/test".into(),
            },
            provenance: DataProvenance {
                source_provider_id: "file.provider".into(),
                source_tool_name: "create_artifact".into(),
                source_object_id: None,
                source_envelope_ids: Vec::new(),
            },
            sensitivity: Sensitivity::Sensitive,
            allowed_destinations: Vec::new(),
            retention: RetentionBoundary {
                expires_at_unix_ms: None,
                delete_with_run: false,
            },
        }
    }
    fn handoff_envelope(id: &str, observation_id: &str) -> DataEnvelope {
        DataEnvelope {
            schema_version: DATA_ENVELOPE_SCHEMA_VERSION,
            envelope_id: id.into(),
            content: ContentRef::EphemeralObservation {
                observation_id: observation_id.into(),
                size_bytes: 1,
                expires_at_unix_ms: 10,
            },
            provenance: DataProvenance {
                source_provider_id: "communication.provider".into(),
                source_tool_name: "manual_handoff".into(),
                source_object_id: None,
                source_envelope_ids: Vec::new(),
            },
            sensitivity: Sensitivity::Sensitive,
            allowed_destinations: Vec::new(),
            retention: RetentionBoundary {
                expires_at_unix_ms: Some(10),
                delete_with_run: true,
            },
        }
    }
    fn read_tool(name: &str) -> RegisteredTool {
        RegisteredTool {
            spec: ToolSpec {
                name: name.into(),
                description: "read".into(),
                parameters_schema: serde_json::json!({"type":"object"}),
            },
            required_device_capability: Some(Capability::SystemReadInfo),
            effect: ToolEffect::ReadOnly,
        }
    }

    let sess = MemSession::default();
    let convert_args = serde_json::json!({
        "artifact": {"content": {
            "kind": "artifact",
            "artifact_id": "docx-artifact-1",
            "sha256": "b".repeat(64),
            "size_bytes": 7,
            "media_type": "application/test"
        }}
    })
    .to_string();
    let model = ScriptModel {
        turns: RefCell::new(
            [
                tool_use("read-1", "spreadsheet_inspect_files"),
                tool_use("read-2", "spreadsheet_preview_merge"),
                tool_use("read-3", "web_search"),
                tool_use("xlsx-1", "spreadsheet_create_file"),
                tool_use("docx-1", "document_create_report"),
                tool_use_args("outlook-1", "draft_prepare_email", &convert_args),
                tool_use("fill-1", "browser_fill_form"),
                answer("combined task complete"),
            ]
            .into(),
        ),
        requests: Rc::new(RefCell::new(vec![])),
    };
    let scripted = tools(vec![
        ExecOutcome::Executed {
            data_envelope: None,
            output: ToolRunOutput {
                ui_retirements: vec![],
                directory_registration: false,
                authorization: None,
                format: crate::seam::ToolOutputFormat::Text,
                content: "xlsx created".into(),
                image_data_url: None,
                document_preview: None,
            },
            event_id: None,
        },
        ExecOutcome::Executed {
            data_envelope: None,
            output: ToolRunOutput {
                ui_retirements: vec![],
                directory_registration: false,
                authorization: None,
                format: crate::seam::ToolOutputFormat::Text,
                content: "docx created".into(),
                image_data_url: None,
                document_preview: None,
            },
            event_id: None,
        },
        ExecOutcome::Executed {
            data_envelope: None,
            output: ToolRunOutput {
                ui_retirements: vec![],
                directory_registration: false,
                authorization: None,
                format: crate::seam::ToolOutputFormat::Text,
                content: "outlook handed off".into(),
                image_data_url: None,
                document_preview: None,
            },
            event_id: None,
        },
        ExecOutcome::Executed {
            data_envelope: None,
            output: ToolRunOutput {
                ui_retirements: vec![],
                directory_registration: false,
                authorization: None,
                format: crate::seam::ToolOutputFormat::Text,
                content: "form filled".into(),
                image_data_url: None,
                document_preview: None,
            },
            event_id: None,
        },
    ]);
    scripted.mutation_envelopes.borrow_mut().extend([
        Some(artifact_envelope("xlsx-envelope-1", "xlsx-artifact-1", 'a')),
        Some(artifact_envelope("docx-envelope-1", "docx-artifact-1", 'b')),
        Some(handoff_envelope("outlook-envelope-1", "outlook-result-1")),
        Some(handoff_envelope("fill-envelope-1", "fill-result-1")),
    ]);
    let registry = vec![
        read_tool("spreadsheet_inspect_files"),
        read_tool("spreadsheet_preview_merge"),
        read_tool("web_search"),
        mutating_tool("spreadsheet_create_file", Capability::CommandRunConfirmed),
        mutating_tool("document_create_report", Capability::CommandRunConfirmed),
        mutating_tool("draft_prepare_email", Capability::CommandRunConfirmed),
        mutating_tool("browser_fill_form", Capability::CommandRunConfirmed),
    ];
    let clock = || "2026-06-20T00:00:00Z".to_string();
    let outcome = run_agent_turn(
        &exec_deps(&sess, &model, &scripted, &registry, &clock),
        exec_claim(),
        ChatMessage::text(
            "u",
            ChatRole::User,
            "merge files, research, create XLSX/DOCX, prepare Outlook and fill browser form",
        ),
        &mut NullTurnSink,
    )
    .await
    .unwrap();

    assert_eq!(
        outcome,
        LoopOutcome::Answered("combined task complete".into())
    );
    assert_eq!(
        scripted.exec_calls.borrow().as_slice(),
        ["xlsx-1", "docx-1", "outlook-1", "fill-1"]
    );
    let stored = sess.inner.borrow();
    let stored = stored.as_ref().unwrap();
    let outlook = stored
        .conversation
        .iter()
        .filter_map(|message| message.data_envelope.as_ref())
        .find(|envelope| envelope.envelope_id == "outlook-envelope-1")
        .unwrap();
    assert_eq!(
        outlook.provenance.source_envelope_ids,
        vec!["docx-envelope-1"]
    );
    assert_eq!(stored.conversation_id, "conv");
}

#[test]
fn scheduled_permission_pause_saves_exact_request_without_executing_remaining_calls() {
    for bytes in [1024 * 1024, 2 * 1024 * 1024] {
        std::thread::Builder::new()
            .stack_size(bytes)
            .spawn(|| {
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap()
                    .block_on(exercise_scheduled_permission_pause());
            })
            .unwrap()
            .join()
            .unwrap();
    }
}

async fn exercise_scheduled_permission_pause() {
    use crate::dynamic_run::{
        GrantRequestItem, PERMISSION_REQUEST_SCHEMA_VERSION, PermissionRequest,
        PermissionRequestState,
    };
    let store = MemSession::default();
    let model = ScriptModel {
        turns: RefCell::new(Default::default()),
        requests: Rc::new(RefCell::new(vec![])),
    };
    let tools = RecordingTools {
        calls: Rc::new(RefCell::new(vec![])),
        reply: "must not execute".into(),
    };
    let clock = || "2026-06-20T00:00:01Z".to_string();
    let registry = vec![];
    let loop_deps = deps(&store, &model, &tools, &registry, &clock);
    let mut session = PersistedAgentSession::new("run", "actor", "device", 1, scope(), &clock());
    session.input_revision = 1;
    session.turn_state = TurnState::Running;
    session.trigger_origin = crate::session::TriggerOrigin::ScheduledTask;
    let original = ToolCall {
        id: "first".into(),
        name: "system_read_info".into(),
        arguments_json: "{ \n }".into(),
    };
    let remaining = ToolCall {
        id: "second".into(),
        ..original.clone()
    };
    let mut proposal = ChatMessage::text("proposal", ChatRole::Assistant, "");
    proposal.tool_calls = vec![original.to_ref(), remaining.to_ref()];
    session.conversation.push(proposal);
    let resolved =
        crate::ui_model_ids::resolve_session_call_with_context(&original, &session, 0, None)
            .unwrap();
    assert_ne!(original.arguments_json, resolved.arguments_json);
    let request = PermissionRequest {
        input_source: None,
        schema_version: PERMISSION_REQUEST_SCHEMA_VERSION,
        request_id: "request-1".into(),
        input_revision: 1,
        state: PermissionRequestState::Pending,
        created_at: clock(),
        items: vec![GrantRequestItem {
            item_id: original.id.clone(),
            provider_id: "device".into(),
            tool_name: original.name.clone(),
            expected_effect: desk_agent_protocol::capability_provider::CapabilityEffect::ReadDevice,
            resource_scope: vec!["device:1".into()],
            operation_scope: vec!["observe".into()],
            export_destinations: vec![],
            canonical_input_json: Some("{}".into()),
            canonical_input_digest_sha256: Some(format!("{:x}", Sha256::digest(b"{}"))),
            command_confirmation: None,
            selected_device_target: None,
            launch_confirmation: None,
            skill_materialize_confirmation: None,
            suggested_max_uses: 1,
            reason: "Approve this exact read".into(),
        }],
        group: None,
    };
    let mut serial = 0;
    let mut mint = || {
        serial += 1;
        format!("result-{serial}")
    };
    let recorder = std::sync::Arc::new(tool_input_metrics::Recorder::default());
    let observation_batch = tool_input_metrics::observed(
        &original,
        recorder.clone(),
        read_tool(&original.name, Capability::SystemReadInfo).spec,
    );
    let observation = observation_batch.input(0);
    let initial_events = recorder.0.lock().unwrap().len();
    for mode in 0..8 {
        let mut invalid_session = session.clone();
        let mut invalid_request = request.clone();
        let mut invalid_call = resolved.clone();
        match mode {
            0 => invalid_session
                .conversation
                .push(invalid_session.conversation[0].clone()),
            1 => invalid_request.input_revision += 1,
            2 => invalid_request.items[0].suggested_max_uses = 2,
            3 => invalid_session.permission_requests.push(request.clone()),
            4 => invalid_call.arguments_json = r#"{"changed":true}"#.into(),
            5 => invalid_call.name = "system_list_processes".into(),
            // Changed arguments now fail on the canonical binding, not on a
            // re-check of the in-process resolution.
            6 => invalid_session.conversation[0].role = ChatRole::User,
            _ => {
                let mut other = ChatMessage::text("other", ChatRole::Assistant, "");
                other.tool_calls = vec![crate::chat::ToolCallRef {
                    id: original.id.clone(),
                    name: "system_list_processes".into(),
                    arguments_json: "{}".into(),
                }];
                invalid_session.conversation.push(other);
            }
        }
        let before = invalid_session.clone();
        assert!(
            task_permission::pause(
                &loop_deps,
                &mut invalid_session,
                &invalid_call,
                &[],
                invalid_request,
                &mut mint,
                &mut NullTurnSink,
                &observation,
                &[],
            )
            .await
            .is_err()
        );
        assert_eq!(invalid_session, before);
        assert!(store.inner.borrow().is_none());
        assert_eq!(recorder.0.lock().unwrap().len(), initial_events);
    }
    let failed_store = MemSession {
        fail_save_at: Some(1),
        ..Default::default()
    };
    let failed_deps = deps(&failed_store, &model, &tools, &registry, &clock);
    let mut unsaved = session.clone();
    let before = unsaved.clone();
    assert!(
        task_permission::pause(
            &failed_deps,
            &mut unsaved,
            &resolved,
            &[],
            request.clone(),
            &mut mint,
            &mut NullTurnSink,
            &observation,
            &[],
        )
        .await
        .is_err()
    );
    assert_eq!(unsaved, before);
    assert!(failed_store.inner.borrow().is_none());
    assert_eq!(recorder.0.lock().unwrap().len(), initial_events);
    let outcome = task_permission::pause(
        &loop_deps,
        &mut session,
        &resolved,
        &[remaining],
        request.clone(),
        &mut mint,
        &mut NullTurnSink,
        &observation,
        &[],
    )
    .await
    .unwrap();
    assert!(
        matches!(outcome, LoopOutcome::PermissionRequested { request_id } if request_id == "request-1")
    );
    assert_eq!(
        crate::schedule::permission_wait::unfinished_pause(&session).as_deref(),
        Some("request-1")
    );
    assert_eq!(
        session.conversation[0].tool_calls[0].arguments_json,
        original.arguments_json
    );
    assert_eq!(
        store.inner.borrow().as_ref().unwrap().conversation[0].tool_calls[0].arguments_json,
        original.arguments_json
    );
    let mut changed = session.clone();
    changed.permission_requests[0].items[0].suggested_max_uses = 2;
    assert!(crate::schedule::permission_wait::unfinished_pause(&changed).is_none());
    assert!(tools.calls.borrow().is_empty());
    {
        use crate::model_observability::{
            ObservationAlias, ObservationPayload, ObservationRelation, PermissionOutcome, Stage,
            StageOutcome,
        };
        let events = recorder.0.lock().unwrap();
        assert!(
            events
                .iter()
                .all(|event| matches!(&event.payload, ObservationPayload::Tool(_)))
        );
        let alias = ObservationAlias::permission_request("run", "request-1").unwrap();
        assert_eq!(
            events
                .iter()
                .filter(|event| event.relation == Some(ObservationRelation::Bind(alias.clone())))
                .count(),
            1
        );
        let ObservationPayload::Tool(tool) = &events.last().unwrap().payload else {
            panic!("tool required")
        };
        assert_eq!(tool.permission, PermissionOutcome::Waiting);
        assert_eq!(
            tool.stages.get(&Stage::Dispatch),
            Some(&StageOutcome::NotReached)
        );
        let encoded = serde_json::to_string(&*events).unwrap();
        for private in [
            "Approve this exact read",
            "device:1",
            "canonical_input_json",
            "input_digest_sha256",
        ] {
            assert!(!encoded.contains(private));
        }
    }
    assert!(session.unclosed_tool_call_ids().is_empty());
    assert_eq!(session.permission_requests, vec![request]);
    assert_eq!(
        store.inner.borrow().as_ref().unwrap().permission_requests,
        session.permission_requests
    );
    // The call is held without a result, as a main conversation call is, so
    // an approval releases it for the server to run.
    assert!(
        !session
            .conversation
            .iter()
            .any(|message| message.tool_call_id.as_deref() == Some("first"))
    );
    assert_eq!(
        session
            .awaiting_permission
            .as_ref()
            .map(|waiting| (waiting.tool_call_id.as_str(), waiting.request_id.as_str())),
        Some(("first", "request-1"))
    );
}

mod background_concurrency;
mod background_services;

#[tokio::test]
async fn reasoning_display_is_saved_for_tool_turns_and_final_answers() {
    let sess = MemSession::default();
    let mut first = tool_use_args("call", "sysinfo", "{}");
    first.provider_meta.display_reasoning = Some("Inspect the device first.".into());
    let mut final_turn = answer("all good");
    final_turn.provider_meta.display_reasoning =
        Some("The returned evidence is sufficient.".into());
    let model = ScriptModel {
        turns: RefCell::new([first, final_turn].into()),
        requests: Rc::new(RefCell::new(vec![])),
    };
    let tools = RecordingTools {
        calls: Rc::new(RefCell::new(vec![])),
        reply: "ok".into(),
    };
    let registry = vec![read_tool("sysinfo", Capability::SystemReadInfo)];
    let clock = || "2026-06-20T00:00:01Z".to_string();
    let mut sink = Collector(Rc::new(RefCell::new(String::new())));
    let result = run_agent_turn(
        &deps(&sess, &model, &tools, &registry, &clock),
        claim(),
        ChatMessage::text("user", ChatRole::User, "check"),
        &mut sink,
    )
    .await
    .unwrap();
    assert_eq!(result, LoopOutcome::Answered("all good".into()));
    let session = sess.inner.borrow();
    let reasoning = session
        .as_ref()
        .unwrap()
        .conversation
        .iter()
        .filter_map(|message| message.reasoning.as_deref())
        .collect::<Vec<_>>();
    assert_eq!(
        reasoning,
        [
            "Inspect the device first.",
            "The returned evidence is sufficient."
        ]
    );
    assert!(!sink.0.borrow().contains("Inspect the device first."));
}

mod ui_model_ids;

#[tokio::test]
async fn personal_agent_rejects_a_mixed_forget_batch_before_dispatching_its_other_tools() {
    let store = MemSession {
        data_access: Some(crate::ai_agent::data_access::AgentDataToolAccess {
            settings: Default::default(),
            policy_revision: 1,
            memory_state_generation: 1,
            control_generation: 1,
        }),
        ..Default::default()
    };
    let params = claim();
    let mut session = crate::ai_agent::test_support::personal_session(
        &params.actor_id,
        &params.conversation_id,
        &params.device_id,
    );
    session.scope_snapshot = params.current_pdp_scope.clone();
    *store.inner.borrow_mut() = Some(session);
    let mut batch = tool_use_args(
        "forget-call",
        crate::tool_names::MEMORY_MANAGE,
        r#"{"operation":"forget","memory_id":"memory-1","expected_revision":1}"#,
    );
    batch.tool_calls.push(ToolCall {
        id: "ordinary-read".into(),
        name: "sysinfo".into(),
        arguments_json: "{}".into(),
    });
    let model = ScriptModel {
        turns: RefCell::new([batch, answer("rejected together")].into()),
        requests: Rc::new(RefCell::new(Vec::new())),
    };
    let calls = Rc::new(RefCell::new(Vec::new()));
    let tools = RecordingTools {
        calls: calls.clone(),
        reply: "unused".into(),
    };
    let registry = vec![read_tool("sysinfo", Capability::SystemReadInfo)];
    let clock = || "2026-10-22T00:00:01Z".into();
    let result = run_agent_turn(
        &deps(&store, &model, &tools, &registry, &clock),
        params,
        ChatMessage::text("owner-input", ChatRole::User, "forget the saved preference"),
        &mut NullTurnSink,
    )
    .await
    .unwrap();
    assert_eq!(result, LoopOutcome::Answered("rejected together".into()));
    assert!(calls.borrow().is_empty());
    let persisted = store.inner.borrow();
    let persisted = persisted.as_ref().unwrap();
    assert!(persisted.unclosed_tool_call_ids().is_empty());
    for id in ["forget-call", "ordinary-read"] {
        let result = persisted
            .conversation
            .iter()
            .find(|message| message.tool_call_id.as_deref() == Some(id))
            .unwrap();
        assert_eq!(result.tool_ok, Some(false));
        assert!(result.text.contains("Forget must be the only operation"));
    }
}

fn exercise_g1_compaction_and_recall_pipeline() {
    use crate::chat::{ChatMessage, OwnerInputKind, ToolCall, ToolCallRef};
    use crate::conversation_attachment::model_read::{ReadReceipt, settle_covered};
    use crate::conversation_history::{HistoryPage, load_history_page_bounded};
    use crate::dynamic_run::{
        TASK_STATUS_PROJECTION_SCHEMA_VERSION, TaskStatus, TaskStatusItem, TaskStatusProjection,
    };
    use crate::model_context::{
        CONTEXT_SUMMARY_PROMPT_VERSION, CONTEXT_SUMMARY_SCHEMA_VERSION, CompressorProvenanceV1,
        ContextBuildPlan, PinnedContextPolicy, apply_validated_checkpoint,
        parse_validated_context_summary, plan_model_context,
    };
    use crate::model_egress::ModelEgressPolicy;
    use crate::model_profile::WireProtocol;
    use crate::replay::{ProviderReplayEnvelope, ReplayCodec, ReplayDisposition, SourceContextKey};
    use crate::session::{ActionIdentity, ExecutionState, WorkKind};
    use desk_agent_protocol::data_lineage::{DestinationIdentity, Sensitivity};
    use desk_agent_protocol::exec::ExecRunMode;
    use std::collections::BTreeSet;

    const BUDGET_BYTES: usize = 64_000;
    const OVERHEAD_BYTES: usize = 6_000;

    let dest = DestinationIdentity::Model {
        connection_id: "deepseek-gw".into(),
        connection_revision: 1,
        model_id: "deepseek-reasoner".into(),
        profile_revision: 1,
    };
    let source = SourceContextKey::derive(
        WireProtocol::OpenAiChatCompletions,
        "deepseek-gw",
        "deepseek-reasoner",
        "deepseek",
    );
    let mut policy = PinnedContextPolicy::checkpoint_summary(source.clone(), 1, BUDGET_BYTES, 1)
        .unwrap()
        .with_request_overhead_tokens(OVERHEAD_BYTES)
        .unwrap();
    policy.preserve_history = true;

    let egress = ModelEgressPolicy {
        destination: dest.clone(),
        selected_source_tools: BTreeSet::new(),
        export_authorization_id: "g1-send".into(),
        now_unix_ms: 10_000,
        byte_cap: crate::sink_authorizer::MAX_SINK_BYTES,
        permission_resume: false,
    };

    let mut session = PersistedAgentSession::new(
        "conv-g1",
        "actor-1",
        "dev-1",
        1,
        scope(),
        "2026-12-09T00:00:00Z",
    );
    session.surface = crate::session::AgentSessionSurface::AiAgent;
    session.input_revision = 4;
    session.latest_input_seq = 4;
    session.focus_epoch.input_revision = 4;
    session.focus_epoch.task_status_input_revision = Some(4);
    session.capability_disclosure.focus_input_revision = 4;

    let make_owner = |id: &str, text: String| {
        crate::model_message_labels::model_bound_user_message(id.into(), text, dest.clone())
            .unwrap()
    };

    // Multi-turn DeepSeek accident shape (~285 KB raw history > 256,000 B window):
    // 4 owner inputs, 1 GoalFollowUp, large tool batches with DeepSeek reasoning
    // replay, an inline screenshot, an unreleased attachment page, and an active
    // background command.
    session.conversation.push(make_owner(
        "u-1",
        "Investigate high CPU and disk I/O".into(),
    ));
    for step in 1..=6usize {
        let call_id = format!("call-{step}");
        let mut assistant = ChatMessage::agent_tool_calls_with_replay(
            format!("a-call-{step}"),
            "",
            vec![ToolCallRef {
                id: call_id.clone(),
                name: "command_run".into(),
                arguments_json: r#"{"command":"ps aux"}"#.into(),
            }],
            ReplayDisposition::Present {
                envelope: ProviderReplayEnvelope::new(
                    ReplayCodec::OpenAiReasoningContent,
                    source.clone(),
                    serde_json::json!(format!("reasoning step {step} {}", "r".repeat(6_000))),
                ),
            },
        );
        let call_env = crate::model_message_labels::model_bound_user_message(
            format!("env-call-{step}"),
            "m".repeat(
                crate::model_egress::message_content_bytes(&assistant)
                    .unwrap()
                    .len(),
            ),
            dest.clone(),
        )
        .unwrap()
        .data_envelope
        .unwrap();
        assistant.set_label(Some(call_env));
        let mut tool = ChatMessage::tool_result(
            format!("t-res-{step}"),
            &call_id,
            format!("step {step} output {}", "x".repeat(55_000)),
        );
        tool.tool_ok = Some(step != 3);
        let mut tool_env = crate::model_message_labels::model_bound_user_message(
            format!("t-res-{step}"),
            tool.text.clone(),
            dest.clone(),
        )
        .unwrap()
        .data_envelope
        .unwrap();
        tool_env.provenance.source_tool_name = "command_run".into();
        tool_env.sensitivity = Sensitivity::Sensitive;
        tool.set_label(Some(tool_env));
        if step == 4 {
            tool.attachment_read = Some(Box::new(ReadReceipt {
                input: serde_json::from_value(serde_json::json!({"attachment_id":"att-1"}))
                    .unwrap(),
                projection_version: 2,
                body_bytes: tool.text.len(),
                original_envelope: tool.data_envelope.clone(),
                consumed: false,
                released: false,
            }));
        }
        if step == 6 {
            tool.background_task_id = Some("req-bg-6".into());
        }
        session.conversation.push(assistant);
        session.conversation.push(tool);
        if step == 2 {
            session
                .conversation
                .push(make_owner("u-2", "Also check nginx error logs".into()));
        } else if step == 4 {
            let mut followup = make_owner("u-goal-followup", "Yes, continue".into());
            followup.owner_input_kind = Some(OwnerInputKind::GoalFollowUp);
            session.conversation.push(followup);
            session
                .conversation
                .push(make_owner("u-3", "Compare memory usage as well".into()));
        }
    }
    session
        .conversation
        .push(make_owner("u-4", "Summarize root cause now".into()));
    session.execution_state = ExecutionState::Executing {
        action: ActionIdentity::new(6, "req-bg-6", "exec-bg-6", WorkKind::AgentExec),
        run_mode: ExecRunMode::Background,
    };
    session.task_status_projection = Some(TaskStatusProjection {
        schema_version: TASK_STATUS_PROJECTION_SCHEMA_VERSION,
        revision: 2,
        items: vec![TaskStatusItem {
            item_id: "t1".into(),
            description: "Inspect CPU and logs".into(),
            status: TaskStatus::InProgress,
            note: None,
            last_updated_step_id: "s2".into(),
            item_id_source_message_id: None,
            description_source_message_id: None,
            note_source_message_id: None,
        }],
        updated_at: "2026-12-09T00:05:00Z".into(),
    });

    // Save + decode round-trip under schema v52 / state v3.
    let encoded = session.encode_json_for_storage().unwrap();
    let mut session = PersistedAgentSession::decode_json(&encoded).unwrap();
    assert_eq!(
        session.conversation_schema_version,
        crate::session::CONVERSATION_SCHEMA_VERSION
    );

    // Plan whole-replacement single-call compression; oldest groups drop so the
    // compression input fits <= 256,000 B.
    let ContextBuildPlan::NeedsCompression(plan) = plan_model_context(
        &session.conversation,
        &session.model_context_state,
        &policy,
        session.version,
    )
    .unwrap() else {
        panic!("expected single-call compression for 285 KB DeepSeek history");
    };
    assert!(plan.summary_omitted_through_message_id.is_some());
    assert!(
        crate::token_estimate::estimate_text_tokens(&plan.input_canonical_json) <= BUDGET_BYTES
    );
    let cited = plan
        .input
        .summarize_only_range
        .allowed_source_message_ids
        .last()
        .unwrap()
        .clone();
    let raw_summary = serde_json::json!({
        "goals": [{"text": "Investigate CPU, nginx logs, and memory usage", "source_message_ids": [cited]}],
        "historical_constraints": [],
        "reported_observations": [],
        "completed_actions": [],
        "unresolved_questions": [],
        "next_steps": [],
        "important_identifiers": [],
        "omitted_evidence": []
    })
    .to_string();
    let validated = parse_validated_context_summary(
        &raw_summary,
        &plan,
        CompressorProvenanceV1 {
            source_context_key: source.as_str().to_string(),
            connection_revision: 1,
            model_profile_revision: 1,
            prompt_version: CONTEXT_SUMMARY_PROMPT_VERSION.into(),
            schema_version: CONTEXT_SUMMARY_SCHEMA_VERSION,
            provider_call_key: "a".repeat(64),
            created_at: "2026-12-09T00:06:00Z".into(),
            created_turn_id: "turn-g1".into(),
        },
    )
    .unwrap();
    let (next_state, view, _) = apply_validated_checkpoint(
        &plan,
        validated,
        &session.conversation,
        &session.model_context_state,
        session.version,
    )
    .unwrap();
    let cp = next_state.checkpoint_for_key(&view.policy_key).unwrap();

    // Pre-commit rehearsal with load_conversation_history tool + anchors + work_state.
    let mut preview_refs = session.ui_references.clone();
    let mut template = ModelRequest::text_only(
        vec![ChatMessage::public_system("sys", "You are an AI agent.")],
        crate::prompt::ResponseFormatSpec::None,
    );
    template.tools = crate::conversation_history::conversation_history_tool_registry()
        .into_iter()
        .map(|t| t.spec)
        .collect();
    let anchors =
        select_context_request_anchors(&template, &view, &session, policy.history_context_tokens())
            .unwrap();
    crate::work_state::observe_handoff_aliases(&mut preview_refs, Some(cp), &anchors.omitted_ids)
        .unwrap();
    template.ui_references = Some(preview_refs.clone());
    let rehearsed = assemble_context_request(
        &template,
        &view,
        &session,
        Some(cp),
        &preview_refs,
        &Default::default(),
        10_000,
        policy.history_context_tokens(),
    )
    .unwrap()
    .request;
    let total_cost: usize = rehearsed
        .messages
        .iter()
        .map(crate::trim::model_context_cost)
        .sum::<usize>()
        + OVERHEAD_BYTES;
    assert!(
        total_cost <= BUDGET_BYTES,
        "post-compaction first request exceeded 256,000 B: {total_cost}"
    );
    assert!(rehearsed.authorization_history.is_some());
    assert!(
        rehearsed
            .messages
            .iter()
            .any(|m| m.text.contains("Compaction handoff (generation 1)"))
    );
    assert!(
        !rehearsed
            .messages
            .iter()
            .any(|m| m.message_id == "u-goal-followup")
    );

    // Commit checkpoint + settle covered attachment pages + register aliases + save/reload.
    let settled = settle_covered(
        &mut session.conversation,
        &plan.covered_from_message_id,
        &plan.covered_through_message_id,
    )
    .unwrap();
    assert_eq!(settled, 1);
    session.model_context_state = next_state;
    session.observe_references().unwrap();
    let active_cp = session
        .model_context_state
        .checkpoint_for_key(&view.policy_key)
        .cloned()
        .unwrap();
    crate::work_state::observe_handoff_aliases(
        &mut session.ui_references,
        Some(&active_cp),
        &anchors.omitted_ids,
    )
    .unwrap();

    let saved = session.encode_json_for_storage().unwrap();
    let mut reloaded = PersistedAgentSession::decode_json(&saved).unwrap();
    assert!(reloaded.is_checkpoint_covered("t-res-6"));
    let settled_page = reloaded
        .conversation
        .iter()
        .find(|m| m.message_id == "t-res-4")
        .unwrap();
    assert!(settled_page.attachment_read.as_ref().unwrap().released);

    // Post-checkpoint late background completion (A3 append + A7 authorization_history egress).
    let mut late_env = crate::model_message_labels::model_bound_user_message(
        "evt-bg-6".into(),
        "bg done".into(),
        dest.clone(),
    )
    .unwrap()
    .data_envelope
    .unwrap();
    late_env.provenance.source_tool_name = "command_run".into();
    late_env.allowed_destinations.clear();
    assert!(reloaded.apply_completion_with_envelope(
        "evt-bg-6",
        "exec-bg-6",
        "call-6",
        "req-bg-6",
        "bg done",
        Some(late_env),
        crate::seam::ToolOutputFormat::Text,
        Default::default(),
        "2026-12-09T00:07:00Z",
    ));
    let ContextBuildPlan::Ready(after_late) = plan_model_context(
        &reloaded.conversation,
        &reloaded.model_context_state,
        &policy,
        reloaded.version + 1,
    )
    .unwrap() else {
        panic!("reloaded checkpoint must remain Ready after late completion append");
    };
    let after_req = assemble_context_request(
        &template,
        &after_late.view,
        &reloaded,
        Some(&active_cp),
        &reloaded.ui_references,
        &Default::default(),
        10_000,
        policy.history_context_tokens(),
    )
    .unwrap()
    .request;
    // Authorize the late UntrustedOutput against full authorization_history.
    let late_msg = after_req
        .messages
        .iter()
        .find(|m| m.message_id == "evt-bg-6")
        .unwrap()
        .clone();
    let mut check_req =
        ModelRequest::text_only(vec![late_msg], crate::prompt::ResponseFormatSpec::None);
    check_req.authorization_history = after_req.authorization_history.clone();
    egress.authorize_request(check_req).unwrap();

    // Strict msgN alias recall via around_message_id + rejection of raw native ID & post-checkpoint ID.
    let omitted_id = active_cp
        .summary_omitted_through_message_id
        .as_deref()
        .unwrap();
    let omitted_alias = reloaded
        .ui_references
        .message_alias(omitted_id)
        .unwrap()
        .to_owned();
    let recall_call = ToolCall {
        id: "recall-1".into(),
        name: crate::tool_names::CONVERSATION_LOAD_HISTORY.into(),
        arguments_json:
            serde_json::json!({ "around_message_id": omitted_alias, "limit": 4, "max_bytes":8192 })
                .to_string(),
    };
    let (expanded, _) = reloaded.ui_references.expand_call(&recall_call).unwrap();
    let recall_ctx = crate::conversation_history::HistoryLoadContext {
        call_id: &expanded.id,
        ..Default::default()
    };
    let recalled = load_history_page_bounded(
        &expanded,
        &reloaded.conversation,
        Some(&egress),
        Some(&active_cp.covered_through_message_id),
        &recall_ctx,
        10_000,
    )
    .unwrap();
    let page: HistoryPage = serde_json::from_str(&recalled.content).unwrap();
    assert!(
        !page.messages.is_empty()
            && page
                .messages
                .iter()
                .all(|m| m.role == "user" || m.role == "assistant")
            && page
                .messages
                .iter()
                .any(|m| m.message_id == "u-0" || m.message_id == "u-1")
    );

    // Raw native ID rejected by strict msgN expansion.
    let raw_call = ToolCall {
        id: "recall-raw".into(),
        name: crate::tool_names::CONVERSATION_LOAD_HISTORY.into(),
        arguments_json: serde_json::json!({ "around_message_id": omitted_id }).to_string(),
    };
    assert!(reloaded.ui_references.expand_call(&raw_call).is_err());

    // Post-checkpoint message rejected with "already in your context".
    let post_call = ToolCall {
        id: "recall-post".into(),
        name: crate::tool_names::CONVERSATION_LOAD_HISTORY.into(),
        arguments_json: r#"{"around_message_id":"evt-bg-6"}"#.into(),
    };
    let post_ctx = crate::conversation_history::HistoryLoadContext {
        call_id: &post_call.id,
        ..Default::default()
    };
    let err = load_history_page_bounded(
        &post_call,
        &reloaded.conversation,
        Some(&egress),
        Some(&active_cp.covered_through_message_id),
        &post_ctx,
        10_000,
    )
    .unwrap_err();
    assert!(err.message.contains("already in your context"));
}

#[test]
fn g1_256kb_deepseek_accident_shape_single_call_compaction_fits() {
    exercise_g1_compaction_and_recall_pipeline();
}

#[test]
fn compaction_rehearsal_save_reload_and_recall_fit_small_stacks() {
    for bytes in [1024 * 1024, 2 * 1024 * 1024] {
        std::thread::Builder::new()
            .stack_size(bytes)
            .spawn(exercise_g1_compaction_and_recall_pipeline)
            .unwrap()
            .join()
            .unwrap();
    }
}

fn exercise_p2b_pending_events_compaction_recall_and_clear() {
    use crate::conversation_history::HistoryPage;
    use crate::model_context::{
        CompressorProvenanceV1, ContextBuildPlan, PinnedContextPolicy, apply_validated_checkpoint,
        parse_validated_context_summary, plan_model_context,
    };
    use crate::model_egress::ModelEgressPolicy;
    use crate::model_profile::WireProtocol;
    use crate::replay::SourceContextKey;
    use crate::session::{PendingAutoTrigger, PendingModelEventKind, TriggerBinding};
    use desk_agent_protocol::data_lineage::DestinationIdentity;
    use std::collections::BTreeSet;

    let dest = DestinationIdentity::Model {
        connection_id: "gw-p2b".into(),
        connection_revision: 1,
        model_id: "gpt-p2b".into(),
        profile_revision: 1,
    };
    let source = SourceContextKey::derive(
        WireProtocol::OpenAiChatCompletions,
        "gw-p2b",
        "gpt-p2b",
        "openai",
    );
    let policy = PinnedContextPolicy::checkpoint_summary(source.clone(), 1, 256_000, 1)
        .unwrap()
        .with_request_overhead_tokens(2_000)
        .unwrap();
    let egress = ModelEgressPolicy {
        destination: dest.clone(),
        selected_source_tools: BTreeSet::new(),
        export_authorization_id: "p2b-send".into(),
        now_unix_ms: 10_000,
        byte_cap: crate::sink_authorizer::MAX_SINK_BYTES,
        permission_resume: false,
    };

    let mut session = PersistedAgentSession::new(
        "conv-p2b",
        "actor-1",
        "dev-1",
        1,
        scope(),
        "2026-12-09T00:00:00Z",
    );
    session.surface = crate::session::AgentSessionSurface::AiAgent;
    let make_owner = |id: &str, text: String| {
        crate::model_message_labels::model_bound_user_message(id.into(), text, dest.clone())
            .unwrap()
    };

    // Populate > 260 messages so `recycle_records` pressure runs, while a subagent notification,
    // a goal ready event, and an auto-trigger sit before the checkpoint boundary.
    session
        .conversation
        .push(make_owner("u-0", "initial request".into()));
    let mut sub_evt = make_owner("evt-sub-p2b", "subagent reported log lines".into());
    sub_evt.role = ChatRole::SystemEvent;
    session.append_subagent_notification(sub_evt);

    let mut auto_evt = make_owner("evt-auto-p2b", "background exec exited 0".into());
    auto_evt.role = ChatRole::UntrustedOutput;
    session.conversation.push(auto_evt);
    session.record_pending_model_event("evt-auto-p2b", PendingModelEventKind::GoalReadyEvent);
    session.add_pending_auto_trigger(PendingAutoTrigger {
        work_id: 1,
        event_id: "evt-auto-p2b".into(),
        kind: crate::session::WorkKind::AgentExec,
        execution_id: "exec-p2b".into(),
        tool_call_id: "call-p2b".into(),
        chain_id: session.chain_id.clone(),
        since: "2026-12-09T00:00:01Z".into(),
        binding: TriggerBinding::for_session(&session, crate::session::WorkKind::AgentExec),
    });
    let wait = crate::subagent::wait::SubAgentWait {
        wait_id: "wait-p2b".into(),
        tool_call_id: "call-wait-p2b".into(),
        result_message_id: "wait-res-p2b".into(),
        target: crate::subagent::wait::WaitTarget::Updates {
            task_ids: vec!["child-1".into()],
        },
    };
    let issuing_env = make_owner("a-wait-p2b-lbl", "wait".into())
        .data_envelope
        .unwrap();
    session.conversation.push(ChatMessage::agent_tool_calls(
        "a-wait-p2b",
        "",
        vec![crate::chat::ToolCallRef {
            id: "call-wait-p2b".into(),
            name: crate::tool_names::SUBAGENT_WAIT.into(),
            arguments_json: "{}".into(),
        }],
    ));
    let wait_msg = crate::subagent::wait::pending_receipt(
        &wait,
        crate::tool_names::SUBAGENT_WAIT,
        &issuing_env,
    )
    .unwrap();
    session.conversation.push(wait_msg);
    session.conversation.push(ChatMessage::text(
        "a-wait-done-p2b",
        ChatRole::Assistant,
        "waiting",
    ));
    for i in 1..=265 {
        session
            .conversation
            .push(make_owner(&format!("u-{i}"), "fill ".repeat(120)));
        session.conversation.push(ChatMessage::text(
            format!("a-{i}"),
            ChatRole::Assistant,
            "ok",
        ));
    }
    session.subagent_wait = Some(wait);

    let plan = match plan_model_context(
        &session.conversation,
        &session.model_context_state,
        &policy,
        session.version,
    )
    .unwrap()
    {
        ContextBuildPlan::NeedsCompression(plan) => plan,
        ContextBuildPlan::Ready(_) | ContextBuildPlan::NeedsFloorReconciliation(_) => {
            panic!("expected compaction over 265 messages")
        }
    };
    let cited = plan
        .input
        .summarize_only_range
        .allowed_source_message_ids
        .last()
        .unwrap()
        .clone();
    let summary_json = serde_json::json!({
        "goals": [{"text": "Earlier user requests and events were compacted.", "source_message_ids": [cited]}],
        "historical_constraints": [],
        "reported_observations": [],
        "completed_actions": [],
        "unresolved_questions": [],
        "next_steps": [],
        "important_identifiers": [],
        "omitted_evidence": []
    })
    .to_string();
    let validated = parse_validated_context_summary(
        &summary_json,
        &plan,
        CompressorProvenanceV1::for_call(
            &policy,
            1,
            "b".repeat(64),
            "2026-12-09T00:05:00Z",
            "turn-p2b",
        ),
    )
    .unwrap();
    let (next_state, _, _) = apply_validated_checkpoint(
        &plan,
        validated,
        &session.conversation,
        &session.model_context_state,
        session.version,
    )
    .unwrap();
    session.model_context_state = next_state;
    // Now that wait-res-p2b is covered by the checkpoint, resolving the wait records SubagentWaitResolved.
    crate::subagent::wait::resolve(&mut session, crate::subagent::wait::WaitStatus::Ready).unwrap();
    assert!(
        session
            .pending_model_events
            .iter()
            .any(|e| e.message_id == "wait-p2b-resolved"
                && e.kind == PendingModelEventKind::SubagentWaitResolved)
    );
    session.observe_references().unwrap();
    let active_cp = session
        .model_context_state
        .checkpoint_for_key(&policy.key())
        .cloned()
        .unwrap();
    crate::work_state::observe_pending_event_aliases(
        &mut session.ui_references,
        &session.pending_model_events,
        &session.pending_auto_triggers,
    )
    .unwrap();

    // Persistence round-trip triggers `retain_sources` / `recycle_records`; protected_references must preserve event msgN aliases.
    let encoded = session.encode_json_for_storage().unwrap();
    let mut reloaded = PersistedAgentSession::decode_json(&encoded).unwrap();
    let sub_alias = reloaded
        .ui_references
        .message_alias("evt-sub-p2b")
        .expect("evt-sub-p2b msgN must survive recycle_records")
        .to_owned();
    let auto_alias = reloaded
        .ui_references
        .message_alias("evt-auto-p2b")
        .expect("evt-auto-p2b msgN must survive recycle_records")
        .to_owned();

    let ContextBuildPlan::Ready(ready) = plan_model_context(
        &reloaded.conversation,
        &reloaded.model_context_state,
        &policy,
        reloaded.version,
    )
    .unwrap() else {
        panic!("expected Ready after checkpoint");
    };
    let template = ModelRequest::text_only(Vec::new(), crate::prompt::ResponseFormatSpec::None);
    let assembled = assemble_context_request(
        &template,
        &ready.view,
        &reloaded,
        Some(&active_cp),
        &reloaded.ui_references,
        &BTreeSet::new(),
        10_000,
        policy.history_context_tokens(),
    )
    .unwrap();
    assert!(
        assembled
            .shown_pending_event_ids
            .iter()
            .any(|id| id == "evt-sub-p2b")
    );
    assert!(
        assembled
            .shown_pending_event_ids
            .iter()
            .any(|id| id == "evt-auto-p2b")
    );
    let ws_msg = assembled
        .request
        .messages
        .iter()
        .find(|m| m.message_id.starts_with("runtime-work-state-"))
        .expect("work_state message");
    assert!(ws_msg.text.contains(&sub_alias));
    assert!(ws_msg.text.contains(&auto_alias));

    // Simulate model invoking tools while only work_state listed evt-auto-p2b:
    // pending_model_events clears shown events, while pending_auto_triggers keeps evt-auto-p2b until body/recalled or turn end.
    let mut invoke_req_ids: HashSet<String> = assembled
        .request
        .messages
        .iter()
        .map(|m| m.message_id.clone())
        .collect();
    let mut invoke_session = reloaded.clone();
    super::phases::reconcile_seen_events_on_save(
        &mut invoke_session,
        &invoke_req_ids,
        &HashSet::new(),
        &assembled.shown_pending_event_ids,
        false,
    );
    assert!(
        !invoke_session
            .pending_model_events
            .iter()
            .any(|e| e.message_id == "evt-sub-p2b")
    );
    assert_eq!(invoke_session.pending_auto_triggers.len(), 1);

    // Simulate history recall page returning evt-sub-p2b and evt-auto-p2b with an unrelated next_before_message_id u-0:
    // collect_recalled_history_ids must include u-only-recalled, NOT next_before_message_id!
    let fake_page = HistoryPage {
        messages: vec![crate::conversation_history::HistoryMessageProjection {
            message_id: "evt-sub-p2b".into(),
            role: "system_event".into(),
            text: "subagent reported log lines".into(),
            tool_calls: Vec::new(),
            tool_call_id: None,
            tool_name: None,
            tool_ok: None,
            kind: None,
            source: None,
        }],
        unavailable_count: 0,
        availability_notice: String::new(),
        has_more: true,
        next_before_message_id: Some("u-0".into()),
        remaining_calls: None,
    };
    let mut recall_tool_msg = ChatMessage::tool_result(
        "hist-recall-1",
        "call-recall-1",
        serde_json::to_string(&fake_page).unwrap(),
    );
    recall_tool_msg.tool_ok = Some(true);
    recall_tool_msg.data_envelope =
        crate::model_message_labels::conversation_history_result_envelope_from_envelopes(
            Some(&issuing_env),
            &[],
            "call-recall-1",
            &recall_tool_msg.text,
        )
        .unwrap();
    let mut failed_recall = ChatMessage::tool_result(
        "hist-err-1",
        "call-recall-err",
        serde_json::to_string(&fake_page).unwrap(),
    );
    failed_recall.tool_ok = Some(false);
    failed_recall.data_envelope = recall_tool_msg.data_envelope.clone();
    let msgs_for_collect = vec![recall_tool_msg.clone(), failed_recall];
    invoke_req_ids.insert("hist-recall-1".into());
    invoke_req_ids.insert("hist-err-1".into());
    let collected = super::phases::collect_recalled_history_ids(&msgs_for_collect, &invoke_req_ids);
    assert!(collected.contains("evt-sub-p2b"));
    assert!(
        !collected.contains("u-0"),
        "next_before_message_id must not be cleared"
    );

    // Also test real around_message_id lookup by expanded sub_alias through ModelEgressPolicy:
    let (expanded, _) = reloaded
        .ui_references
        .expand_call(&ToolCall {
            id: "h-sub".into(),
            name: crate::tool_names::CONVERSATION_LOAD_HISTORY.into(),
            arguments_json: serde_json::json!({ "around_message_id": sub_alias, "limit": 3 })
                .to_string(),
        })
        .unwrap();
    let recall_res = crate::conversation_history::load_history_page_bounded(
        &expanded,
        &reloaded.conversation,
        Some(&egress),
        Some(&active_cp.covered_through_message_id),
        &crate::conversation_history::HistoryLoadContext {
            call_id: &expanded.id,
            ..Default::default()
        },
        10_000,
    )
    .unwrap();
    let real_page: HistoryPage = serde_json::from_str(&recall_res.content).unwrap();
    assert!(
        real_page
            .messages
            .iter()
            .any(|m| m.message_id == "evt-sub-p2b")
    );

    // Turn-ending Answer / Refusal clears both pending_model_events and pending_auto_triggers using seen events.
    super::phases::reconcile_seen_events_on_save(
        &mut reloaded,
        &invoke_req_ids,
        &collected,
        &assembled.shown_pending_event_ids,
        true,
    );
    assert!(reloaded.pending_auto_triggers.is_empty());

    // Stop clears remaining pending_model_events too.
    reloaded.record_pending_model_event("evt-stop-p2b", PendingModelEventKind::GoalReadyEvent);
    crate::session::stop::stop_main_session(&mut reloaded, "2026-12-09T00:06:00Z").unwrap();
    assert!(reloaded.pending_model_events.is_empty());
}

#[test]
fn pending_events_compaction_recall_and_clear_fit_small_stacks() {
    for bytes in [1024 * 1024, 2 * 1024 * 1024] {
        std::thread::Builder::new()
            .stack_size(bytes)
            .spawn(exercise_p2b_pending_events_compaction_recall_and_clear)
            .unwrap()
            .join()
            .unwrap();
    }
}

#[tokio::test]
async fn read_conversation_attachment_exposed_only_with_real_attachment_sources() {
    let run_with_session = |session: PersistedAgentSession| async move {
        let sess = MemSession {
            inner: RefCell::new(Some(session)),
            ..Default::default()
        };
        let requests = Rc::new(RefCell::new(Vec::new()));
        let model = ScriptModel {
            turns: RefCell::new([answer("done")].into()),
            requests: requests.clone(),
        };
        let tools = RecordingTools {
            calls: Rc::new(RefCell::new(Vec::new())),
            reply: "unused".into(),
        };
        let reg = vec![
            read_tool("sysinfo", Capability::SystemReadInfo),
            crate::registry::RegisteredTool {
                spec: ToolSpec {
                    name: crate::tool_names::CONVERSATION_READ_ATTACHMENT.into(),
                    description: "read".into(),
                    parameters_schema: serde_json::json!({"type":"object"}),
                },
                required_device_capability: None,
                effect: ToolEffect::ConversationHistory,
            },
        ];
        let clock = || "2026-12-10T00:00:01Z".to_string();
        let outcome = run_agent_turn(
            &deps(&sess, &model, &tools, &reg, &clock),
            claim(),
            ChatMessage::text("cur", ChatRole::User, "hello"),
            &mut NullTurnSink,
        )
        .await
        .unwrap();
        assert_eq!(outcome, LoopOutcome::Answered("done".into()));
        let reqs = requests.borrow();
        reqs[0]
            .tools
            .iter()
            .any(|t| t.name == crate::tool_names::CONVERSATION_READ_ATTACHMENT)
    };

    let base = || {
        let mut s = PersistedAgentSession::new(
            "conv",
            "actor",
            "device",
            1,
            scope(),
            "2026-12-10T00:00:00Z",
        );
        s.adopt_client_metadata(None, AgentSessionSurface::Unknown);
        s
    };

    // 0) Empty session: read_conversation_attachment must NOT be exposed.
    assert!(!run_with_session(base()).await);

    // 1) owner_uploads present.
    let mut with_upload = base();
    with_upload
        .owner_uploads
        .push(crate::session::OwnerUploadRef {
            attachment_id: "att-upload".into(),
            message_id: "u1".into(),
            file_name: "app.log".into(),
            kind: crate::conversation_attachment::ContentKind::Text,
            media_type: "text/plain".into(),
            size_bytes: 128,
            line_count: Some(5),
            width: None,
            height: None,
        });
    assert!(run_with_session(with_upload).await);

    // 2) visual_evidence present.
    let mut with_visual = base();
    with_visual
        .visual_evidence
        .push(desk_agent_protocol::visual_evidence::VisualEvidenceFrame {
            frame_observation: None,
            schema_version: desk_agent_protocol::visual_evidence::VISUAL_EVIDENCE_SCHEMA_VERSION,
            evidence_id: "ev-1".into(),
            conversation_id: "conv".into(),
            focus_input_revision: 1,
            turn_id: "t1".into(),
            tool_call_id: "c1".into(),
            frame_id: "f1".into(),
            phase: desk_agent_protocol::visual_evidence::VisualEvidencePhase::Observation,
            status: desk_agent_protocol::visual_evidence::VisualEvidenceStatus::Available,
            captured_at_unix_ms: 100,
            expires_at_unix_ms: Some(200),
            device_id: "device".into(),
            display_summary: None,
            application_summary: None,
            content: None,
            digest_sha256: None,
            size_bytes: 3,
            media_type: Some("image/png".into()),
            preview_data_url: None,
        });
    assert!(run_with_session(with_visual).await);

    // 3) raw_result.slots / attachment_read present in conversation.
    let mut with_slot = base();
    with_slot.conversation.push(replayable_calls(
        "a-slot",
        "",
        vec![ToolCallRef {
            id: "tc-slot".into(),
            name: "command_run".into(),
            arguments_json: "{}".into(),
        }],
    ));
    let mut slot_msg = ChatMessage::tool_result("m-slot", "tc-slot", "externalized");
    slot_msg.raw_result = Some(Box::new(
        crate::conversation_attachment::delivery::RawResult {
            original_sha256: "a".repeat(64),
            original_envelope: None,
            restorable: false,
            template: None,
            slots: vec![crate::conversation_attachment::delivery::RawSlot {
                path: "/".into(),
                attachment_id: "att-raw-1".into(),
            }],
            envelope: None,
        },
    ));
    with_slot.conversation.push(slot_msg);
    assert!(run_with_session(with_slot).await);

    let mut with_read = base();
    with_read.conversation.push(replayable_calls(
        "a-read",
        "",
        vec![ToolCallRef {
            id: "tc-read".into(),
            name: crate::tool_names::CONVERSATION_READ_ATTACHMENT.into(),
            arguments_json: "{}".into(),
        }],
    ));
    let rr = crate::conversation_attachment::model_read::ReadReceipt {
        input: serde_json::from_value(serde_json::json!({"attachment_id":"att-r1"})).unwrap(),
        projection_version: 2,
        body_bytes: 4,
        original_envelope: None,
        consumed: true,
        released: true,
    };
    let released_text = serde_json::json!({"attachment_read": {
        "attachment_id": rr.input.attachment_id,
        "selection": rr.input,
        "body_bytes": rr.body_bytes,
        "notice": "This page was read earlier and its body was released. Read it again if needed. An evicted attachment or exhausted read budget prevents rereading."
    }})
    .to_string();
    let mut read_msg = ChatMessage::tool_result("m-read", "tc-read", released_text);
    read_msg.attachment_read = Some(Box::new(rr));
    with_read.conversation.push(read_msg);
    assert!(run_with_session(with_read).await);

    // 4) ui_references.has_attachment_aliases() alone.
    let mut with_alias = base();
    let mut tmp = ChatMessage::tool_result("m-att-ref", "tc-att-ref", "externalized");
    tmp.raw_result = Some(Box::new(
        crate::conversation_attachment::delivery::RawResult {
            original_sha256: "b".repeat(64),
            original_envelope: None,
            restorable: false,
            template: None,
            slots: vec![crate::conversation_attachment::delivery::RawSlot {
                path: "/".into(),
                attachment_id: "att-alias-1".into(),
            }],
            envelope: None,
        },
    ));
    with_alias.ui_references.observe(&[tmp]).unwrap();
    assert!(with_alias.ui_references.has_attachment_aliases());
    assert!(run_with_session(with_alias).await);
}

#[tokio::test]
async fn compaction_cas_failure_rolls_back_capability_disclosure_working_set() {
    use desk_agent_protocol::capability_provider::CapabilityBlockedReason;

    let providers = crate::ai_agent::ai_agent_provider_registry();
    let target = providers
        .capability_for_tool("browser_navigate")
        .expect("browser descriptor")
        .registered_tool();
    let sys_cap = providers
        .capability_for_tool("system_read_info")
        .expect("system_read_info descriptor");
    let inventory = providers
        .providers()
        .flat_map(|provider| {
            provider.capabilities.iter().map(|capability| {
                let ready = capability.tool_spec.name == target.name()
                    || capability.tool_spec.name == sys_cap.tool_spec.name;
                crate::capability_availability::CapabilityAvailability {
                    provider_id: provider.wire.provider_id.clone(),
                    capability_id: capability.wire.capability_id.clone(),
                    tool_name: capability.tool_spec.name.clone(),
                    compiled: true,
                    enabled: true,
                    connected: ready,
                    ready,
                    reason: (!ready).then_some(CapabilityBlockedReason::AdapterUnavailable),
                }
            })
        })
        .collect::<Vec<_>>();
    let mut existing = PersistedAgentSession::new(
        "conv",
        "actor",
        "device",
        1,
        scope(),
        "2026-09-03T00:00:00Z",
    );
    existing.surface = AgentSessionSurface::AiAgent;
    existing.input_revision = 1;
    existing.latest_input_seq = 1;
    existing.focus_epoch.input_revision = 1;
    existing.capability_disclosure.reset_for_input(1);
    existing
        .capability_disclosure
        .record_use(&["system_read_info".into()]);
    existing
        .capability_disclosure
        .record_model_use(target.name(), true);
    existing.capability_disclosure.loaded_tool_names = vec![target.name().into()];
    existing.conversation = vec![
        ChatMessage::text("old-a", ChatRole::User, "a".repeat(15_000 * 4)),
        ChatMessage::text("old-b", ChatRole::Assistant, "b".repeat(28_500 * 4)),
    ];
    // Fail on the 3rd save: 1 = initial input persist, 2 = phase capability disclosure save, 3 = compression commit save.
    let sess = MemSession {
        inner: RefCell::new(Some(existing)),
        fail_save_at: Some(3),
        ..Default::default()
    };
    let source =
        SourceContextKey::derive(WireProtocol::OpenAiChatCompletions, "test", "test", "test");
    let compression_turn = ModelTurn {
        text: serde_json::json!({
            "goals": [{"text": "old goal", "source_message_ids": ["old-a"]}],
        })
        .to_string(),
        stop_reason: StopReason::EndTurn,
        provider_meta: ProviderResponseMeta::without_reasoning(StopReason::EndTurn),
        ..Default::default()
    };
    let model = CompressionScriptModel {
        turns: RefCell::new([Ok(compression_turn)].into()),
        requests: Rc::new(RefCell::new(Vec::new())),
        audits: Rc::new(RefCell::new(Vec::new())),
        source,
        max_context_tokens: 60_000,
    };
    let tools = RecordingTools {
        calls: Rc::new(RefCell::new(Vec::new())),
        reply: "unused".into(),
    };
    let mut registry = crate::capability_disclosure::capability_discovery_tool_registry();
    registry.push(sys_cap.registered_tool());
    let permission_candidates = vec![target];
    let clock = || "2026-09-03T00:00:01Z".to_string();
    let loop_deps = LoopDeps {
        response_locale: None,
        interactive_user_home: None,
        interactive_user_home_incarnation: None,
        session_seam: &sess,
        model: &model,
        tools: &tools,
        content_safety: crate::content_safety::ContentSafetyMode::Disabled,
        registry: &registry,
        provider_registry: Some(&providers),
        capability_inventory: Some(&inventory),
        capability_permission_candidates: &permission_candidates,
        capability_catalog_metrics: None,
        response_format: ResponseFormatSpec::None,
        system_prompt: crate::agentic_prompt::build_agentic_system_message(None),
        max_steps_per_turn: crate::MAX_STEPS_PER_TURN,
        max_same_tool_per_turn: crate::MAX_SAME_TOOL_PER_TURN,
        clock: &clock,
        heartbeat: None,
        known_secrets: Default::default(),
    };

    let err = run_agent_turn(
        &loop_deps,
        claim(),
        ChatMessage::text("current", ChatRole::User, "continue"),
        &mut NullTurnSink,
    )
    .await
    .expect_err("CAS save failure during compaction must fail cleanly");
    assert!(
        err.message.contains("stale_context"),
        "unexpected err: {err:?}"
    );
    let stored = sess.inner.borrow();
    let stored = stored.as_ref().unwrap();
    assert!(stored.model_context_state.entries.is_empty());
    assert_eq!(
        stored.capability_disclosure.advertised_tool_names,
        vec!["system_read_info"]
    );
    assert_eq!(stored.capability_disclosure.definition_revision, 2);
    assert!(
        stored
            .capability_disclosure
            .used_tool_names
            .contains("browser_navigate")
    );
}

#[tokio::test]
async fn active_context_attachment_promotes_matching_callable_tool_in_tier5() {
    use desk_agent_protocol::capability_provider::CapabilityBlockedReason;

    let providers = crate::ai_agent::ai_agent_provider_registry();
    let live_doc_cap = providers
        .capability_for_tool("document_inspect_live")
        .expect("document_inspect_live descriptor");
    let inventory = providers
        .providers()
        .flat_map(|provider| {
            provider.capabilities.iter().map(|capability| {
                let ready = matches!(
                    capability.tool_spec.name.as_str(),
                    "document_inspect_live" | "system_read_info" | "browser_navigate"
                );
                crate::capability_availability::CapabilityAvailability {
                    provider_id: provider.wire.provider_id.clone(),
                    capability_id: capability.wire.capability_id.clone(),
                    tool_name: capability.tool_spec.name.clone(),
                    compiled: true,
                    enabled: true,
                    connected: ready,
                    ready,
                    reason: (!ready).then_some(CapabilityBlockedReason::AdapterUnavailable),
                }
            })
        })
        .collect::<Vec<_>>();

    let mut session = PersistedAgentSession::new(
        "conv",
        "actor",
        "device",
        1,
        AgentScope {
            granted: vec![
                Capability::DocumentInspectLive,
                Capability::SystemReadInfo,
                Capability::BrowserObserve,
            ],
            expires_at: None,
            policy_name: None,
        },
        "2026-12-10T00:00:00Z",
    );
    session.surface = AgentSessionSurface::AiAgent;
    let provider_id = providers
        .provider_for_capability(&live_doc_cap.wire.capability_id)
        .unwrap()
        .wire
        .provider_id
        .clone();
    session
        .context_attachments
        .push(crate::context_attachment::ContextAttachment {
            schema_version: 1,
            attachment_id: "att-live-1".into(),
            client_request_id: "attach-live".into(),
            actor_id: "actor".into(),
            device_id: "device".into(),
            surface: AgentSessionSurface::AiAgent,
            kind: crate::context_attachment::ContextAttachmentKind::InteractiveSession,
            object_ref: crate::context_attachment::AttachmentObjectRef {
                opaque_token: "doc-token".into(),
                object_incarnation: "inc-1".into(),
                source_provider_id: provider_id,
                source_capability_id: live_doc_cap.wire.capability_id.clone(),
            },
            bounds: crate::context_attachment::AttachmentBounds {
                max_bytes: 262_144,
                max_objects: 1,
            },
            display_summary: "live doc".into(),
            created_at_unix_ms: 100,
            expires_at_unix_ms: 200,
            envelope: crate::model_message_labels::model_bound_user_message(
                "att-env".into(),
                "live doc".into(),
                DestinationIdentity::Model {
                    connection_id: "test".into(),
                    connection_revision: 1,
                    model_id: "test".into(),
                    profile_revision: 1,
                },
            )
            .unwrap()
            .data_envelope
            .unwrap(),
            state: crate::context_attachment::AttachmentState::Active,
        });

    let mut turn_claim = claim();
    turn_claim.current_pdp_scope = session.scope_snapshot.clone();
    let sess = MemSession {
        inner: RefCell::new(Some(session)),
        ..Default::default()
    };
    let requests = Rc::new(RefCell::new(Vec::new()));
    let model = ScriptModel {
        turns: RefCell::new([answer("done")].into()),
        requests: requests.clone(),
    };
    let tools = RecordingTools {
        calls: Rc::new(RefCell::new(Vec::new())),
        reply: "unused".into(),
    };
    let mut registry = crate::capability_disclosure::capability_discovery_tool_registry();
    registry.push(live_doc_cap.registered_tool());
    registry.push(
        providers
            .capability_for_tool("system_read_info")
            .unwrap()
            .registered_tool(),
    );
    registry.push(
        providers
            .capability_for_tool("browser_navigate")
            .unwrap()
            .registered_tool(),
    );
    let clock = || "2026-12-10T00:00:01Z".to_string();
    let mut loop_deps = deps(&sess, &model, &tools, &registry, &clock);
    loop_deps.provider_registry = Some(&providers);
    loop_deps.capability_inventory = Some(&inventory);

    let outcome = run_agent_turn(
        &loop_deps,
        turn_claim,
        ChatMessage::text("cur", ChatRole::User, "read attached doc"),
        &mut NullTurnSink,
    )
    .await
    .unwrap();
    assert_eq!(outcome, LoopOutcome::Answered("done".into()));
    let reqs = requests.borrow();
    let tool_names: Vec<&str> = reqs[0].tools.iter().map(|t| t.name.as_str()).collect();
    assert!(
        tool_names.contains(&"document_inspect_live"),
        "active context attachment tool should be promoted in tier 5: {tool_names:?}"
    );
    assert!(
        !tool_names.contains(&"system_read_info"),
        "diagnostic read tool must stay deferred in tier 5: {tool_names:?}"
    );
    assert!(
        !tool_names.contains(&"browser_navigate"),
        "unrelated non-core tool must NOT be proactively offered in tier 5: {tool_names:?}"
    );
}

#[tokio::test]
async fn collaboration_roots_proactively_advertise_callable_desktop_tools_by_scope() {
    use desk_agent_protocol::capability_provider::CapabilityBlockedReason;
    use desk_agent_protocol::desktop_assistance::CollaborationExecutionScope;

    async fn advertised_for(
        scope: CollaborationExecutionScope,
        max_context_tokens: usize,
    ) -> Vec<String> {
        struct CollabBudgetModel {
            inner: ScriptModel,
            max_context_tokens: usize,
        }

        #[async_trait(?Send)]
        impl ModelSeam for CollabBudgetModel {
            fn model_output_token_limit(&self, request: &ModelRequest) -> Result<i64, AgentError> {
                self.inner.model_output_token_limit(request)
            }

            async fn context_policy(
                &self,
                _requirements: crate::model_capability::ModelRequirements,
            ) -> Result<crate::model_context::PinnedContextPolicy, AgentError> {
                crate::model_context::PinnedContextPolicy::new(
                    SourceContextKey::derive(
                        WireProtocol::OpenAiChatCompletions,
                        "test",
                        "test",
                        "test",
                    ),
                    1,
                    self.max_context_tokens,
                )
                .map_err(model_context_error)
            }

            async fn call(
                &self,
                request: ModelRequest,
                sink: &mut dyn TurnSink,
            ) -> Result<ModelTurn, AgentError> {
                self.inner.call(request, sink).await
            }
        }

        let providers = crate::ai_agent::ai_agent_provider_registry();
        let ready_tools = [
            crate::tool_names::COMMAND_RUN,
            crate::tool_names::APP_LIST,
            crate::tool_names::APP_LAUNCH,
            crate::tool_names::DESKTOP_INSPECT_SESSION,
            crate::tool_names::DESKTOP_INSPECT_UI,
            crate::tool_names::DESKTOP_RUN_UI_ACTIONS,
            crate::tool_names::DESKTOP_CAPTURE_SCREEN,
            crate::tool_names::SYSTEM_LIST_PROCESSES,
            crate::tool_names::BROWSER_NAVIGATE,
        ];
        let inventory = providers
            .providers()
            .flat_map(|provider| {
                provider.capabilities.iter().map(|capability| {
                    let ready = ready_tools.contains(&capability.tool_spec.name.as_str());
                    crate::capability_availability::CapabilityAvailability {
                        provider_id: provider.wire.provider_id.clone(),
                        capability_id: capability.wire.capability_id.clone(),
                        tool_name: capability.tool_spec.name.clone(),
                        compiled: true,
                        enabled: true,
                        connected: ready,
                        ready,
                        reason: (!ready).then_some(CapabilityBlockedReason::AdapterUnavailable),
                    }
                })
            })
            .collect::<Vec<_>>();

        let mut session = PersistedAgentSession::new(
            "collab:actor:device:1",
            "actor",
            "device",
            1,
            AgentScope {
                granted: vec![
                    Capability::CommandRunConfirmed,
                    Capability::AppList,
                    Capability::AppLaunchConfirmed,
                    Capability::DesktopInspectSession,
                    Capability::DesktopInspectUi,
                    Capability::DesktopRunUiActionsConfirmed,
                    Capability::DesktopCaptureScreen,
                    Capability::SystemListProcesses,
                    Capability::BrowserObserve,
                ],
                expires_at: None,
                policy_name: None,
            },
            "2026-12-30T00:00:00Z",
        );
        session.surface = AgentSessionSurface::AiAgent;
        session.collaboration_root = Some(crate::session::CollaborationRootMeta {
            device_id: "device".into(),
            execution_scope: scope,
            mode_revision: 1,
            start_generation: 1,
            confirmed_no_review_id: Some("nr-1".into()),
        });

        let mut turn_claim = claim();
        turn_claim.current_pdp_scope = session.scope_snapshot.clone();
        let sess = MemSession {
            inner: RefCell::new(Some(session)),
            ..Default::default()
        };
        let requests = Rc::new(RefCell::new(Vec::new()));
        let model = CollabBudgetModel {
            inner: ScriptModel {
                turns: RefCell::new([answer("done")].into()),
                requests: requests.clone(),
            },
            max_context_tokens,
        };
        let tools = RecordingTools {
            calls: Rc::new(RefCell::new(Vec::new())),
            reply: "unused".into(),
        };
        let mut registry = crate::capability_disclosure::capability_discovery_tool_registry();
        for name in ready_tools {
            registry.push(
                providers
                    .capability_for_tool(name)
                    .unwrap_or_else(|| panic!("missing provider capability {name}"))
                    .registered_tool(),
            );
        }
        let clock = || "2026-12-30T00:00:01Z".to_string();
        let mut loop_deps = deps(&sess, &model, &tools, &registry, &clock);
        loop_deps.provider_registry = Some(&providers);
        loop_deps.capability_inventory = Some(&inventory);

        let outcome = run_agent_turn(
            &loop_deps,
            turn_claim,
            ChatMessage::text("cur", ChatRole::User, "open calculator"),
            &mut NullTurnSink,
        )
        .await
        .unwrap();
        assert_eq!(outcome, LoopOutcome::Answered("done".into()));
        let reqs = requests.borrow();
        reqs[0].tools.iter().map(|t| t.name.clone()).collect()
    }

    // Realistic 128K context window fits all proactive desktop collaboration tools.
    let executable = advertised_for(CollaborationExecutionScope::Executable, 128_000).await;
    for expected in [
        crate::tool_names::COMMAND_RUN,
        crate::tool_names::APP_LIST,
        crate::tool_names::APP_LAUNCH,
        crate::tool_names::DESKTOP_INSPECT_SESSION,
        crate::tool_names::DESKTOP_INSPECT_UI,
        crate::tool_names::DESKTOP_RUN_UI_ACTIONS,
        crate::tool_names::DESKTOP_CAPTURE_SCREEN,
        crate::tool_names::SYSTEM_LIST_PROCESSES,
    ] {
        assert!(
            executable.iter().any(|name| name == expected),
            "Executable collab root should advertise {expected} without describe_tools: {executable:?}"
        );
    }
    assert!(
        !executable
            .iter()
            .any(|name| name == crate::tool_names::BROWSER_NAVIGATE),
        "unrelated tool must stay deferred: {executable:?}"
    );

    // Tight 32K context window still enforces the 1/8 proactive budget cap cleanly.
    let tight = advertised_for(
        CollaborationExecutionScope::Executable,
        TEST_MODEL_CONTEXT_BYTES,
    )
    .await;
    assert!(
        tight
            .iter()
            .any(|name| name == crate::tool_names::COMMAND_RUN),
        "tight budget should still advertise core command_run: {tight:?}"
    );
    assert!(
        tight.len() < executable.len(),
        "tight 32K budget must cap proactive tools instead of bypassing select_definitions: tight={tight:?} full={executable:?}"
    );

    let explain = advertised_for(CollaborationExecutionScope::ExplainOnly, 128_000).await;
    for expected in [
        crate::tool_names::DESKTOP_INSPECT_SESSION,
        crate::tool_names::DESKTOP_INSPECT_UI,
        crate::tool_names::DESKTOP_CAPTURE_SCREEN,
        crate::tool_names::APP_LIST,
        crate::tool_names::SYSTEM_LIST_PROCESSES,
    ] {
        assert!(
            explain.iter().any(|name| name == expected),
            "ExplainOnly collab root should advertise {expected}: {explain:?}"
        );
    }
    for forbidden in [
        crate::tool_names::COMMAND_RUN,
        crate::tool_names::APP_LAUNCH,
        crate::tool_names::DESKTOP_RUN_UI_ACTIONS,
    ] {
        assert!(
            !explain.iter().any(|name| name == forbidden),
            "ExplainOnly collab root must omit mutating tool {forbidden}: {explain:?}"
        );
    }
}

#[tokio::test]
async fn deferred_builtin_tools_enforce_eligibility_cross_phase_pruning_clock_and_delegation() {
    use desk_agent_protocol::capability_provider::CapabilityBlockedReason;

    let providers = crate::ai_agent::ai_agent_provider_registry();
    let inventory = providers
        .providers()
        .flat_map(|provider| {
            provider.capabilities.iter().map(|capability| {
                let ready = capability.tool_spec.name == "system_read_info";
                crate::capability_availability::CapabilityAvailability {
                    provider_id: provider.wire.provider_id.clone(),
                    capability_id: capability.wire.capability_id.clone(),
                    tool_name: capability.tool_spec.name.clone(),
                    compiled: true,
                    enabled: true,
                    connected: ready,
                    ready,
                    reason: (!ready).then_some(CapabilityBlockedReason::AdapterUnavailable),
                }
            })
        })
        .collect::<Vec<_>>();

    let mut full_registry = crate::capability_disclosure::capability_discovery_tool_registry();
    full_registry.extend(crate::schedule::proposal::registry());
    full_registry.extend(crate::skills::authoring::registry());
    full_registry.extend(crate::subagent::tools::registry());
    full_registry.extend(crate::goal_tools::open_registry());
    full_registry.push(
        providers
            .capability_for_tool("system_read_info")
            .unwrap()
            .registered_tool(),
    );

    struct WithSubAgents<'a>(&'a MemSession);

    #[async_trait(?Send)]
    impl crate::subagent::seam::SubAgentSeam for WithSubAgents<'_> {
        async fn execute(
            &self,
            _: &mut PersistedAgentSession,
            _: &ToolCall,
            _: crate::subagent::tools::Operation,
            _: &str,
            _: &crate::model_observability::tool::ToolObservation,
        ) -> Result<crate::subagent::seam::ToolReceipt, AgentError> {
            unreachable!()
        }
    }

    #[async_trait(?Send)]
    impl SessionSeam for WithSubAgents<'_> {
        async fn claim_turn(
            &self,
            params: ClaimTurnParams,
        ) -> Result<PersistedAgentSession, ClaimError> {
            self.0.claim_turn(params).await
        }
        async fn save(&self, session: &mut PersistedAgentSession) -> Result<(), AgentError> {
            self.0.save(session).await
        }
        async fn latest_input_revision(&self, id: &str) -> Result<Option<u64>, AgentError> {
            self.0.latest_input_revision(id).await
        }
        fn subagents(
            &self,
            _: &PersistedAgentSession,
        ) -> Option<&dyn crate::subagent::seam::SubAgentSeam> {
            Some(self)
        }
    }

    // 1. Cold owner turn: request_scheduled_task & create_subagent are deferred,
    //    clock_prompt is omitted, DELEGATION_DISCOVERY_HINT is used, then describe_tools
    //    reveals request_scheduled_task + clock_prompt on step 2.
    let mut cold_session = PersistedAgentSession::new(
        "cold-conv",
        "actor",
        "device",
        1,
        scope(),
        "2026-12-10T00:00:00Z",
    );
    cold_session.surface = AgentSessionSurface::AiAgent;
    let cold_mem = MemSession {
        inner: RefCell::new(Some(cold_session)),
        ..Default::default()
    };
    let cold_seam = WithSubAgents(&cold_mem);
    let cold_requests = Rc::new(RefCell::new(Vec::new()));
    let cold_model = ScriptModel {
        turns: RefCell::new(
            [
                tool_use_args(
                    "load-sched",
                    crate::tool_names::DESCRIBE_TOOLS,
                    r#"{"tool_names":["schedule_request"]}"#,
                ),
                answer("done"),
            ]
            .into(),
        ),
        requests: cold_requests.clone(),
    };
    let cold_tools = RecordingTools {
        calls: Rc::new(RefCell::new(Vec::new())),
        reply: "unused".into(),
    };
    let clock = || "2026-12-10T00:00:01Z".to_string();
    let mut cold_deps = deps(&cold_mem, &cold_model, &cold_tools, &full_registry, &clock);
    cold_deps.session_seam = &cold_seam;
    cold_deps.system_prompt = crate::ai_agent::build_ai_agent_system_message(None);
    cold_deps.provider_registry = Some(&providers);
    cold_deps.capability_inventory = Some(&inventory);
    run_agent_turn(
        &cold_deps,
        claim(),
        ChatMessage::text("u1", ChatRole::User, "schedule check"),
        &mut NullTurnSink,
    )
    .await
    .unwrap();
    {
        let reqs = cold_requests.borrow();
        assert_eq!(reqs.len(), 2);
        assert!(
            !reqs[0]
                .tools
                .iter()
                .any(|t| t.name == crate::tool_names::SCHEDULE_REQUEST)
        );
        assert!(
            !reqs[0]
                .tools
                .iter()
                .any(|t| t.name == crate::tool_names::SUBAGENT_MANAGE)
        );
        assert!(
            !reqs[0]
                .messages
                .iter()
                .any(|m| m.text.contains("SCHEDULE PROPOSAL TIME CONTEXT")),
            "clock_prompt must be omitted when schedule_request is deferred"
        );
        assert!(
            reqs[0].messages[0]
                .text
                .contains("load subagent_manage with describe_tools"),
            "cold turn must use DELEGATION_DISCOVERY_HINT"
        );
        assert!(
            reqs[1]
                .tools
                .iter()
                .any(|t| t.name == crate::tool_names::SCHEDULE_REQUEST)
        );
        assert!(
            reqs[1]
                .messages
                .iter()
                .any(|m| m.text.contains("SCHEDULE PROPOSAL TIME CONTEXT")),
            "clock_prompt must appear once schedule_request is loaded"
        );
    }

    // 2. External/ineligible origin cannot load deferred built-ins (rejected as built-in tool).
    let mut external_session = PersistedAgentSession::new(
        "ext-conv",
        "actor",
        "device",
        1,
        scope(),
        "2026-12-10T00:00:00Z",
    );
    external_session.surface = AgentSessionSurface::AiAgent;
    let ext_mem = MemSession {
        inner: RefCell::new(Some(external_session)),
        ..Default::default()
    };
    let ext_requests = Rc::new(RefCell::new(Vec::new()));
    let ext_model = ScriptModel {
        turns: RefCell::new(
            [
                tool_use_args(
                    "bad-load",
                    crate::tool_names::DESCRIBE_TOOLS,
                    r#"{"tool_names":["schedule_request"]}"#,
                ),
                answer("done"),
            ]
            .into(),
        ),
        requests: ext_requests,
    };
    let mut ext_deps = deps(&ext_mem, &ext_model, &cold_tools, &full_registry, &clock);
    ext_deps.provider_registry = Some(&providers);
    ext_deps.capability_inventory = Some(&inventory);
    let mut ext_claim = claim();
    ext_claim.trigger_origin = TriggerOrigin::IssueSubscription;
    run_agent_turn(
        &ext_deps,
        ext_claim,
        ChatMessage::text("u2", ChatRole::User, "triage issue"),
        &mut NullTurnSink,
    )
    .await
    .unwrap();
    {
        let ext_stored = ext_mem.inner.borrow();
        let ext_stored = ext_stored.as_ref().unwrap();
        let bad_load_result = ext_stored
            .conversation
            .iter()
            .find(|m| m.tool_call_id.as_deref() == Some("bad-load"))
            .unwrap();
        assert!(
            bad_load_result.text.contains("built-in conversation tool"),
            "{}",
            bad_load_result.text
        );
        assert!(
            ext_stored
                .capability_disclosure
                .loaded_tool_names
                .is_empty()
        );
    }

    // 3. Cross-phase transition prunes stale deferred built-ins in loaded_tool_names without error.
    let mut stale_session = PersistedAgentSession::new(
        "stale-conv",
        "actor",
        "device",
        1,
        scope(),
        "2026-12-10T00:00:00Z",
    );
    stale_session.surface = AgentSessionSurface::AiAgent;
    stale_session.input_revision = 1;
    stale_session.latest_input_seq = 1;
    stale_session.focus_epoch.input_revision = 1;
    stale_session.capability_disclosure.reset_for_input(1);
    stale_session.capability_disclosure.loaded_tool_names =
        vec![crate::tool_names::SCHEDULE_REQUEST.into()];
    let stale_mem = MemSession {
        inner: RefCell::new(Some(stale_session)),
        ..Default::default()
    };
    let stale_requests = Rc::new(RefCell::new(Vec::new()));
    let stale_model = ScriptModel {
        turns: RefCell::new([answer("done")].into()),
        requests: stale_requests.clone(),
    };
    let mut stale_deps = deps(
        &stale_mem,
        &stale_model,
        &cold_tools,
        &full_registry,
        &clock,
    );
    stale_deps.provider_registry = Some(&providers);
    stale_deps.capability_inventory = Some(&inventory);
    run_agent_turn(
        &stale_deps,
        ClaimTurnParams {
            trigger_origin: TriggerOrigin::IssueSubscription,
            ..claim()
        },
        ChatMessage::text("u3", ChatRole::User, "external follow-up"),
        &mut NullTurnSink,
    )
    .await
    .unwrap();
    {
        let stale_stored = stale_mem.inner.borrow();
        assert!(
            stale_stored
                .as_ref()
                .unwrap()
                .capability_disclosure
                .loaded_tool_names
                .is_empty()
        );
    }

    // 4. Workbench coordinator / active delegation proactively pins subagent tools & full guidance.
    let request_id =
        crate::native_ids::stable(crate::native_ids::Kind::AgentMainRequest, &"wb-req");
    let wb_session = PersistedAgentSession::new_workbench_coordinator(
        "actor",
        "wb",
        Some(&request_id),
        1,
        scope(),
        "2026-12-10T00:00:00Z",
    )
    .unwrap();
    let mut wb_claim = claim();
    wb_claim.device_id.clear();
    wb_claim.conversation_id = wb_session.conversation_id.clone();
    let wb_mem = MemSession {
        inner: RefCell::new(Some(wb_session)),
        ..Default::default()
    };
    let wb_seam = WithSubAgents(&wb_mem);
    let wb_requests = Rc::new(RefCell::new(Vec::new()));
    let wb_model = ScriptModel {
        turns: RefCell::new([answer("done")].into()),
        requests: wb_requests.clone(),
    };
    let mut wb_deps = deps(&wb_mem, &wb_model, &cold_tools, &full_registry, &clock);
    wb_deps.session_seam = &wb_seam;
    wb_deps.system_prompt = crate::ai_agent::build_ai_agent_system_message(None);
    wb_deps.provider_registry = Some(&providers);
    wb_deps.capability_inventory = Some(&inventory);
    run_agent_turn(
        &wb_deps,
        wb_claim,
        ChatMessage::text("u4", ChatRole::User, "coordinate"),
        &mut NullTurnSink,
    )
    .await
    .unwrap();
    let wb_reqs = wb_requests.borrow();
    assert!(
        wb_reqs[0]
            .tools
            .iter()
            .any(|t| t.name == crate::tool_names::SUBAGENT_MANAGE)
    );
    assert!(
        wb_reqs[0]
            .tools
            .iter()
            .any(|t| t.name == crate::tool_names::SUBAGENT_MANAGE_TASK)
    );
    assert!(
        wb_reqs[0].messages[0]
            .text
            .contains(crate::subagent::tools::DELEGATION_TASK_GUIDANCE)
    );
}

#[derive(Default)]
struct TaskStatusRecordingSink {
    answers: Vec<String>,
    retracted_superseded: u32,
}

impl TurnSink for TaskStatusRecordingSink {
    fn on_text_delta(&mut self, _delta: &str) {}
    fn on_answer_committed(&mut self, text: &str) {
        self.answers.push(text.to_owned());
    }
    fn on_turn_retracted(&mut self, reason: StreamRetractionReason, _error: Option<AgentError>) {
        if reason == StreamRetractionReason::Superseded {
            self.retracted_superseded += 1;
        }
    }
}

struct TaskStatusMem {
    inner: MemSession,
    saved_events: RefCell<Vec<crate::dynamic_run::TaskStatusUpdatedEvent>>,
    fail_task_status_save: std::cell::Cell<bool>,
    inject_n_plus_1_on_task_status_save: bool,
    committed_settles: RefCell<u32>,
}

impl TaskStatusMem {
    fn new(session: PersistedAgentSession) -> Self {
        Self {
            inner: MemSession {
                inner: RefCell::new(Some(session)),
                ..Default::default()
            },
            saved_events: RefCell::new(Vec::new()),
            fail_task_status_save: std::cell::Cell::new(false),
            inject_n_plus_1_on_task_status_save: false,
            committed_settles: RefCell::new(0),
        }
    }
}

#[async_trait(?Send)]
impl SessionSeam for TaskStatusMem {
    async fn claim_turn(
        &self,
        params: ClaimTurnParams,
    ) -> Result<PersistedAgentSession, ClaimError> {
        self.inner.claim_turn(params).await
    }
    async fn save(&self, session: &mut PersistedAgentSession) -> Result<(), AgentError> {
        self.inner.save(session).await
    }
    async fn save_response(
        &self,
        session: &mut PersistedAgentSession,
        seen: &[crate::subagent::seen::SeenTask],
    ) -> Result<(), AgentError> {
        self.inner.save_response(session, seen).await
    }
    async fn save_task_status_update(
        &self,
        session: &mut PersistedAgentSession,
        event: &crate::dynamic_run::TaskStatusUpdatedEvent,
    ) -> Result<(), AgentError> {
        if self.fail_task_status_save.get() {
            return Err(AgentError {
                kind: AgentErrorKind::Internal,
                message: "synthetic task status save failure".into(),
                retryable: false,
                safe_for_model: false,
                error_code: None,
            });
        }
        self.saved_events.borrow_mut().push(event.clone());
        self.inner.save(session).await?;
        if self.inject_n_plus_1_on_task_status_save {
            // Simulate concurrent follow-up N+1 landing right after commit.
            *self.inner.latest_revision.borrow_mut() = Some(session.input_revision + 1);
            if let Some(stored) = self.inner.inner.borrow_mut().as_mut() {
                stored.latest_input_seq = session.latest_input_seq + 1;
                stored.input_revision = session.input_revision + 1;
                stored.version = session.version + 1;
            }
        }
        Ok(())
    }
    async fn latest_input_revision(
        &self,
        conversation_id: &str,
    ) -> Result<Option<u64>, AgentError> {
        self.inner.latest_input_revision(conversation_id).await
    }
    async fn settle_superseded(
        &self,
        stale_session: &PersistedAgentSession,
        now: &str,
    ) -> Result<bool, AgentError> {
        self.inner.settle_superseded(stale_session, now).await
    }
    async fn settle_committed_answer(
        &self,
        stale_session: &PersistedAgentSession,
        _now: &str,
    ) -> Result<bool, AgentError> {
        *self.committed_settles.borrow_mut() += 1;
        let mut slot = self.inner.inner.borrow_mut();
        if let Some(stored) = slot.as_mut()
            && stored.current_turn_id == stale_session.current_turn_id
            && stored.has_explicit_final_answer_in_turn(
                stale_session.current_turn_id.as_deref().unwrap_or(""),
            )
        {
            stored.turn_state = TurnState::Idle;
            stored.terminal_error = None;
            return Ok(true);
        }
        Ok(false)
    }
}

fn task_status_turn(text: &str, finalize: bool, status: &str) -> ModelTurn {
    ModelTurn {
        text: text.to_owned(),
        tool_calls: vec![ToolCall {
            id: "tc-status-1".into(),
            name: crate::tool_names::PLAN_UPDATE.into(),
            arguments_json: serde_json::json!({
                "finalize": finalize,
                "items": [{
                    "item_id": "step-1",
                    "description": "Inspect logs",
                    "status": status,
                    "note": "checked"
                }]
            })
            .to_string(),
        }],
        stop_reason: StopReason::ToolUse,
        usage: TokenUsage::default(),
        provider_meta: tool_meta(),
    }
}

#[tokio::test]
async fn task_status_same_turn_finalize_commits_atomically_and_handles_concurrent_n_plus_1() {
    let mut session = PersistedAgentSession::new(
        "conv-ts",
        "actor",
        "device",
        1,
        scope(),
        "2026-12-18T00:00:00Z",
    );
    session.surface = crate::session::AgentSessionSurface::AiAgent;
    session.latest_input_seq = 1;
    session.input_revision = 1;
    let mem = TaskStatusMem::new(session);
    let mut conc_mem = TaskStatusMem::new({
        let mut s = PersistedAgentSession::new(
            "conv-ts-conc",
            "actor",
            "device",
            1,
            scope(),
            "2026-12-18T00:00:00Z",
        );
        s.surface = crate::session::AgentSessionSurface::AiAgent;
        s.latest_input_seq = 1;
        s.input_revision = 1;
        s
    });
    conc_mem.inject_n_plus_1_on_task_status_save = true;
    let clock = || "2026-12-18T00:00:01Z".to_string();
    let tools = RecordingTools {
        calls: Rc::new(RefCell::new(Vec::new())),
        reply: "ok".into(),
    };
    let registry = crate::task_status_tools::task_status_tool_registry();

    // 1. Positive same-turn finalize: exactly 1 business model call.
    let requests = Rc::new(RefCell::new(Vec::new()));
    let model = ScriptModel {
        turns: RefCell::new([task_status_turn("All done!", true, "done")].into()),
        requests: requests.clone(),
    };
    let deps_pos = deps(&mem.inner, &model, &tools, &registry, &clock);
    let deps_pos = LoopDeps {
        session_seam: &mem,
        ..deps_pos
    };
    let mut sink = TaskStatusRecordingSink::default();
    let outcome = run_agent_turn(
        &deps_pos,
        ClaimTurnParams {
            conversation_id: "conv-ts".into(),
            ..claim()
        },
        ChatMessage::text("u-ts-1", ChatRole::User, "Finish work"),
        &mut sink,
    )
    .await
    .unwrap();
    assert_eq!(outcome, LoopOutcome::Answered("All done!".into()));
    assert_eq!(requests.borrow().len(), 1);
    assert_eq!(mem.saved_events.borrow().len(), 1);
    let evt_json = serde_json::to_string(&mem.saved_events.borrow()[0]).unwrap();
    assert!(!evt_json.contains("Inspect logs"));
    assert!(!evt_json.contains("step-1"));
    assert!(!evt_json.contains("checked"));
    let stored = mem.inner.inner.borrow().clone().unwrap();
    assert_eq!(stored.handled_input_seq, 1);
    assert!(
        stored
            .conversation
            .iter()
            .any(|m| m.role == ChatRole::Assistant && m.final_answer)
    );
    assert!(stored.conversation.iter().any(|m| m.role == ChatRole::Tool
        && m.tool_ok == Some(true)
        && m.tool_status == Some(desk_agent_protocol::agent_event::ToolStatus::Completed)));

    // 2. committed_input_outcome recovers answer even after a later turn is Running with cleared projection.
    let mut later = stored.clone();
    later.task_status_projection = None;
    later.turn_state = TurnState::Running;
    assert_eq!(
        committed_input_outcome(&later, "u-ts-1"),
        Some(LoopOutcome::Answered("All done!".into()))
    );

    // 3. Concurrent N+1 after explicit commit invokes settle_committed_answer without Superseded retraction.
    let conc_requests = Rc::new(RefCell::new(Vec::new()));
    let conc_model = ScriptModel {
        turns: RefCell::new([task_status_turn("Committed!", true, "done")].into()),
        requests: conc_requests,
    };
    let conc_deps = LoopDeps {
        session_seam: &conc_mem,
        ..deps(&conc_mem.inner, &conc_model, &tools, &registry, &clock)
    };
    let mut conc_sink = TaskStatusRecordingSink::default();
    let conc_outcome = run_agent_turn(
        &conc_deps,
        ClaimTurnParams {
            conversation_id: "conv-ts-conc".into(),
            ..claim()
        },
        ChatMessage::text("u-conc-1", ChatRole::User, "Finish work"),
        &mut conc_sink,
    )
    .await
    .unwrap();
    assert_eq!(conc_outcome, LoopOutcome::Answered("Committed!".into()));
    assert_eq!(*conc_mem.committed_settles.borrow(), 1);
    assert_eq!(*conc_mem.inner.superseded_settles.borrow(), 0);
    assert_eq!(conc_sink.retracted_superseded, 0);
    let conc_stored = conc_mem.inner.inner.borrow().clone().unwrap();
    assert_eq!(conc_stored.handled_input_seq, 1);
    assert_eq!(conc_stored.latest_input_seq, 2);
}

#[tokio::test]
async fn task_status_finalize_skips_non_final_non_user_and_rolls_back_on_save_error() {
    let clock = || "2026-12-18T00:00:01Z".to_string();
    let tools = RecordingTools {
        calls: Rc::new(RefCell::new(Vec::new())),
        reply: "ok".into(),
    };
    let registry = crate::task_status_tools::task_status_tool_registry();

    // 1. finalize: false does NOT short-circuit even with non-empty text and all terminal items.
    let mut s_nonfinal = PersistedAgentSession::new(
        "conv-nf",
        "actor",
        "device",
        1,
        scope(),
        "2026-12-18T00:00:00Z",
    );
    s_nonfinal.surface = crate::session::AgentSessionSurface::AiAgent;
    s_nonfinal.input_revision = 1;
    let mem_nf = TaskStatusMem::new(s_nonfinal);
    let req_nf = Rc::new(RefCell::new(Vec::new()));
    let model_nf = ScriptModel {
        turns: RefCell::new(
            [
                task_status_turn("Working on it", false, "done"),
                answer("Final plain reply"),
            ]
            .into(),
        ),
        requests: req_nf.clone(),
    };
    let deps_nf = LoopDeps {
        session_seam: &mem_nf,
        ..deps(&mem_nf.inner, &model_nf, &tools, &registry, &clock)
    };
    let out = run_agent_turn(
        &deps_nf,
        ClaimTurnParams {
            conversation_id: "conv-nf".into(),
            ..claim()
        },
        ChatMessage::text("u-nf", ChatRole::User, "Go"),
        &mut NullTurnSink,
    )
    .await
    .unwrap();
    assert_eq!(out, LoopOutcome::Answered("Final plain reply".into()));
    assert_eq!(req_nf.borrow().len(), 2);

    // 2. Non-User origin (SubAgentMailbox) does NOT short-circuit even with finalize: true.
    let mut s_orig = PersistedAgentSession::new(
        "conv-orig",
        "actor",
        "device",
        1,
        scope(),
        "2026-12-18T00:00:00Z",
    );
    s_orig.surface = crate::session::AgentSessionSurface::AiAgent;
    s_orig.input_revision = 1;
    let mem_orig = TaskStatusMem::new(s_orig);
    let req_orig = Rc::new(RefCell::new(Vec::new()));
    let model_orig = ScriptModel {
        turns: RefCell::new(
            [
                task_status_turn("Mail step", true, "done"),
                answer("Follow-up after mail"),
            ]
            .into(),
        ),
        requests: req_orig.clone(),
    };
    let deps_orig = LoopDeps {
        session_seam: &mem_orig,
        ..deps(&mem_orig.inner, &model_orig, &tools, &registry, &clock)
    };
    let out_orig = run_agent_turn(
        &deps_orig,
        ClaimTurnParams {
            conversation_id: "conv-orig".into(),
            trigger_origin: TriggerOrigin::SubAgentMailbox,
            ..claim()
        },
        ChatMessage::text("u-orig", ChatRole::User, "Mail"),
        &mut NullTurnSink,
    )
    .await
    .unwrap();
    assert_eq!(
        out_orig,
        LoopOutcome::Answered("Follow-up after mail".into())
    );
    assert_eq!(req_orig.borrow().len(), 2);

    // 3. save_task_status_update failure emits no answer and does not commit final_answer.
    let mut s_fail = PersistedAgentSession::new(
        "conv-fail",
        "actor",
        "device",
        1,
        scope(),
        "2026-12-18T00:00:00Z",
    );
    s_fail.surface = crate::session::AgentSessionSurface::AiAgent;
    s_fail.input_revision = 1;
    let mem_fail = TaskStatusMem::new(s_fail);
    mem_fail.fail_task_status_save.set(true);
    let model_fail = ScriptModel {
        turns: RefCell::new([task_status_turn("Should not emit", true, "done")].into()),
        requests: Rc::new(RefCell::new(Vec::new())),
    };
    let deps_fail = LoopDeps {
        session_seam: &mem_fail,
        ..deps(&mem_fail.inner, &model_fail, &tools, &registry, &clock)
    };
    let mut fail_sink = TaskStatusRecordingSink::default();
    let res = run_agent_turn(
        &deps_fail,
        ClaimTurnParams {
            conversation_id: "conv-fail".into(),
            ..claim()
        },
        ChatMessage::text("u-fail", ChatRole::User, "Go"),
        &mut fail_sink,
    )
    .await;
    assert!(res.is_err());
    assert!(fail_sink.answers.is_empty());
    let stored_fail = mem_fail.inner.inner.borrow().clone().unwrap();
    assert!(
        !stored_fail
            .conversation
            .iter()
            .any(|m| m.role == ChatRole::Assistant && m.final_answer)
    );
}

#[tokio::test]
async fn context_limit_400_retries_once_with_ephemeral_budget_and_fails_closed() {
    let context_limit_err = || AgentError {
        kind: desk_agent_protocol::AgentErrorKind::ModelRejected,
        message: "context length exceeded".into(),
        retryable: false,
        safe_for_model: true,
        error_code: Some(desk_utils::error::DeskErrorCode::AI_CONTEXT_LIMIT_EXCEEDED.code()),
    };
    let source =
        SourceContextKey::derive(WireProtocol::OpenAiChatCompletions, "test", "test", "test");
    let base_policy =
        crate::model_context::PinnedContextPolicy::new(source.clone(), 1, 80_000).unwrap();
    let expected_policy_key = base_policy.key();
    let expected_base_trigger_limit = base_policy.base_input_limit_tokens();
    let compression_turn = |source_id: &str| ModelTurn {
        text: serde_json::json!({
            "goals": [{"text": "earlier goal", "source_message_ids": [source_id]}],
            "historical_constraints": [],
            "reported_observations": [],
            "completed_actions": [],
            "unresolved_questions": [],
            "next_steps": [],
            "important_identifiers": [],
            "omitted_evidence": [],
        })
        .to_string(),
        stop_reason: StopReason::EndTurn,
        provider_meta: ProviderResponseMeta::without_reasoning(StopReason::EndTurn),
        ..Default::default()
    };

    // 1. First 400 compresses once with an ephemeral limit (keeping ContextPolicyKey intact) and succeeds.
    let mut s_ok = PersistedAgentSession::new(
        "conv-400-ok",
        "actor",
        "device",
        1,
        scope(),
        "2026-12-25T00:00:00Z",
    );
    s_ok.conversation = vec![
        ChatMessage::text("old-a", ChatRole::User, "a".repeat(8_000 * 4)),
        ChatMessage::text("old-b", ChatRole::Assistant, "b".repeat(8_000 * 4)),
        ChatMessage::text("recent-u", ChatRole::User, "r".repeat(4_000 * 4)),
        ChatMessage::text("recent-a", ChatRole::Assistant, "r".repeat(4_000 * 4)),
    ];
    let sess_ok = MemSession {
        inner: RefCell::new(Some(s_ok)),
        ..Default::default()
    };
    let req_ok = Rc::new(RefCell::new(Vec::new()));
    let model_ok = CompressionScriptModel {
        turns: RefCell::new(
            [
                Err(context_limit_err()),
                Ok(compression_turn("recent-u")),
                Ok(answer("recovered")),
            ]
            .into(),
        ),
        requests: req_ok.clone(),
        audits: Rc::new(RefCell::new(Vec::new())),
        source: source.clone(),
        max_context_tokens: 80_000,
    };
    let tools = RecordingTools {
        calls: Rc::new(RefCell::new(Vec::new())),
        reply: "unused".into(),
    };
    let clock = || "2026-12-25T00:00:01Z".to_string();
    let build_deps = |session_seam, model| LoopDeps {
        response_locale: None,
        interactive_user_home: None,
        interactive_user_home_incarnation: None,
        session_seam,
        model,
        tools: &tools,
        content_safety: crate::content_safety::ContentSafetyMode::Disabled,
        registry: &[],
        provider_registry: None,
        capability_inventory: None,
        capability_permission_candidates: &[],
        capability_catalog_metrics: None,
        response_format: ResponseFormatSpec::None,
        system_prompt: ChatMessage::public_system("sys", "Be concise."),
        max_steps_per_turn: crate::MAX_STEPS_PER_TURN,
        max_same_tool_per_turn: crate::MAX_SAME_TOOL_PER_TURN,
        clock: &clock,
        heartbeat: None,
        known_secrets: Default::default(),
    };
    let deps_ok = build_deps(&sess_ok, &model_ok);
    let out = run_agent_turn(
        &deps_ok,
        ClaimTurnParams {
            conversation_id: "conv-400-ok".into(),
            ..claim()
        },
        ChatMessage::text("cur", ChatRole::User, "continue"),
        &mut NullTurnSink,
    )
    .await
    .unwrap();
    assert_eq!(out, LoopOutcome::Answered("recovered".into()));
    {
        let reqs = req_ok.borrow();
        assert_eq!(reqs.len(), 3);
        assert_ne!(
            reqs[0].use_case,
            crate::model_profile::ModelUseCase::ContextCompression
        );
        assert_eq!(
            reqs[1].use_case,
            crate::model_profile::ModelUseCase::ContextCompression
        );
        assert_ne!(
            reqs[2].use_case,
            crate::model_profile::ModelUseCase::ContextCompression
        );
    }
    {
        let stored_ok = sess_ok.inner.borrow();
        let stored_ok = stored_ok.as_ref().unwrap();
        assert_eq!(stored_ok.model_context_state.entries.len(), 1);
        assert_eq!(
            stored_ok.model_context_state.entries[0].policy_key,
            expected_policy_key
        );
        assert_eq!(
            stored_ok
                .context_usage_basis
                .as_ref()
                .unwrap()
                .trigger_limit_tokens,
            expected_base_trigger_limit
        );
    }

    // 2. Repeated 400 fails closed with AI_CONTEXT_LIMIT_EXCEEDED after at most one retry.
    let mut s_twice = PersistedAgentSession::new(
        "conv-400-twice",
        "actor",
        "device",
        1,
        scope(),
        "2026-12-25T00:00:00Z",
    );
    s_twice.conversation = vec![
        ChatMessage::text("old-a", ChatRole::User, "a".repeat(8_000 * 4)),
        ChatMessage::text("old-b", ChatRole::Assistant, "b".repeat(8_000 * 4)),
        ChatMessage::text("recent-u", ChatRole::User, "r".repeat(4_000 * 4)),
        ChatMessage::text("recent-a", ChatRole::Assistant, "r".repeat(4_000 * 4)),
    ];
    let sess_twice = MemSession {
        inner: RefCell::new(Some(s_twice)),
        ..Default::default()
    };
    let req_twice = Rc::new(RefCell::new(Vec::new()));
    let model_twice = CompressionScriptModel {
        turns: RefCell::new(
            [
                Err(context_limit_err()),
                Ok(compression_turn("recent-u")),
                Err(context_limit_err()),
            ]
            .into(),
        ),
        requests: req_twice.clone(),
        audits: Rc::new(RefCell::new(Vec::new())),
        source: source.clone(),
        max_context_tokens: 80_000,
    };
    let deps_twice = build_deps(&sess_twice, &model_twice);
    let err_twice = run_agent_turn(
        &deps_twice,
        ClaimTurnParams {
            conversation_id: "conv-400-twice".into(),
            ..claim()
        },
        ChatMessage::text("cur", ChatRole::User, "continue"),
        &mut NullTurnSink,
    )
    .await
    .unwrap_err();
    assert_eq!(
        err_twice.error_code,
        Some(desk_utils::error::DeskErrorCode::AI_CONTEXT_LIMIT_EXCEEDED.code())
    );
    assert_eq!(req_twice.borrow().len(), 3);

    // 3. Uncompressible single-turn history fails closed preserving AI_CONTEXT_LIMIT_EXCEEDED.
    let s_uncomp = PersistedAgentSession::new(
        "conv-400-uncomp",
        "actor",
        "device",
        1,
        scope(),
        "2026-12-25T00:00:00Z",
    );
    let sess_uncomp = MemSession {
        inner: RefCell::new(Some(s_uncomp)),
        ..Default::default()
    };
    let req_uncomp = Rc::new(RefCell::new(Vec::new()));
    let model_uncomp = CompressionScriptModel {
        turns: RefCell::new([Err(context_limit_err())].into()),
        requests: req_uncomp.clone(),
        audits: Rc::new(RefCell::new(Vec::new())),
        source,
        max_context_tokens: 80_000,
    };
    let deps_uncomp = build_deps(&sess_uncomp, &model_uncomp);
    let err_uncomp = run_agent_turn(
        &deps_uncomp,
        ClaimTurnParams {
            conversation_id: "conv-400-uncomp".into(),
            ..claim()
        },
        ChatMessage::text("cur", ChatRole::User, "continue"),
        &mut NullTurnSink,
    )
    .await
    .unwrap_err();
    assert_eq!(
        err_uncomp.error_code,
        Some(desk_utils::error::DeskErrorCode::AI_CONTEXT_LIMIT_EXCEEDED.code())
    );
    assert_eq!(req_uncomp.borrow().len(), 1);
}

#[tokio::test]
async fn reasoning_projection_conflict_retracts_without_saving_and_retry_discards_without_latch() {
    use desk_agent_protocol::agent_event::{AgentEvent, AgentEventKind};
    struct ReasoningScriptModel {
        steps: RefCell<std::collections::VecDeque<(Option<&'static str>, ModelTurn)>>,
    }
    #[async_trait(?Send)]
    impl ModelSeam for ReasoningScriptModel {
        fn model_output_token_limit(&self, request: &ModelRequest) -> Result<i64, AgentError> {
            Ok(request
                .caller_output_hard_cap
                .unwrap_or(128_000)
                .min(128_000))
        }
        async fn context_policy(
            &self,
            _requirements: crate::model_capability::ModelRequirements,
        ) -> Result<crate::model_context::PinnedContextPolicy, AgentError> {
            crate::model_context::PinnedContextPolicy::new(
                SourceContextKey::derive(
                    WireProtocol::OpenAiChatCompletions,
                    "test",
                    "test",
                    "test",
                ),
                1,
                TEST_MODEL_CONTEXT_BYTES,
            )
            .map_err(model_context_error)
        }
        async fn call(
            &self,
            request: ModelRequest,
            sink: &mut dyn TurnSink,
        ) -> Result<ModelTurn, AgentError> {
            let (reasoning, mut turn) = self.steps.borrow_mut().pop_front().expect("scripted step");
            crate::model_input::lenient::normalize_model_turn(&mut turn, &request);
            if let Some(delta) = reasoning {
                sink.on_reasoning_delta(delta);
            }
            if !turn.text.is_empty() {
                sink.on_text_delta(&turn.text);
            }
            Ok(turn)
        }
    }

    let reg = vec![read_tool("sysinfo", Capability::SystemReadInfo)];
    let clock = || "2026-12-27T00:00:00Z".to_string();

    // 1. Retryable EmptyResponse emits PartialDiscarded(step 1) and does NOT lock out step 2.
    let sess_retry = MemSession::default();
    let empty_turn = ModelTurn {
        stop_reason: StopReason::EndTurn,
        provider_meta: ProviderResponseMeta {
            display_reasoning: Some("attempt one".into()),
            reasoning_observed: true,
            ..ProviderResponseMeta::without_reasoning(StopReason::EndTurn)
        },
        ..Default::default()
    };
    let ok_turn = ModelTurn {
        provider_meta: ProviderResponseMeta {
            display_reasoning: Some("attempt two".into()),
            reasoning_observed: true,
            ..ProviderResponseMeta::without_reasoning(StopReason::EndTurn)
        },
        ..answer("recovered")
    };
    let retry_model = ReasoningScriptModel {
        steps: RefCell::new(
            [
                (Some("attempt one"), empty_turn),
                (Some("attempt two"), ok_turn),
            ]
            .into(),
        ),
    };
    let tools = RecordingTools {
        calls: Rc::new(RefCell::new(vec![])),
        reply: "unused".into(),
    };
    let safety = SafetyScript {
        model_turn_results: RefCell::new(
            [Ok(safety_verdict(
                desk_agent_protocol::content_safety::ContentSafetyDecision::Allow,
                desk_agent_protocol::content_safety::ContentSafetyStage::Output,
            ))]
            .into(),
        ),
        ..Default::default()
    };
    let mut d = deps(&sess_retry, &retry_model, &tools, &reg, &clock);
    d.content_safety = crate::content_safety::ContentSafetyMode::Enforced {
        seam: &safety,
        context: safety_context(),
    };
    let retry_events: Rc<RefCell<Vec<AgentEvent>>> = Rc::new(RefCell::new(vec![]));
    let ev_sink = {
        let log = retry_events.clone();
        move |event: AgentEvent| log.borrow_mut().push(event)
    };
    let mut bridge = crate::stream::StreamingTurnSink::new(ev_sink, "req-retry");
    let outcome = run_agent_turn(
        &d,
        ClaimTurnParams {
            conversation_id: "conv-retry-reasoning".into(),
            ..claim()
        },
        ChatMessage::text("u1", ChatRole::User, "hi"),
        &mut bridge,
    )
    .await
    .unwrap();
    assert!(matches!(outcome, LoopOutcome::Answered(ref s) if s == "recovered"));
    {
        let evs = retry_events.borrow();
        let discarded = evs
            .iter()
            .find(|e| e.kind == AgentEventKind::PartialDiscarded)
            .expect("PartialDiscarded must be emitted before retry");
        assert_eq!(discarded.model_step_id, Some(1));
        assert!(!evs.iter().any(|e| e.kind == AgentEventKind::Retracted));
        assert!(
            evs.iter()
                .any(|e| e.kind == AgentEventKind::ReasoningPartial && e.model_step_id == Some(2))
        );
        assert!(evs.iter().any(|e| e.kind == AgentEventKind::Answer));
    }

    // 2. Projection conflict forces Retracted without persisting the turn or running tools.
    let sess_conflict = MemSession::default();
    let conflict_turn = ModelTurn {
        stop_reason: StopReason::ToolUse,
        tool_calls: vec![ToolCall {
            id: "c1".into(),
            name: "sysinfo".into(),
            arguments_json: "{}".into(),
        }],
        provider_meta: ProviderResponseMeta {
            display_reasoning: Some("different final".into()),
            reasoning_observed: true,
            ..tool_meta()
        },
        ..Default::default()
    };
    let conflict_model = ReasoningScriptModel {
        steps: RefCell::new([(Some("streamed prefix"), conflict_turn)].into()),
    };
    let calls = Rc::new(RefCell::new(vec![]));
    let conflict_tools = RecordingTools {
        calls: calls.clone(),
        reply: "must not run".into(),
    };
    let d_conflict = deps(
        &sess_conflict,
        &conflict_model,
        &conflict_tools,
        &reg,
        &clock,
    );
    let conflict_events: Rc<RefCell<Vec<AgentEvent>>> = Rc::new(RefCell::new(vec![]));
    let ev_sink2 = {
        let log = conflict_events.clone();
        move |event: AgentEvent| log.borrow_mut().push(event)
    };
    let mut bridge2 = crate::stream::StreamingTurnSink::new(ev_sink2, "req-conflict");
    let err = run_agent_turn(
        &d_conflict,
        ClaimTurnParams {
            conversation_id: "conv-conflict-reasoning".into(),
            ..claim()
        },
        ChatMessage::text("u1", ChatRole::User, "hi"),
        &mut bridge2,
    )
    .await
    .unwrap_err();
    assert!(!err.retryable);
    assert!(calls.borrow().is_empty());
    assert!(
        conflict_events
            .borrow()
            .iter()
            .any(|e| e.kind == AgentEventKind::Retracted)
    );
    assert!(bridge2.is_terminated());
    assert!(
        !sess_conflict
            .inner
            .borrow()
            .as_ref()
            .unwrap()
            .conversation
            .iter()
            .any(|m| m.role == ChatRole::Assistant)
    );
}

struct DeferredSafetyMem {
    inner: MemSession,
    staged: RefCell<Vec<Option<crate::content_safety::DeferredOutputReview>>>,
    active_review_turn: RefCell<Option<String>>,
    fail_save_response: std::cell::Cell<bool>,
    inject_n_plus_1_after_save_response: std::cell::Cell<bool>,
    committed_settles: RefCell<u32>,
}

impl DeferredSafetyMem {
    fn new(session: Option<PersistedAgentSession>) -> Self {
        Self {
            inner: MemSession {
                inner: RefCell::new(session),
                ..Default::default()
            },
            staged: RefCell::new(Vec::new()),
            active_review_turn: RefCell::new(None),
            fail_save_response: std::cell::Cell::new(false),
            inject_n_plus_1_after_save_response: std::cell::Cell::new(false),
            committed_settles: RefCell::new(0),
        }
    }
}

#[async_trait(?Send)]
impl SessionSeam for DeferredSafetyMem {
    async fn claim_turn(
        &self,
        params: ClaimTurnParams,
    ) -> Result<PersistedAgentSession, ClaimError> {
        self.inner.claim_turn(params).await
    }

    async fn save(&self, session: &mut PersistedAgentSession) -> Result<(), AgentError> {
        self.inner.save(session).await
    }

    async fn save_response(
        &self,
        session: &mut PersistedAgentSession,
        seen: &[crate::subagent::seen::SeenTask],
    ) -> Result<(), AgentError> {
        if self.fail_save_response.get() {
            return Err(AgentError {
                kind: AgentErrorKind::Internal,
                message: "synthetic save_response failure".into(),
                retryable: true,
                safe_for_model: false,
                error_code: None,
            });
        }
        self.inner.save_response(session, seen).await?;
        if self.inject_n_plus_1_after_save_response.get() {
            *self.inner.latest_revision.borrow_mut() = Some(session.input_revision + 1);
            if let Some(stored) = self.inner.inner.borrow_mut().as_mut() {
                stored.latest_input_seq = session.latest_input_seq + 1;
                stored.input_revision = session.input_revision + 1;
                stored.version = session.version + 1;
            }
        }
        Ok(())
    }

    fn stage_deferred_output_review(
        &self,
        review: Option<crate::content_safety::DeferredOutputReview>,
    ) {
        *self.active_review_turn.borrow_mut() = review.as_ref().map(|item| item.turn_id.clone());
        self.staged.borrow_mut().push(review);
    }

    fn has_staged_output_review_for_turn(&self, turn_id: &str) -> bool {
        self.active_review_turn.borrow().as_deref() == Some(turn_id)
    }

    async fn reserve_delegation_call(
        &self,
        session: &PersistedAgentSession,
        logical_id: &str,
        kind: crate::subagent::reservation::DelegationCallKind,
        arguments_sha256: &str,
        upper: crate::goal::GoalUsage,
        _now: &str,
    ) -> Result<crate::subagent::reservation::CallAdmission, AgentError> {
        let Some(identity) = session.agent_role.subagent() else {
            return Ok(crate::subagent::reservation::CallAdmission::Untracked);
        };
        let receipt = crate::subagent::reservation::DelegationCallReservation {
            adjustment_budget_group_id: None,
            reservation_id: "deferred-safety-receipt".into(),
            logical_call_id: logical_id.into(),
            root_conversation_id: identity.root_conversation_id.clone(),
            conversation_id: session.conversation_id.clone(),
            ledger: crate::subagent::reservation::CallLedger::SubAgent {
                subagent_id: identity.subagent_id.clone(),
                activation: 1,
            },
            kind,
            arguments_sha256: arguments_sha256.into(),
            input_revision: session.input_revision,
            control_revision: session.control_revision,
            planning_lease_token: Some(session.lease_token),
            review_authority: None,
            upper: crate::subagent::budget::Usage {
                model_calls: u64::from(upper.model_calls),
                tool_calls: u64::from(upper.tool_calls),
                tokens: upper.total_tokens().unwrap(),
            },
        };
        Ok(crate::subagent::reservation::CallAdmission::Reserved(
            receipt,
        ))
    }

    async fn settle_delegation_call(
        &self,
        _reservation: &crate::subagent::reservation::DelegationCallReservation,
        _settlement: crate::seam::DelegationCallSettlement,
        _now: &str,
    ) -> Result<(), AgentError> {
        Ok(())
    }

    async fn load_claimed_goal(
        &self,
        session: &PersistedAgentSession,
    ) -> Result<crate::goal::GoalRun, AgentError> {
        self.inner.load_claimed_goal(session).await
    }

    async fn reserve_goal_budget(
        &self,
        session: &PersistedAgentSession,
        id: &str,
        upper: crate::goal::GoalUsage,
        now: &str,
    ) -> Result<(), AgentError> {
        self.inner
            .reserve_goal_budget(session, id, upper, now)
            .await
    }

    async fn settle_goal_budget(
        &self,
        session: &PersistedAgentSession,
        id: &str,
        actual: crate::goal::GoalUsage,
        now: &str,
    ) -> Result<(), AgentError> {
        self.inner
            .settle_goal_budget(session, id, actual, now)
            .await
    }

    async fn settle_goal_slice(
        &self,
        session: &mut PersistedAgentSession,
        end: &crate::goal::GoalSegmentEnd,
        fingerprints: &[String],
        now: &str,
    ) -> Result<(), AgentError> {
        self.inner
            .settle_goal_slice(session, end, fingerprints, now)
            .await
    }

    async fn latest_input_revision(
        &self,
        conversation_id: &str,
    ) -> Result<Option<u64>, AgentError> {
        self.inner.latest_input_revision(conversation_id).await
    }

    async fn settle_superseded(
        &self,
        stale_session: &PersistedAgentSession,
        now: &str,
    ) -> Result<bool, AgentError> {
        self.inner.settle_superseded(stale_session, now).await
    }

    async fn settle_committed_answer(
        &self,
        stale_session: &PersistedAgentSession,
        _now: &str,
    ) -> Result<bool, AgentError> {
        *self.committed_settles.borrow_mut() += 1;
        let mut slot = self.inner.inner.borrow_mut();
        if let Some(stored) = slot.as_mut()
            && stored.current_turn_id == stale_session.current_turn_id
        {
            stored.turn_state = TurnState::Idle;
            stored.terminal_error = None;
            return Ok(true);
        }
        Ok(false)
    }
}

fn async_safety_context(enabled: bool) -> crate::content_safety::SafetyContext {
    let mut ctx = safety_context();
    ctx.async_output_review_enabled = enabled;
    ctx
}

fn ai_agent_session(now: &str) -> PersistedAgentSession {
    let mut session = PersistedAgentSession::new("conv", "actor", "device", 1, scope(), now);
    session.surface = AgentSessionSurface::AiAgent;
    session
}

#[tokio::test]
async fn async_output_review_defers_interactive_main_plain_answer_and_clears_on_save_error() {
    let now = "2026-06-20T00:00:00Z";
    let clock = || now.to_string();
    let tools = RecordingTools {
        calls: Rc::new(RefCell::new(vec![])),
        reply: String::new(),
    };
    let registry = vec![];
    let answer_with_reasoning = |text: &str, reasoning: &str| {
        let mut turn = answer(text);
        turn.provider_meta.display_reasoning = Some(reasoning.into());
        turn
    };

    // 1. Eligible main-agent plain-text answer skips sync review and stages deferred review.
    let store = DeferredSafetyMem::new(Some(ai_agent_session(now)));
    let model = ScriptModel {
        turns: RefCell::new([answer_with_reasoning("final answer", "step-by-step")].into()),
        requests: Rc::new(RefCell::new(vec![])),
    };
    let safety = SafetyScript::default();
    let mut d = deps(&store.inner, &model, &tools, &registry, &clock);
    d.session_seam = &store;
    d.content_safety = crate::content_safety::ContentSafetyMode::Enforced {
        seam: &safety,
        context: async_safety_context(true),
    };
    let outcome = run_agent_turn(
        &d,
        claim(),
        ChatMessage::text("u1", ChatRole::User, "diagnose"),
        &mut NullTurnSink,
    )
    .await
    .unwrap();
    assert_eq!(outcome, LoopOutcome::Answered("final answer".into()));
    assert!(safety.model_turn_requests.borrow().is_empty());
    {
        let staged = store.staged.borrow();
        assert_eq!(staged.len(), 1);
        let review = staged[0].as_ref().expect("deferred review must be staged");
        assert_eq!(review.turn_id, claim().turn_id);
        assert_eq!(
            review.surface,
            desk_agent_protocol::content_safety::ContentSafetySurface::AgentAnswer
        );
        assert_eq!(
            review.review_text,
            crate::reasoning_display::review_text("final answer", Some("step-by-step"))
        );
        assert_eq!(review.original_allowed_intent, "diagnose the device");
        assert!(
            store
                .inner
                .inner
                .borrow()
                .as_ref()
                .unwrap()
                .conversation
                .iter()
                .any(|msg| msg.message_id == review.message_id && msg.text == "final answer")
        );
    }

    // 2. save_response failure clears the staged review before propagating the error.
    let failing_store = DeferredSafetyMem::new(Some(ai_agent_session(now)));
    failing_store.fail_save_response.set(true);
    let failing_model = ScriptModel {
        turns: RefCell::new([answer_with_reasoning("unsaved", "thinking")].into()),
        requests: Rc::new(RefCell::new(vec![])),
    };
    let failing_safety = SafetyScript::default();
    let mut d_fail = deps(
        &failing_store.inner,
        &failing_model,
        &tools,
        &registry,
        &clock,
    );
    d_fail.session_seam = &failing_store;
    d_fail.content_safety = crate::content_safety::ContentSafetyMode::Enforced {
        seam: &failing_safety,
        context: async_safety_context(true),
    };
    assert!(
        run_agent_turn(
            &d_fail,
            claim(),
            ChatMessage::text("u1", ChatRole::User, "diagnose"),
            &mut NullTurnSink,
        )
        .await
        .is_err()
    );
    assert!(failing_safety.model_turn_requests.borrow().is_empty());
    {
        let fail_staged = failing_store.staged.borrow();
        assert_eq!(fail_staged.len(), 2);
        assert!(fail_staged[0].is_some());
        assert!(fail_staged[1].is_none());
    }
    assert!(!failing_store.has_staged_output_review_for_turn(&claim().turn_id));

    // 3. Concurrent N+1 after save_response settles via settle_committed_answer, not Superseded.
    let race_store = DeferredSafetyMem::new(Some(ai_agent_session(now)));
    race_store.inject_n_plus_1_after_save_response.set(true);
    let race_model = ScriptModel {
        turns: RefCell::new([answer("committed plain text")].into()),
        requests: Rc::new(RefCell::new(vec![])),
    };
    let race_safety = SafetyScript::default();
    let mut d_race = deps(&race_store.inner, &race_model, &tools, &registry, &clock);
    d_race.session_seam = &race_store;
    d_race.content_safety = crate::content_safety::ContentSafetyMode::Enforced {
        seam: &race_safety,
        context: async_safety_context(true),
    };
    let race_outcome = run_agent_turn(
        &d_race,
        claim(),
        ChatMessage::text("u1", ChatRole::User, "diagnose"),
        &mut NullTurnSink,
    )
    .await
    .unwrap();
    assert_eq!(
        race_outcome,
        LoopOutcome::Answered("committed plain text".into())
    );
    assert!(race_safety.model_turn_requests.borrow().is_empty());
    assert_eq!(*race_store.inner.superseded_settles.borrow(), 0);
    assert_eq!(*race_store.committed_settles.borrow(), 1);
}

#[tokio::test]
async fn async_output_review_keeps_sync_for_non_eligible_turns() {
    use desk_agent_protocol::content_safety::{ContentSafetyDecision, ContentSafetyStage};

    let now = "2026-06-20T00:00:00Z";
    let at = desk_utils::datetime::parse_rfc3339(now)
        .map(desk_utils::datetime::unix_millis)
        .unwrap() as u64;
    let clock = || now.to_string();
    let tools = RecordingTools {
        calls: Rc::new(RefCell::new(vec![])),
        reply: String::new(),
    };
    let registry = vec![read_tool("sysinfo", Capability::SystemReadInfo)];

    #[derive(Debug)]
    enum Case {
        FlagDisabled,
        Coordinator,
        SubAgent,
        InvokeTools,
        Adjustment,
        GoalContinuation,
        ScheduledTask,
        IssueSubscription,
    }

    for case in [
        Case::FlagDisabled,
        Case::Coordinator,
        Case::SubAgent,
        Case::InvokeTools,
        Case::Adjustment,
        Case::GoalContinuation,
        Case::ScheduledTask,
        Case::IssueSubscription,
    ] {
        let mut session = ai_agent_session(now);
        let mut turn = answer("plain answer");
        let mut params = claim();
        let mut enabled = true;
        let mut goal = None;
        let mut user_message = ChatMessage::text("u1", ChatRole::User, "diagnose");

        match case {
            Case::FlagDisabled => {
                enabled = false;
            }
            Case::Coordinator => {
                session.agent_role = crate::subagent::AgentRole::Coordinator {
                    workbench_id: "wb".into(),
                    request_id: Some("req".into()),
                    issue_source: None,
                };
            }
            Case::SubAgent => {
                session.agent_role = crate::subagent::AgentRole::subagent_for_test("root");
            }
            Case::InvokeTools => {
                turn = tool_use("call-1", "sysinfo");
            }
            Case::Adjustment => {
                params.trigger_origin = TriggerOrigin::ProposalDecision;
                let wait = crate::owner_question::OwnerQuestionWait {
                    view: desk_agent_protocol::ai_agent::owner_question::OwnerQuestionView {
                        wait_id: "wait-1".into(),
                        prompt:
                            desk_agent_protocol::ai_agent::owner_question::OwnerPrompt::FollowUp {
                                text: "adjust".into(),
                            },
                        deadline_unix_ms: None,
                    },
                    open: false,
                    resumed_from: None,
                    needs_adjustment: true,
                    issuing_message_id: "u1".into(),
                    goal: None,
                };
                session.owner_question = Some(Box::new(wait));
            }
            Case::GoalContinuation => {
                params.trigger_origin = TriggerOrigin::GoalContinuation;
                session.input_revision = 1;
                session.latest_input_seq = 1;
                session.begin_focus_epoch(1, Vec::<String>::new()).unwrap();
                let destination = desk_agent_protocol::data_lineage::DestinationIdentity::Model {
                    connection_id: "gateway".into(),
                    connection_revision: 1,
                    model_id: "model".into(),
                    profile_revision: 1,
                };
                user_message = crate::model_message_labels::model_bound_user_message(
                    "u1".into(),
                    "Finish report".into(),
                    destination,
                )
                .unwrap();
                let mut g = crate::goal::GoalRun::new(
                    "goal".into(),
                    "conv".into(),
                    "actor".into(),
                    crate::dynamic_run::AgentInputTarget::fixed("device".into()),
                    "device".into(),
                    "Finish report".into(),
                    "u1".into(),
                    crate::goal::GoalOpening::OwnerRequest,
                    crate::goal::GoalModelBinding {
                        connection_id: "gateway".into(),
                        connection_revision: 1,
                        profile_revision: 1,
                        model_id: "model".into(),
                    },
                    1,
                    at - 1000,
                    crate::goal::GoalLimits {
                        model_tokens: 10_000_000,
                        ..crate::goal::GoalLimits::default()
                    },
                )
                .unwrap();
                g.claim_slice(at).unwrap();
                session.begin_goal_segment("goal", "u1", 1, 1, 1).unwrap();
                goal = Some(g);
            }
            Case::ScheduledTask => {
                params.trigger_origin = TriggerOrigin::ScheduledTask;
            }
            Case::IssueSubscription => {
                params.trigger_origin = TriggerOrigin::IssueSubscription;
            }
        }

        let store = DeferredSafetyMem::new(Some(session));
        *store.inner.goal.borrow_mut() = goal;
        let model = ScriptModel {
            turns: RefCell::new([turn].into()),
            requests: Rc::new(RefCell::new(vec![])),
        };
        let safety = SafetyScript {
            model_turn_results: RefCell::new(
                [Ok(safety_verdict(
                    ContentSafetyDecision::Block,
                    ContentSafetyStage::Output,
                ))]
                .into(),
            ),
            ..Default::default()
        };
        let mut d = deps(&store.inner, &model, &tools, &registry, &clock);
        d.session_seam = &store;
        d.content_safety = crate::content_safety::ContentSafetyMode::Enforced {
            seam: &safety,
            context: async_safety_context(enabled),
        };
        let outcome = run_agent_turn(&d, params, user_message, &mut NullTurnSink)
            .await
            .unwrap();
        assert_eq!(
            outcome,
            LoopOutcome::ContentRejected(ContentSafetyDecision::Block),
            "case {case:?} must keep synchronous safety review"
        );
        assert_eq!(
            safety.model_turn_requests.borrow().len(),
            1,
            "case {case:?} must invoke sync review exactly once"
        );
        assert!(
            store.staged.borrow().is_empty(),
            "case {case:?} must never stage deferred output review"
        );
    }
}
