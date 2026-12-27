//! Frozen action-result provenance and immutable, generation-bound receipts.
//! These records alone never authorize an effect or an export. Exact commands
//! additionally freeze a bounded interpretation context, which runtimes must
//! validate against durable dispatch, current ownership and revocation state.

use desk_agent_protocol::{
    AgentError, AgentErrorKind,
    computer_use::{ComputerActionCompleted, ComputerActionOutput},
    data_lineage::{ContentRef, DataEnvelope, DataProvenance, RetentionBoundary, Sensitivity},
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{
    action_turn_fence::AgentTurnFence,
    chat::{ChatRole, ToolCall},
    provider_registry::ProviderRegistry,
    seam::ToolRunOutput,
    session::{ActionIdentity, PersistedAgentSession},
};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ActionResultOrigin {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command_completion: Option<crate::command_completion::CommandCompletionContext>,
    pub schema_version: u16,
    pub turn_fence: AgentTurnFence,
    pub tool_call_id: String,
    pub provider_id: String,
    pub tool_name: String,
    pub source_object_id: String,
    pub source_envelope_ids: Vec<String>,
    pub sensitivity: Sensitivity,
    pub retention: RetentionBoundary,
    pub ephemeral: bool,
}

impl ActionResultOrigin {
    /// An exact command produces new device data. Freeze its result window
    /// at dispatch, independently of the model proposal's cache TTL.
    /// `confirmation` is the plan the host verified for this call; the
    /// original assistant call, found by its id, must name the same device
    /// and native input. Dispatch still requires the caller's live one-shot
    /// grant reservation.
    pub fn capture_confirmed_command(
        registry: &ProviderRegistry,
        session: &PersistedAgentSession,
        confirmation: &crate::command_confirmation::CommandConfirmation,
        call: &ToolCall,
        now_unix_ms: u64,
    ) -> Result<Self, AgentError> {
        if call.name != crate::command_confirmation::COMMAND_TOOL {
            return Err(invalid());
        }
        let target_device_id = confirmation.target_device_id.as_str();
        let message = session
            .conversation
            .iter()
            .rev()
            .find(|message| {
                message.role == ChatRole::Assistant
                    && message
                        .tool_calls
                        .iter()
                        .any(|candidate| candidate.id == call.id && candidate.name == call.name)
            })
            .ok_or_else(invalid)?;
        let original = message
            .tool_calls
            .iter()
            .find(|candidate| candidate.id == call.id)
            .ok_or_else(invalid)?;
        // A single-target session may omit `target_ref`; the original call
        // then resolves to the only admitted device.
        let mut arguments: serde_json::Value =
            serde_json::from_str(&original.arguments_json).map_err(|_| invalid())?;
        let reference = arguments
            .as_object_mut()
            .ok_or_else(invalid)?
            .remove("target_ref");
        let device = if session.has_admitted_agent_input() {
            let explicit = match &reference {
                Some(value) => Some(
                    session
                        .agent_request_device(value.as_str().ok_or_else(invalid)?)
                        .ok_or_else(invalid)?
                        .device_id
                        .as_str(),
                ),
                None => None,
            };
            session
                .resolve_agent_action_device(explicit, None)
                .map_err(|_| invalid())?
        } else if reference.is_none() {
            session.device_id.as_str()
        } else {
            return Err(invalid());
        };
        if device != target_device_id {
            return Err(invalid());
        }
        let canonical =
            crate::permission_tools::canonical_tool_permission_input_json(&call.name, arguments)
                .map_err(|_| invalid())?;
        confirmation.validate(&canonical)?;
        let parent = message.data_envelope.as_ref().ok_or_else(invalid)?;
        if crate::model_egress::envelope_expires_by(parent, now_unix_ms) {
            return Err(invalid());
        }
        let [destination] = parent.allowed_destinations.as_slice() else {
            return Err(invalid());
        };
        // A background command runs without a time limit: its window opens
        // when it settles (`open_command_notification_window`).
        let completion = if confirmation.plan.run_mode.is_background() {
            crate::command_completion::CommandCompletionContext::capture_background(
                session,
                destination.clone(),
                now_unix_ms,
            )?
        } else {
            crate::command_completion::CommandCompletionContext::capture(
                session,
                destination.clone(),
                now_unix_ms,
                confirmation.plan.timeout_ms,
            )?
        };
        let mut origin =
            Self::capture_with_parent(registry, session, target_device_id, call, parent)?;
        origin.retention.expires_at_unix_ms = completion.expires_at_unix_ms;
        origin.command_completion = Some(completion);
        origin.validate()?;
        Ok(origin)
    }

    /// Open the exit-notification window of a background command at its first
    /// durable terminal time, for both its interpretation context and the
    /// retention of its result. An origin whose window is set is unchanged.
    pub fn open_command_notification_window(
        &mut self,
        terminal_at_unix_ms: u64,
    ) -> Result<(), AgentError> {
        let completion = self.command_completion.as_mut().ok_or_else(invalid)?;
        completion.open_notification_window(terminal_at_unix_ms)?;
        self.retention.expires_at_unix_ms = completion.expires_at_unix_ms;
        self.validate()
    }

    pub fn capture_bound(
        registry: &ProviderRegistry,
        session: &PersistedAgentSession,
        device: &str,
        call: &crate::resolved_call::ResolvedCall,
    ) -> Result<Self, AgentError> {
        let parent = call.verify(session, device)?;
        Self::capture_with_parent(registry, session, device, call, parent)
    }

    /// Check a committed work item, never mint authority for a new dispatch.
    pub fn verify_stored(
        &self,
        registry: &ProviderRegistry,
        session: &PersistedAgentSession,
        device: &str,
        native: &ToolCall,
        proposal: Option<&crate::resolved_call::ActionProposal>,
    ) -> Result<(), AgentError> {
        let parent = if let Some(proposal) = proposal {
            if native.id != proposal.call_id() || !proposal.admits_target(session, device) {
                return Err(invalid());
            }
            proposal.parent(session, &native.name)?
        } else {
            Self::recorded_parent(session, native)?
        };
        let mut expected = Self::capture_with_parent(registry, session, device, native, parent)?;
        if let Some(context) = &self.command_completion {
            if native.name != crate::command_confirmation::COMMAND_TOOL
                || context.context != crate::command_completion::session_context(session)
            {
                return Err(invalid());
            }
            expected.retention.expires_at_unix_ms = context.expires_at_unix_ms;
            expected.command_completion = Some(context.clone());
        }
        if expected != *self {
            return Err(invalid());
        }
        Ok(())
    }

    fn recorded_parent<'a>(
        session: &'a PersistedAgentSession,
        call: &ToolCall,
    ) -> Result<&'a DataEnvelope, AgentError> {
        let mut matches = session
            .conversation
            .iter()
            .filter(|m| m.role == ChatRole::Assistant)
            .flat_map(|m| {
                m.tool_calls
                    .iter()
                    .filter(|c| c.id == call.id)
                    .map(move |c| (m, c))
            });
        let (m, c) = matches.next().ok_or_else(invalid)?;
        if matches.next().is_some() || c.name != call.name {
            return Err(invalid());
        }
        m.data_envelope.as_ref().ok_or_else(invalid)
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn capture(
        registry: &ProviderRegistry,
        session: &PersistedAgentSession,
        call: &ToolCall,
    ) -> Result<Self, AgentError> {
        Self::capture_for_device(registry, session, &session.device_id, call)
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn capture_for_device(
        registry: &ProviderRegistry,
        session: &PersistedAgentSession,
        device: &str,
        call: &ToolCall,
    ) -> Result<Self, AgentError> {
        Self::capture_bound(
            registry,
            session,
            device,
            &crate::resolved_call::ResolvedCall::fixture(call),
        )
    }

    /// Freeze the origin of `call` issued under the `parent` envelope.
    fn capture_with_parent(
        registry: &ProviderRegistry,
        session: &PersistedAgentSession,
        target_device_id: &str,
        call: &ToolCall,
        parent: &DataEnvelope,
    ) -> Result<Self, AgentError> {
        let capability = registry
            .capability_for_tool(&call.name)
            .ok_or_else(invalid)?;
        let provider = registry
            .provider_for_capability(&capability.wire.capability_id)
            .ok_or_else(invalid)?;
        let mut source = crate::model_message_labels::composed_envelope(
            &crate::model_content::ModelContent::builder()
                .unverified(&crate::model_content::Unverified::new(
                    "action result origin",
                ))
                .build(),
            Some(parent),
            &call.id,
            crate::model_message_labels::ServerResultSource::FreezeActionResultOrigin,
            false,
        )?;
        // The host has already admitted this target. Source binding uses the
        // same device-scoped identity as the eventual receipt.
        let source_object_id = format!("{target_device_id}:{}", call.id);
        if let Some(envelope) = source.as_mut() {
            envelope.provenance.source_object_id = Some(source_object_id.clone());
        }
        crate::agent_loop::bind_tool_input_envelopes(session, call, &mut source)?;
        let source = source.ok_or_else(invalid)?;
        let mut retention = source.retention;
        let mut sensitivity = source.sensitivity.max(Sensitivity::Sensitive);
        for id in &source.provenance.source_envelope_ids {
            let envelope = session
                .conversation
                .iter()
                .filter_map(|message| message.data_envelope.as_ref())
                .chain(
                    session
                        .context_attachments
                        .iter()
                        .map(|attachment| &attachment.envelope),
                )
                .find(|envelope| &envelope.envelope_id == id)
                .ok_or_else(invalid)?;
            envelope.validate().map_err(|_| invalid())?;
            sensitivity = sensitivity.max(envelope.sensitivity);
            retention = retention.most_restrictive(envelope.retention);
            if let ContentRef::EphemeralObservation {
                expires_at_unix_ms, ..
            } = envelope.content
            {
                retention = retention.most_restrictive(RetentionBoundary {
                    expires_at_unix_ms: Some(expires_at_unix_ms),
                    delete_with_run: true,
                });
            }
        }
        // A confirmed native text mutation produces a new device observation:
        // its status, new file version and recovery location are not a replay
        // of the source read's bytes. Keep the current model proposal's frozen
        // boundary, rather than the older read's remaining observation TTL.
        // Source identity/version/expiry and the live exact grant are still
        // checked at dispatch; sensitivity and lineage remain conservative.
        if crate::provider_preflight::text_file::TextMutationPreflight::is_exact_r3_file_mutation(
            &call.name,
        ) {
            retention = parent.retention;
            if let ContentRef::EphemeralObservation {
                expires_at_unix_ms, ..
            } = parent.content
            {
                retention = retention.most_restrictive(RetentionBoundary {
                    expires_at_unix_ms: Some(expires_at_unix_ms),
                    delete_with_run: true,
                });
            }
        }
        let origin = Self {
            command_completion: None,
            schema_version: 1,
            turn_fence: AgentTurnFence::for_device(session, target_device_id)?
                .ok_or_else(invalid)?,
            tool_call_id: call.id.clone(),
            provider_id: provider.wire.provider_id.clone(),
            tool_name: call.name.clone(),
            source_object_id,
            source_envelope_ids: source.provenance.source_envelope_ids,
            sensitivity,
            retention,
            ephemeral: crate::browser_model_ids::is_browser_tool(&call.name),
        };
        origin.validate()?;
        Ok(origin)
    }

    pub fn validate(&self) -> Result<(), AgentError> {
        if let Some(completion) = &self.command_completion {
            completion.validate()?;
            if self.tool_name != crate::command_confirmation::COMMAND_TOOL
                || self.ephemeral
                || self.retention.expires_at_unix_ms != completion.expires_at_unix_ms
            {
                return Err(invalid());
            }
        }
        self.turn_fence.validate()?;
        self.retention.validate().map_err(|_| invalid())?;
        if self.schema_version != 1
            || self.sensitivity < Sensitivity::Sensitive
            || self.source_envelope_ids.is_empty()
            || [
                &self.tool_call_id,
                &self.provider_id,
                &self.tool_name,
                &self.source_object_id,
            ]
            .iter()
            .any(|value| {
                value.is_empty() || value.len() > 512 || value.chars().any(char::is_control)
            })
            || self
                .source_envelope_ids
                .windows(2)
                .any(|pair| pair[0] >= pair[1])
        {
            return Err(invalid());
        }
        DataProvenance {
            source_provider_id: self.provider_id.clone(),
            source_tool_name: self.tool_name.clone(),
            source_object_id: Some(self.source_object_id.clone()),
            source_envelope_ids: self.source_envelope_ids.clone(),
        }
        .validate()
        .map_err(|_| invalid())
    }

    pub fn receipt(
        &self,
        action: ActionIdentity,
        attempt: u32,
        received_at_unix_ms: u64,
        output: &ToolRunOutput,
    ) -> Result<ActionResultReceipt, AgentError> {
        self.validate()?;
        if action.work_id <= 0
            || attempt == 0
            || received_at_unix_ms == 0
            || [&action.action_request_id, &action.execution_id]
                .iter()
                .any(|id| {
                    id.trim().is_empty() || id.len() > 256 || id.chars().any(char::is_control)
                })
        {
            return Err(invalid());
        }
        let bytes = crate::model_egress::message_payload_bytes(
            &output.content,
            output.image_data_url.as_deref(),
        )
        .map_err(|_| invalid())?;
        if bytes.is_empty() {
            return Err(invalid());
        }
        let digest = hash(&bytes);
        let key = hash(&serde_json::to_vec(&(&action, attempt, &digest)).map_err(|_| invalid())?);
        let artifact = serde_json::from_str::<ComputerActionCompleted>(&output.content)
            .ok()
            .and_then(|completion| match completion.output {
                Some(
                    ComputerActionOutput::FileArtifact(artifact)
                    | ComputerActionOutput::TextCreate(
                        desk_agent_protocol::computer_use::TextCreateOutput {
                            artifact: Some(artifact),
                            ..
                        },
                    ),
                ) if completion.result
                    == desk_agent_protocol::computer_use::ComputerActionResultClass::Verified
                    && artifact.validate().is_ok() =>
                {
                    Some(artifact)
                }
                _ => None,
            });
        let expiry = received_at_unix_ms
            .checked_add(5 * 60 * 1000)
            .ok_or_else(invalid)?;
        let retention = self.retention.most_restrictive(RetentionBoundary {
            expires_at_unix_ms: self.ephemeral.then_some(expiry),
            delete_with_run: artifact.is_none(),
        });
        let envelope = DataEnvelope {
            schema_version: desk_agent_protocol::data_lineage::DATA_ENVELOPE_SCHEMA_VERSION,
            envelope_id: format!("action-result-{key}"),
            content: if self.ephemeral {
                ContentRef::EphemeralObservation {
                    observation_id: format!("action-observation-{key}"),
                    size_bytes: bytes.len() as u64,
                    expires_at_unix_ms: retention.expires_at_unix_ms.unwrap_or(expiry),
                }
            } else {
                ContentRef::ImmutableBlob {
                    blob_id: format!("action-content-{key}"),
                    sha256: digest.clone(),
                    size_bytes: bytes.len() as u64,
                    media_type: "text/plain;charset=utf-8".into(),
                }
            },
            provenance: DataProvenance {
                source_provider_id: self.provider_id.clone(),
                source_tool_name: self.tool_name.clone(),
                source_object_id: Some(self.source_object_id.clone()),
                source_envelope_ids: self.source_envelope_ids.clone(),
            },
            sensitivity: self.sensitivity,
            allowed_destinations: vec![],
            retention,
        };
        envelope.validate().map_err(|_| invalid())?;
        Ok(ActionResultReceipt {
            directory_registration: output.directory_registration,
            schema_version: 2,
            origin_digest_sha256: hash(&serde_json::to_vec(self).map_err(|_| invalid())?),
            action,
            attempt,
            received_at_unix_ms,
            result_sha256: digest,
            envelope,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ActionResultReceipt {
    /// Frozen by the original host transaction, never derived from a replay.
    pub directory_registration: bool,
    pub schema_version: u16,
    pub origin_digest_sha256: String,
    pub action: ActionIdentity,
    pub attempt: u32,
    pub received_at_unix_ms: u64,
    /// Digest of the device result bytes. A replayed completion must report the
    /// same result; an ephemeral label carries no digest of its own.
    pub result_sha256: String,
    pub envelope: DataEnvelope,
}

impl ActionResultReceipt {
    pub fn validate_for(
        &self,
        origin: &ActionResultOrigin,
        action: ActionIdentity,
        attempt: u32,
        output: &ToolRunOutput,
    ) -> Result<(), AgentError> {
        if self != &origin.receipt(action, attempt, self.received_at_unix_ms, output)? {
            return Err(invalid());
        }
        Ok(())
    }
}

fn hash(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn invalid() -> AgentError {
    AgentError {
        kind: AgentErrorKind::Internal,
        message: "invalid frozen action result provenance".into(),
        retryable: false,
        safe_for_model: false,
        error_code: None,
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::chat::{ChatMessage, ToolCallRef};
    use desk_agent_protocol::{AgentScope, data_lineage::DestinationIdentity};

    pub(crate) fn prepared() -> (PersistedAgentSession, ToolCall) {
        let mut session = PersistedAgentSession::new(
            "run",
            "owner",
            "device",
            1,
            AgentScope {
                granted: vec![],
                expires_at: None,
                policy_name: None,
            },
            "now",
        );
        session.surface = crate::session::AgentSessionSurface::AiAgent;
        session.input_revision = 1;
        session.latest_input_seq = 1;
        session
            .begin_turn("turn", None, None, 1, session.scope_snapshot.clone(), "now")
            .unwrap();
        let mut user = crate::model_message_labels::model_bound_user_message(
            "user".into(),
            "PRIVATE REQUIREMENT".into(),
            DestinationIdentity::Model {
                connection_id: "test-model".into(),
                connection_revision: 1,
                model_id: "model".into(),
                profile_revision: 1,
            },
        )
        .unwrap();
        user.data_envelope.as_mut().unwrap().sensitivity = Sensitivity::Secret;
        let call = ToolCall {
            id: "call".into(),
            name: "browser_navigate".into(),
            arguments_json: "{}".into(),
        };
        let mut proposal = ChatMessage::agent_tool_calls(
            "proposal",
            "proposal",
            vec![ToolCallRef {
                id: call.id.clone(),
                name: call.name.clone(),
                arguments_json: call.arguments_json.clone(),
            }],
        );
        let mut parent = crate::model_message_labels::named_envelope(
            &crate::model_content::ModelContent::builder()
                .unverified(&crate::model_content::Unverified::new(&proposal.text))
                .build(),
            user.data_envelope.as_ref(),
            &call.id,
            "test_model_output",
            false,
        )
        .unwrap()
        .unwrap();
        parent.content = ContentRef::EphemeralObservation {
            observation_id: "original-observation".into(),
            size_bytes: proposal.text.len() as u64,
            expires_at_unix_ms: 7000,
        };
        proposal.data_envelope = Some(parent);
        proposal.turn_id = Some("turn".into());
        session.conversation.extend([user, proposal]);
        (session, call)
    }

    #[test]
    fn selected_device_routing_preserves_the_issued_input() {
        let (mut session, mut call) = prepared();
        session.device_id.clear();
        session
            .bind_agent_input_targets(&[crate::dynamic_run::AgentInputTarget {
                reference: "target".into(),
                device_id: "42".into(),
                member_generation: Some(1),
            }])
            .unwrap();
        call.arguments_json =
            serde_json::json!({"target":{"url":"https://example.com/"}}).to_string();
        session.conversation.last_mut().unwrap().tool_calls[0] = call.to_ref();
        let bound =
            crate::resolved_call::ResolvedCall::resolve(&call, &session, "proposal", 1, None)
                .unwrap();
        let (reference, native) = bound.split_device().unwrap();
        assert_eq!(reference, "target");
        let registry = crate::ai_agent::ai_agent_provider_registry_ref();
        assert!(ActionResultOrigin::capture_bound(registry, &session, "42", &bound).is_err());
        let origin = ActionResultOrigin::capture_bound(registry, &session, "42", &native).unwrap();
        assert_eq!(origin.turn_fence.device_id, "42");
        assert!(ActionResultOrigin::capture_bound(registry, &session, "43", &native).is_err());
        session.conversation_id.push_str("-other");
        assert!(ActionResultOrigin::capture_bound(registry, &session, "42", &native).is_err());
    }

    #[test]
    fn selected_action_origin_preserves_the_model_calls_exact_device() {
        use crate::dynamic_run::AgentInputTarget;
        let (mut session, mut native) = prepared();
        session.device_id.clear();
        session
            .bind_agent_input_targets(&[
                AgentInputTarget {
                    reference: "public-mac".into(),
                    device_id: "42".into(),
                    member_generation: None,
                },
                AgentInputTarget {
                    reference: "other-mac".into(),
                    device_id: "43".into(),
                    member_generation: None,
                },
            ])
            .unwrap();
        let arguments = serde_json::json!({"target":{"url":"https://example.com/"}});
        native.arguments_json = arguments.to_string();
        let mut original = arguments.clone();
        original["target_ref"] = serde_json::json!("public-mac");
        session.conversation.last_mut().unwrap().tool_calls[0].arguments_json =
            original.to_string();
        let registry = crate::ai_agent::ai_agent_provider_registry();
        let origin =
            ActionResultOrigin::capture_for_device(&registry, &session, "42", &native).unwrap();
        assert_eq!(origin.turn_fence.device_id, "42");
        assert_eq!(origin.source_object_id, "42:call");
        assert!(
            ActionResultOrigin::capture_for_device(&registry, &session, "43", &native).is_err()
        );
        session.conversation.last_mut().unwrap().tool_calls[0].arguments_json =
            arguments.to_string();
        assert!(
            ActionResultOrigin::capture_for_device(&registry, &session, "42", &native).is_err()
        );
    }

    fn action() -> ActionIdentity {
        ActionIdentity::new(
            9,
            "request",
            "generation",
            crate::session::WorkKind::CapabilityProvider,
        )
    }

    #[test]
    fn background_command_freezes_context_and_opens_its_window_when_it_settles() {
        let (mut session, mut call) = prepared();
        let mut policy = crate::command_confirmation::test_policy();
        policy.actor_id = session.actor_id.clone();
        policy.target_device_id = session.device_id.clone();
        policy.directory_grants = crate::file_scope::TrustedDirectoryGrants::from_session(
            &session,
            &session.device_id,
            1,
        );
        call.name = crate::command_confirmation::COMMAND_TOOL.into();
        call.arguments_json = crate::permission_tools::canonical_tool_permission_input_json(
            &call.name,
            serde_json::json!({"schema_version":2,"shell":"bash","command":"npm run dev","run_in_background":true}),
        )
        .unwrap();
        let confirmation = policy
            .prepare(&call.arguments_json, session.input_revision)
            .unwrap();
        assert!(confirmation.plan.run_mode.is_background());
        session.conversation.last_mut().unwrap().tool_calls = vec![ToolCallRef {
            id: call.id.clone(),
            name: call.name.clone(),
            arguments_json: call.arguments_json.clone(),
        }];
        let registry = crate::ai_agent::ai_agent_provider_registry();
        let mut origin = ActionResultOrigin::capture_confirmed_command(
            &registry,
            &session,
            &confirmation,
            &call,
            1000,
        )
        .unwrap();
        let completion = origin.command_completion.clone().unwrap();
        assert_eq!(completion.expires_at_unix_ms, None);
        assert_eq!(origin.retention.expires_at_unix_ms, None);
        // The service exits a day later; its notification is interpretable
        // for the grace period after that.
        let terminal = 1000 + 24 * 3_600_000;
        origin.open_command_notification_window(terminal).unwrap();
        let window = Some(terminal + crate::command_completion::COMPLETION_GRACE_MS);
        assert_eq!(origin.retention.expires_at_unix_ms, window);
        assert_eq!(
            origin
                .command_completion
                .as_ref()
                .unwrap()
                .expires_at_unix_ms,
            window
        );
        // The retention and the interpretation window cannot drift apart.
        let mut drifted = origin.clone();
        drifted.retention.expires_at_unix_ms = None;
        assert!(drifted.validate().is_err());
        // An origin without a command completion has no window to open.
        let mut plain = origin;
        plain.command_completion = None;
        assert!(plain.open_command_notification_window(terminal).is_err());
    }

    /// `read_task_output` answers are authorized at the current model egress:
    /// the frozen recipient and scope must still hold, and only the one answer
    /// is exported to that recipient under the command's label. A refusal
    /// gives only the public status.
    #[test]
    fn a_task_output_read_is_exported_to_the_frozen_recipient_only() {
        use crate::wait_tools::{TaskOutputStatus, authorize_task_output_read, task_output_read};
        use desk_agent_protocol::exec_lifecycle::ExecOutputTail;
        let (mut session, mut call) = prepared();
        let mut policy = crate::command_confirmation::test_policy();
        policy.actor_id = session.actor_id.clone();
        policy.target_device_id = session.device_id.clone();
        policy.directory_grants = crate::file_scope::TrustedDirectoryGrants::from_session(
            &session,
            &session.device_id,
            1,
        );
        call.name = crate::command_confirmation::COMMAND_TOOL.into();
        call.arguments_json = crate::permission_tools::canonical_tool_permission_input_json(
            &call.name,
            serde_json::json!({"schema_version":2,"shell":"bash","command":"npm run dev","run_in_background":true}),
        )
        .unwrap();
        let confirmation = policy
            .prepare(&call.arguments_json, session.input_revision)
            .unwrap();
        session.conversation.last_mut().unwrap().tool_calls = vec![ToolCallRef {
            id: call.id.clone(),
            name: call.name.clone(),
            arguments_json: call.arguments_json.clone(),
        }];
        let registry = crate::ai_agent::ai_agent_provider_registry();
        let mut origin = ActionResultOrigin::capture_confirmed_command(
            &registry,
            &session,
            &confirmation,
            &call,
            1000,
        )
        .unwrap();
        origin.sensitivity = Sensitivity::Sensitive;
        let recipient = origin
            .command_completion
            .as_ref()
            .unwrap()
            .destination
            .clone();
        let tail = ExecOutputTail {
            stdout: "ready on :5173\n".into(),
            stdout_total_bytes: 15,
            ..Default::default()
        };
        // Hours after dispatch, with no completion window open.
        let now = 1000 + 6 * 3_600_000;
        let read = task_output_read(
            &origin,
            "task-1",
            TaskOutputStatus::Running,
            &tail,
            &recipient,
            "read-1",
            now,
        )
        .unwrap();
        let envelope = read.data_envelope.unwrap();
        assert_eq!(envelope.envelope_id, "read-1");
        assert_eq!(envelope.allowed_destinations, vec![recipient.clone()]);
        assert_eq!(envelope.provenance.source_tool_name, "command_run");
        assert_eq!(
            envelope.content.size_bytes(),
            read.output.content.len() as u64
        );
        assert_eq!(envelope.retention.expires_at_unix_ms, None);
        assert!(read.output.content.contains("ready on :5173"));

        let other = DestinationIdentity::Model {
            connection_id: "another-model".into(),
            connection_revision: 1,
            model_id: "another".into(),
            profile_revision: 1,
        };
        let refused =
            authorize_task_output_read(&origin, "task-1", TaskOutputStatus::Exited, &other, now)
                .unwrap_err();
        assert!(refused.safe_for_model);
        assert!(
            refused.message.ends_with("the task is exited"),
            "{}",
            refused.message
        );
        assert!(
            task_output_read(
                &origin,
                "task-1",
                TaskOutputStatus::Running,
                &tail,
                &other,
                "r",
                now
            )
            .is_err()
        );
        let mut expired = origin.clone();
        expired
            .command_completion
            .as_mut()
            .unwrap()
            .context
            .scope
            .expires_at = Some("1970-01-01T00:00:02Z".into());
        assert!(
            authorize_task_output_read(
                &expired,
                "task-1",
                TaskOutputStatus::Running,
                &recipient,
                now
            )
            .is_err()
        );
        let mut secret = origin;
        secret.sensitivity = Sensitivity::Secret;
        assert!(
            task_output_read(
                &secret,
                "task-1",
                TaskOutputStatus::Running,
                &tail,
                &recipient,
                "r",
                now
            )
            .is_err()
        );
    }

    /// A settled command answers `read_task_output` from its stored result:
    /// the end of each stream from a line start, with its totals.
    #[test]
    fn a_stored_result_answers_with_the_end_of_each_stream() {
        use crate::wait_tools::stored_output_tail;
        use desk_agent_protocol::{AgentOutcome, ExecOutput, ExecOutputStreams, OperationOutput};
        let output = |streams| {
            AgentOutcome::Ok(OperationOutput::Exec(ExecOutput {
                started: true,
                termination_signal: None,
                failure: None,
                diagnostics: vec![],
                exit_code: Some(0),
                duration_ms: 1,
                redactions: vec![],
                streams,
                file_changes: None,
            }))
        };
        let split = output(ExecOutputStreams::Split {
            stdout: "abc→\ndef".into(),
            stderr: "warn".into(),
            stdout_truncated: false,
            stderr_truncated: true,
            stdout_total_bytes: 900,
            stderr_total_bytes: 12,
        });
        let tail = stored_output_tail(Some(&split), "", 4);
        // The cut lands inside the first line, which is left out whole.
        assert_eq!(tail.stdout, "def");
        assert!(tail.stdout_truncated);
        assert_eq!(tail.stderr, "warn");
        assert!(tail.stderr_truncated);
        assert_eq!(
            (tail.stdout_total_bytes, tail.stderr_total_bytes),
            (900, 12)
        );
        let pty = output(ExecOutputStreams::PtyCombined {
            terminal: "prompt$ ".into(),
            truncated: false,
        });
        assert_eq!(stored_output_tail(Some(&pty), "", 64).stdout, "prompt$ ");
        let failed = stored_output_tail(None, "execution did not complete: denied", 64);
        assert_eq!(failed.stderr, "execution did not complete: denied");
        assert!(failed.stdout.is_empty());
    }

    #[test]
    fn confirmed_command_freezes_new_result_window_without_extending_proposal() {
        let (mut session, mut call) = prepared();
        let mut policy = crate::command_confirmation::test_policy();
        policy.actor_id = session.actor_id.clone();
        policy.target_device_id = session.device_id.clone();
        policy.directory_grants = crate::file_scope::TrustedDirectoryGrants::from_session(
            &session,
            &session.device_id,
            1,
        );
        policy.max_runtime_ms = 600_000;
        call.name = crate::command_confirmation::COMMAND_TOOL.into();
        call.arguments_json = crate::permission_tools::canonical_tool_permission_input_json(&call.name,
            serde_json::json!({"schema_version":2,"shell":"bash","command":"du -d 1 /tmp","timeout_ms":600000})).unwrap();
        let confirmation = policy
            .prepare(&call.arguments_json, session.input_revision)
            .unwrap();
        let proposal = session.conversation.last_mut().unwrap();
        proposal.tool_calls = vec![ToolCallRef {
            id: call.id.clone(),
            name: call.name.clone(),
            arguments_json: call.arguments_json.clone(),
        }];
        let old_envelope = proposal.data_envelope.clone();
        let registry = crate::ai_agent::ai_agent_provider_registry();
        // The host passes the plan it verified; no approval record is read.
        let origin = ActionResultOrigin::capture_confirmed_command(
            &registry,
            &session,
            &confirmation,
            &call,
            1000,
        )
        .unwrap();
        // A plan for different input or another device is refused.
        let mut other_input = policy
            .prepare(
                &crate::permission_tools::canonical_tool_permission_input_json(
                    &call.name,
                    serde_json::json!({"schema_version":2,"shell":"bash","command":"du -d 2 /tmp","timeout_ms":600000}),
                )
                .unwrap(),
                session.input_revision,
            )
            .unwrap();
        assert!(
            ActionResultOrigin::capture_confirmed_command(
                &registry,
                &session,
                &other_input,
                &call,
                1000,
            )
            .is_err()
        );
        other_input = confirmation.clone();
        other_input.target_device_id = "other".into();
        assert!(
            ActionResultOrigin::capture_confirmed_command(
                &registry,
                &session,
                &other_input,
                &call,
                1000,
            )
            .is_err()
        );
        let mut personal = session.clone();
        let approved_target = std::mem::take(&mut personal.device_id);
        personal
            .bind_agent_request_targets(vec![approved_target.clone(), "other".into()])
            .unwrap();
        let mut selected_call = call.clone();
        let mut args: serde_json::Value = serde_json::from_str(&call.arguments_json).unwrap();
        args["target_ref"] = serde_json::json!(approved_target);
        selected_call.arguments_json = args.to_string();
        personal.conversation.last_mut().unwrap().tool_calls[0].arguments_json =
            selected_call.arguments_json.clone();
        let selected = ActionResultOrigin::capture_confirmed_command(
            &registry,
            &personal,
            &confirmation,
            &selected_call,
            1000,
        )
        .unwrap();
        assert_eq!(selected.turn_fence, origin.turn_fence);
        assert_eq!(selected.source_object_id, origin.source_object_id);
        let mut elsewhere = confirmation.clone();
        elsewhere.target_device_id = "other".into();
        assert!(
            ActionResultOrigin::capture_confirmed_command(
                &registry,
                &personal,
                &elsewhere,
                &selected_call,
                1000
            )
            .is_err()
        );
        // With one admitted device the model may omit target_ref; the
        // executor adds it to the call, the session keeps the original.
        let mut single = session.clone();
        let only = std::mem::take(&mut single.device_id);
        single.bind_agent_request_targets(vec![only]).unwrap();
        let omitted = ActionResultOrigin::capture_confirmed_command(
            &registry,
            &single,
            &confirmation,
            &selected_call,
            1000,
        )
        .unwrap();
        assert_eq!(omitted.source_object_id, origin.source_object_id);
        // An expired issuing envelope still refuses the capture.
        assert!(
            ActionResultOrigin::capture_confirmed_command(
                &registry,
                &session,
                &confirmation,
                &call,
                u64::MAX,
            )
            .is_err()
        );
        assert_eq!(origin.retention.expires_at_unix_ms, Some(901_000));
        assert_eq!(
            session.conversation.last().unwrap().data_envelope,
            old_envelope
        );
        let output = ToolRunOutput {
            ui_retirements: vec![],
            directory_registration: false,
            authorization: None,
            format: crate::seam::ToolOutputFormat::Text,
            content: "du completed".into(),
            image_data_url: None,
            document_preview: None,
        };
        let receipt = origin
            .receipt(
                ActionIdentity::agent_exec(9, "request", "generation"),
                1,
                321_000,
                &output,
            )
            .unwrap();
        assert_eq!(receipt.envelope.retention.expires_at_unix_ms, Some(901_000));
        assert!(receipt.envelope.allowed_destinations.is_empty());
        let mut legacy = origin.clone();
        legacy.command_completion = None;
        legacy.retention.expires_at_unix_ms = Some(7000);
        assert_eq!(
            legacy
                .receipt(
                    ActionIdentity::agent_exec(9, "request", "generation"),
                    1,
                    321_000,
                    &output
                )
                .unwrap()
                .envelope
                .retention
                .expires_at_unix_ms,
            Some(7000)
        );
    }

    #[test]
    fn origin_freezes_registered_provider_and_original_input_retention_without_authority() {
        let (mut session, call) = prepared();
        let registry = crate::ai_agent::ai_agent_provider_registry();
        let origin = ActionResultOrigin::capture(&registry, &session, &call).unwrap();
        let reformatted = ToolCall {
            arguments_json: " {\n } ".into(),
            ..call.clone()
        };
        assert_eq!(
            origin,
            ActionResultOrigin::capture(&registry, &session, &reformatted).unwrap()
        );
        assert_eq!(origin.tool_name, "browser_navigate");
        assert!(origin.ephemeral);
        assert_eq!(origin.sensitivity, Sensitivity::Secret);
        assert_eq!(origin.retention.expires_at_unix_ms, Some(7000));
        assert!(origin.retention.delete_with_run);
        assert_eq!(origin.source_envelope_ids.len(), 2);
        let encoded = serde_json::to_string(&origin).unwrap();
        assert!(!encoded.contains("PRIVATE REQUIREMENT"));
        session.input_revision += 1;
        assert_eq!(origin.turn_fence.input_revision, 1);
        assert_ne!(
            origin,
            ActionResultOrigin::capture(&registry, &session, &call).unwrap()
        );
        let mut missing = session.clone();
        missing.conversation.last_mut().unwrap().data_envelope = None;
        assert!(ActionResultOrigin::capture(&registry, &missing, &call).is_err());
        let mut changed = call;
        changed.arguments_json = "{\"changed\":true}".into();
        assert!(ActionResultOrigin::capture(&registry, &session, &changed).is_err());
    }

    #[test]
    fn receipt_is_exact_generation_and_bytes_bound_and_replay_cannot_extend_expiry() {
        let (session, call) = prepared();
        let origin = ActionResultOrigin::capture(
            &crate::ai_agent::ai_agent_provider_registry(),
            &session,
            &call,
        )
        .unwrap();
        let output = ToolRunOutput {
            ui_retirements: vec![],
            directory_registration: false,
            authorization: None,
            format: crate::seam::ToolOutputFormat::Text,
            content: "DEVICE RESULT".into(),
            image_data_url: None,
            document_preview: None,
        };
        let receipt = origin.receipt(action(), 1, 1000, &output).unwrap();
        assert!(receipt.envelope.allowed_destinations.is_empty());
        assert_eq!(receipt.envelope.retention.expires_at_unix_ms, Some(7000));
        assert_eq!(receipt.envelope.sensitivity, Sensitivity::Secret);
        let replay: ActionResultReceipt =
            serde_json::from_str(&serde_json::to_string(&receipt).unwrap()).unwrap();
        replay.validate_for(&origin, action(), 1, &output).unwrap();
        assert_eq!(receipt, replay);
        // An ephemeral label has no digest; the receipt keeps the result digest
        // that completion replay compares.
        assert!(receipt.envelope.content_sha256().is_none());
        let changed = origin
            .receipt(
                action(),
                1,
                1000,
                &ToolRunOutput {
                    directory_registration: false,
                    authorization: None,
                    content: "CHANGED RESULT".into(),
                    ..output.clone()
                },
            )
            .unwrap();
        assert_ne!(changed.result_sha256, receipt.result_sha256);
        let mut other = action();
        other.execution_id = "other-generation".into();
        assert!(replay.validate_for(&origin, other, 1, &output).is_err());
        assert!(replay.validate_for(&origin, action(), 2, &output).is_err());
        assert!(
            replay
                .validate_for(
                    &origin,
                    action(),
                    1,
                    &ToolRunOutput {
                        ui_retirements: vec![],
                        directory_registration: false,
                        authorization: None,
                        format: crate::seam::ToolOutputFormat::Text,
                        content: "CHANGED RESULT".into(),
                        image_data_url: None,
                        document_preview: None,
                    }
                )
                .is_err()
        );
        for index in 0..4 {
            let mut corrupt = receipt.clone();
            match index {
                0 => corrupt.envelope.retention.expires_at_unix_ms = None,
                1 => corrupt.envelope.provenance.source_envelope_ids.clear(),
                2 => {
                    corrupt.envelope.allowed_destinations = session.conversation[0]
                        .data_envelope
                        .as_ref()
                        .unwrap()
                        .allowed_destinations
                        .clone()
                }
                _ => corrupt.origin_digest_sha256 = "0".repeat(64),
            }
            assert!(corrupt.validate_for(&origin, action(), 1, &output).is_err());
        }
    }

    #[test]
    fn expired_origin_is_not_renewed_and_unknown_contract_fields_fail_closed() {
        let (session, call) = prepared();
        let origin = ActionResultOrigin::capture(
            &crate::ai_agent::ai_agent_provider_registry(),
            &session,
            &call,
        )
        .unwrap();
        let output = ToolRunOutput {
            ui_retirements: vec![],
            directory_registration: false,
            authorization: None,
            format: crate::seam::ToolOutputFormat::Text,
            content: "late result".into(),
            image_data_url: None,
            document_preview: None,
        };
        let receipt = origin.receipt(action(), 1, 9000, &output).unwrap();
        assert_eq!(receipt.envelope.retention.expires_at_unix_ms, Some(7000));
        assert!(origin.receipt(action(), 0, 1000, &output).is_err());
        let mut unknown = serde_json::to_value(&origin).unwrap();
        unknown["export_grant"] = serde_json::json!(true);
        assert!(serde_json::from_value::<ActionResultOrigin>(unknown).is_err());
        let mut unknown = serde_json::to_value(receipt).unwrap();
        unknown["export_grant"] = serde_json::json!(true);
        assert!(serde_json::from_value::<ActionResultReceipt>(unknown).is_err());
    }
}
