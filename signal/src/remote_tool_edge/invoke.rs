use super::*;
use desk_agent_protocol::computer_use::UiRetirementTarget;

// Dropping the caller during a handoff must not leave a live result channel.
struct PendingRead<'a>(&'a SignalRemoteToolPendingStore, &'a str);

impl Drop for PendingRead<'_> {
    fn drop(&mut self) {
        self.0.cancel(self.1);
    }
}

impl SignalAiAgentTools {
    #[inline(never)]
    pub(super) fn invoke<'a>(
        &'a self,
        call: &'a ToolCall,
        limits: &'a CapabilityGrantLimits,
        source: &'a desk_diagnose_core::file_model_input::CallAuthority,
        authority_expiry: u64,
        candidates: Vec<UiRetirementTarget>,
    ) -> std::pin::Pin<
        Box<impl std::future::Future<Output = Result<ToolRunOutput, ProviderInvokeError>> + 'a>,
    > {
        Box::pin(self.invoke_inner(call, limits, source, authority_expiry, candidates))
    }

    pub(super) async fn invoke_inner(
        &self,
        call: &ToolCall,
        limits: &CapabilityGrantLimits,
        source: &desk_diagnose_core::file_model_input::CallAuthority,
        authority_expiry: u64,
        candidates: Vec<UiRetirementTarget>,
    ) -> Result<ToolRunOutput, ProviderInvokeError> {
        if call.name == WEB_FETCH_TOOL_NAME {
            let validated = validate_fetch_arguments(call)?;
            let max_fetch_bytes = crate::web_research_policy::max_fetch_bytes(&self.db).await;
            return desk_diagnose_core::future::boxed(|| async {
                fetch_public_web_page(validated, max_fetch_bytes).await
            })
            .await
            .map_err(Into::into);
        }
        if call.name == WEB_SEARCH_TOOL_NAME {
            let validated = validate_search_arguments(call)?;
            let config =
                desk_diagnose_core::future::boxed(|| async { self.current_search_config().await })
                    .await?;
            return desk_diagnose_core::future::boxed(|| async {
                search_public_web(&config, validated, &call.id).await
            })
            .await
            .map_err(Into::into);
        }
        let (capability, mut input) = build_read_operation(call)?;
        let live_target = match capability {
            desk_agent_protocol::Capability::SpreadsheetLiveInspect => {
                self.selected_live_spreadsheet.clone()
            }
            desk_agent_protocol::Capability::DocumentLiveInspect => {
                self.selected_live_document.clone()
            }
            desk_agent_protocol::Capability::PresentationLiveInspect => {
                self.selected_live_presentation.clone()
            }
            _ => None,
        };
        if self.selected_device_fence.is_none()
            && matches!(
                capability,
                desk_agent_protocol::Capability::SpreadsheetLiveInspect
                    | desk_agent_protocol::Capability::DocumentLiveInspect
                    | desk_agent_protocol::Capability::PresentationLiveInspect
            )
            && !desk_diagnose_core::input_read_context::object_read::is_batch_document_read(
                &call.name,
            )
        {
            let target = live_target.ok_or_else(|| {
                error(
                    AgentErrorKind::PermissionDenied,
                    "the selected iWork object is no longer available; refresh context",
                    false,
                    true,
                )
            })?;
            input = OperationInput::ReadContext(ReadContextInput {
                kind: match capability {
                    desk_agent_protocol::Capability::SpreadsheetLiveInspect => {
                        ContextKind::SpreadsheetLiveInspect(LiveDocumentInspectParams {
                            target: Some(target),
                            max_bytes: 256 * 1024,
                        })
                    }
                    desk_agent_protocol::Capability::DocumentLiveInspect => {
                        ContextKind::DocumentLiveInspect(LiveDocumentInspectParams {
                            target: Some(target),
                            max_bytes: 256 * 1024,
                        })
                    }
                    desk_agent_protocol::Capability::PresentationLiveInspect => {
                        ContextKind::PresentationLiveInspect(LiveDocumentInspectParams {
                            target: Some(target),
                            max_bytes: 256 * 1024,
                        })
                    }
                    _ => unreachable!(),
                },
            });
        }
        desk_diagnose_core::observation_policy::require_device_observation(capability)?;
        let uses_selected_objects = self.uses_selected_objects(call)?;
        let object_expiry =
            if desk_diagnose_core::provider_preflight::text_file::uses_session_file_read(call)? {
                desk_diagnose_core::future::boxed(|| async {
                    self.validate_original_objects().await
                })
                .await?;
                let binding = self.object_binding()?;
                let session =
                    desk_diagnose_core::future::boxed(|| self.authoritative_session()).await?;
                if let desk_diagnose_core::file_model_input::CallAuthority::Directory(scope) =
                    source
                {
                    let current = desk_diagnose_core::file_model_input::directory_read_authority(
                        &session,
                        binding.device_id,
                        call,
                        binding.now_unix_ms,
                    )?;
                    if !current.as_ref().is_some_and(|c| scope.matches(c)) {
                        return Err(desk_diagnose_core::directory_tools::unavailable().into());
                    }
                }
                let result=desk_diagnose_core::provider_preflight::text_file::ResultFileRead::build_for_device(
                        &session,
                        binding.device_id,
                        call,
                        binding.destination,
                        binding.now_unix_ms,
                    )?;
                let (_, mut bounded) = build_read_operation(call)?;
                result.bind(&mut bounded)?;
                input = bounded;
                Some(
                    sea_orm::prelude::DateTimeUtc::from_timestamp_millis(
                        result.valid_until_unix_ms as i64,
                    )
                    .ok_or_else(desk_diagnose_core::directory_tools::unavailable)?
                    .to_rfc3339(),
                )
            } else if uses_selected_objects {
                desk_diagnose_core::future::boxed(|| async {
                    self.validate_original_objects().await
                })
                .await?;
                // Rebind from the model's original bounded request; legacy defaults
                // above cannot widen either the owner's or model's read limit.
                let (_, mut bounded) = build_read_operation(call)?;
                let binding = self.object_binding()?;
                binding.bind(call, &mut bounded)?;
                input = bounded;
                Some(
                    sea_orm::prelude::DateTimeUtc::from_timestamp_millis(
                        binding.expiry(call)?.min(authority_expiry) as i64,
                    )
                    .ok_or_else(|| {
                        error(
                            AgentErrorKind::Internal,
                            "invalid object expiry",
                            false,
                            false,
                        )
                    })?
                    .to_rfc3339(),
                )
            } else {
                None
            };
        if let OperationInput::ReadContext(ReadContextInput {
            kind: ContextKind::DocumentPreview(params),
        }) = &mut input
        {
            params.conversation_id = self.run_id.clone();
        }
        if let OperationInput::ReadContext(ReadContextInput {
            kind: ContextKind::DesktopUiInspect(params),
        }) = &mut input
        {
            params.retirement_candidates = candidates;
        }
        desk_diagnose_core::provider_preflight::read::limits::bind(
            &self.provider_registry,
            call,
            &mut input,
            limits,
            desk_diagnose_core::provider_preflight::read::limits::UI_REMOTE_ENVELOPE_BYTES,
        )?;
        let candidates = match &input {
            OperationInput::ReadContext(ReadContextInput {
                kind: ContextKind::DesktopUiInspect(params),
            }) => Some(params.retirement_candidates.clone()),
            _ => None,
        };
        let envelope_expiry = object_expiry
            .and_then(|expiry| {
                desk_utils::datetime::parse_rfc3339(&expiry)
                    .map(desk_agent_data_store::datetime::to_database)
                    .ok()
            })
            .and_then(|expiry| u64::try_from(expiry.timestamp_millis()).ok())
            .map_or(authority_expiry, |expiry| expiry.min(authority_expiry));
        let request_id = uuid::Uuid::new_v4().to_string();
        let envelope: desk_agent_protocol::ReadonlyAgentEnvelope = AgentEnvelope {
            protocol_version: ProtocolVersion::default(),
            request_id: RequestId(request_id.clone()),
            parent_task_id: None,
            target: TargetRef {
                device_id: self.target_device_id.clone(),
                session_id: None,
                worker_id: None,
            },
            actor: ActorRef {
                actor_type: ActorType::User,
                actor_id: self.actor_id.clone(),
            },
            caller: CallerRef {
                caller_type: CallerType::AiModel,
                model_provider: self.model_provider.clone(),
                model_name: self.model_name.clone(),
                adapter: Some("ai-agent-read-v1".into()),
            },
            scope: AgentScope {
                granted: vec![capability],
                expires_at: Some(
                    sea_orm::prelude::DateTimeUtc::from_timestamp_millis(envelope_expiry as i64)
                        .ok_or_else(|| {
                            error(
                                AgentErrorKind::Internal,
                                "invalid read authorization expiry",
                                false,
                                false,
                            )
                        })?
                        .to_rfc3339(),
                ),
                policy_name: Some("oss-ai-agent-read-only".into()),
            },
            operation: AgentOperation {
                risk_hint: None,
                input,
            },
            audit: AuditMeta {
                approval_id: None,
                reason: Some("AI Agent read-only observation".into()),
            },
        }
        .try_into()
        .map_err(|_| {
            error(
                AgentErrorKind::Internal,
                "failed to construct read-only AI Agent envelope",
                false,
                false,
            )
        })?;
        let operation = desk_diagnose_core::device_privacy_prompt::read_operation(
            &envelope.operation.input.kind,
        );
        let request = RemoteToolRequest {
            request_id: request_id.clone(),
            tool_call_id: call.id.clone(),
            envelope,
        };
        let target = {
            let map =
                desk_diagnose_core::future::boxed(|| async { self.connections.read().await }).await;
            if self.selected_device_fence.is_some() {
                map.current_oss_server(&self.target_device_id)
                    .filter(|state| {
                        state.model.connection_id == self.target_connection_id
                            && request_devices::selected_read_connection(state)
                    })
                    .cloned()
            } else {
                map.get(&self.target_connection_id).cloned()
            }
        }
        .ok_or_else(|| {
            error(
                AgentErrorKind::TargetOffline,
                "target host is not connected",
                true,
                true,
            )
        })?;
        check_target_version(&target, TargetVersionGate::RemoteTool)?;
        let (tx, rx) = oneshot::channel();
        if !self
            .pending
            .register(request_id.clone(), self.target_connection_id.clone(), tx)
        {
            return Err(error(
                AgentErrorKind::Internal,
                "duplicate remote tool request id",
                false,
                false,
            )
            .into());
        }
        let _registration = PendingRead(&self.pending, &request_id);
        let frame =
            SignalingModel::new_request(SignalingType::InvokeRemoteTool, None, Some(&request))
                .map_err(|e| {
                    error(
                        AgentErrorKind::TransportError,
                        format!("failed to build remote observation request: {e}"),
                        true,
                        true,
                    )
                })?;
        let text = serde_json::to_string(&frame).map_err(|e| {
            error(
                AgentErrorKind::TransportError,
                format!("failed to encode remote observation request: {e}"),
                true,
                true,
            )
        })?;
        if let Err(e) = desk_diagnose_core::future::boxed(|| async { target.session.write().await })
            .await
            .text(text)
            .await
        {
            return Err(error(
                AgentErrorKind::TransportError,
                format!("failed to send remote observation request: {e}"),
                true,
                true,
            )
            .into());
        }
        let output = match desk_diagnose_core::future::boxed(|| async {
            tokio::time::timeout(self.timeout, rx).await
        })
        .await
        {
            Ok(Ok(result)) => result?,
            Ok(Err(_)) => {
                return Err(error(
                    AgentErrorKind::TargetOffline,
                    "remote observation result channel closed",
                    true,
                    true,
                )
                .into());
            }
            Err(_) => {
                return Err(error(
                    AgentErrorKind::Timeout,
                    desk_diagnose_core::device_privacy_prompt::remote_wait_timeout(
                        desk_diagnose_core::device_privacy_prompt::Waiter::Device,
                        operation,
                        self.timeout,
                    ),
                    true,
                    true,
                )
                .into());
            }
        };
        let descriptor_limit = self
            .provider_registry
            .capability_for_tool(&call.name)
            .ok_or_else(|| {
                error(
                    AgentErrorKind::UnsupportedCapability,
                    "Provider tool is no longer registered",
                    false,
                    true,
                )
            })?
            .wire
            .limits
            .max_output_bytes;
        let mut model_output = output.clone();
        model_output.document_preview = None;
        let encoded_output = serde_json::to_vec(&model_output).map_err(|_| {
            ProviderInvokeError::from(error(
                AgentErrorKind::Internal,
                "remote observation result cannot be measured",
                false,
                false,
            ))
        })?;
        let result_digest_sha256 = format!("{:x}", Sha256::digest(&encoded_output));
        let provider_outcome = match &output.outcome {
            AgentOutcome::Ok(_) => CapabilityDispatchOutcome::Succeeded,
            AgentOutcome::Err(_) => CapabilityDispatchOutcome::Failed,
        };
        if encoded_output.len() as u64 > limits.max_bytes_per_call.min(descriptor_limit) {
            return Err(ProviderInvokeError::known(
                error(
                    AgentErrorKind::PermissionDenied,
                    "remote observation exceeded its authorized output limit",
                    false,
                    true,
                ),
                provider_outcome,
                result_digest_sha256,
            ));
        }
        if uses_selected_objects {
            desk_diagnose_core::future::boxed(|| async { self.validate_original_objects().await })
                .await
                .map_err(|error| {
                    ProviderInvokeError::known(
                        error,
                        provider_outcome,
                        result_digest_sha256.clone(),
                    )
                })?;
        }
        match output.outcome {
            AgentOutcome::Ok(value) => {
                let mut output = ToolRunOutput {
                    ui_retirements: vec![],
                    directory_registration: false,
                    authorization: None,
                    format: desk_diagnose_core::seam::ToolOutputFormat::operation(&value),
                    content: serde_json::to_string(&value).map_err(|_| {
                        ProviderInvokeError::known(
                            error(
                                AgentErrorKind::Internal,
                                "operation result serialization failed",
                                false,
                                true,
                            ),
                            CapabilityDispatchOutcome::Succeeded,
                            result_digest_sha256.clone(),
                        )
                    })?,
                    image_data_url: output.image.map(|image| image.data_url),
                    document_preview: output.document_preview,
                };
                desk_diagnose_core::provider_preflight::read::limits::validate_output(
                    &self.provider_registry,
                    call,
                    &output,
                    limits,
                )
                .map_err(|error| {
                    ProviderInvokeError::known(
                        error,
                        CapabilityDispatchOutcome::Succeeded,
                        result_digest_sha256.clone(),
                    )
                })?;
                if let Some(candidates) = candidates {
                    desk_diagnose_core::ui_retirement::extract(&mut output, &candidates).map_err(
                        |error| {
                            ProviderInvokeError::known(
                                error,
                                CapabilityDispatchOutcome::Succeeded,
                                result_digest_sha256,
                            )
                        },
                    )?;
                }
                Ok(output)
            }
            AgentOutcome::Err(remote_error) => Err(ProviderInvokeError::known(
                remote_error,
                CapabilityDispatchOutcome::Failed,
                result_digest_sha256,
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn ui_read_reserves_only_the_remote_result_envelope_from_the_grant() {
        use desk_diagnose_core::provider_preflight::read::limits::{
            UI_REMOTE_ENVELOPE_BYTES, bind,
        };
        let registry = desk_diagnose_core::ai_agent::ai_agent_provider_registry();
        let limits = CapabilityGrantLimits {
            max_bytes_per_call: 65_536,
            max_items_per_call: 128,
            max_calls: 1,
        };
        let output = RemoteToolOutput {
            outcome: AgentOutcome::Ok(
                serde_json::from_value(serde_json::json!({
                    "ReadContext": {"DesktopUiInspect":{
                        "snapshot_id":"sample","adapter":{"kind":"windows_uia","version":"1"},
                        "nodes":[],"truncated":false
                    }}
                }))
                .unwrap(),
            ),
            image: None,
            document_preview: None,
            document_preview_page: None,
        };
        let AgentOutcome::Ok(typed) = &output.outcome else {
            unreachable!()
        };
        let overhead =
            serde_json::to_vec(&output).unwrap().len() - serde_json::to_vec(typed).unwrap().len();
        for requested in [32_768_usize, 65_536, 262_144] {
            let call = ToolCall {
                name: "inspect_desktop_ui".into(),
                id: "read".into(),
                arguments_json: serde_json::json!({"query":"Save", "max_bytes":requested})
                    .to_string(),
            };
            let (_, mut input) = build_read_operation(&call).unwrap();
            bind(
                &registry,
                &call,
                &mut input,
                &limits,
                UI_REMOTE_ENVELOPE_BYTES,
            )
            .unwrap();
            let OperationInput::ReadContext(ReadContextInput {
                kind: ContextKind::DesktopUiInspect(params),
            }) = input
            else {
                panic!("expected UI read")
            };
            assert_eq!(params.max_bytes as usize, requested.min(65_536 - overhead));
        }
    }

    #[test]
    fn dropping_wait_registration_detaches_the_old_response() {
        let store = SignalRemoteToolPendingStore::default();
        let (tx, mut rx) = oneshot::channel();
        assert!(store.register("old".into(), "device".into(), tx));
        drop(PendingRead(&store, "old"));
        assert!(matches!(
            rx.try_recv(),
            Err(oneshot::error::TryRecvError::Closed)
        ));
        assert_eq!(store.drain_for_connection("device"), 0);
    }
}
