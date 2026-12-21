use super::*;

pub(super) fn allows_retirement_checks(call: &ToolCall, grant: Option<&CapabilityGrant>) -> bool {
    grant.is_some_and(|g| {
        desk_diagnose_core::ui_retirement::allowed(call, g)
            && !desk_diagnose_core::permission_tools::is_toggle_readback(call)
    })
}

impl SignalAiAgentTools {
    // Construct the large child future outside the caller's poll frame.
    // The returned future remains owned and cancelled by the original caller.
    #[inline(never)]
    pub(super) fn authorize_and_invoke<'a>(
        &'a self,
        call: &'a ToolCall,
    ) -> std::pin::Pin<Box<impl std::future::Future<Output = Result<ReadOutcome, AgentError>> + 'a>>
    {
        Box::pin(self.authorize_and_invoke_inner(call))
    }

    pub(super) async fn authorize_and_invoke_inner(
        &self,
        call: &ToolCall,
    ) -> Result<ReadOutcome, AgentError> {
        let targetless = self.target_device_id.is_empty();
        let capability = self
            .provider_registry
            .capability_for_tool(&call.name)
            .ok_or_else(|| {
                error(
                    AgentErrorKind::UnsupportedCapability,
                    "Provider tool is not registered",
                    false,
                    true,
                )
            })?;
        let provider = self
            .provider_registry
            .provider_for_capability(&capability.wire.capability_id)
            .expect("registered capability has a Provider");
        let mut preflight_ms: u64 = 0;
        let preflight_start = std::time::Instant::now();
        self.preflight_selected_context(call, capability.required_capability)?;
        preflight_ms = preflight_ms.saturating_add(
            u64::try_from(preflight_start.elapsed().as_millis()).unwrap_or(u64::MAX),
        );
        desk_diagnose_core::future::boxed(|| async {
            self.verify_current_readiness(capability).await
        })
        .await?;
        if !targetless && capability.wire.execution_locality != ExecutionLocality::Central {
            desk_diagnose_core::future::boxed(|| {
                ensure_target_version_if_connected(
                    &self.connections,
                    &self.target_connection_id,
                    TargetVersionGate::RemoteTool,
                )
            })
            .await?;
        }

        let session =
            desk_diagnose_core::future::boxed(|| async { self.authoritative_session().await })
                .await?;
        let sync_start = std::time::Instant::now();
        let (canonical_input_json, canonical_input_digest_sha256) =
            Self::canonical_call_input_for(call, self.selected_device_fence.is_some())?;
        let server_call_id = desk_diagnose_core::native_ids::background_action(
            &self.run_id,
            &self.turn_id,
            &call.id,
        );
        let compiled_scope = canonical_compiled_scope(
            &capability.wire.authorization_hint.resources,
            capability.wire.effect,
        );
        preflight_ms = preflight_ms
            .saturating_add(u64::try_from(sync_start.elapsed().as_millis()).unwrap_or(u64::MAX));
        let read_preflight = if targetless {
            desk_diagnose_core::future::boxed(|| self.validate_original_objects()).await?;
            let preflight_sync = std::time::Instant::now();
            session.authorization_requirement().ok_or_else(|| {
                error(
                    AgentErrorKind::PermissionDenied,
                    "Original web read input is missing",
                    false,
                    true,
                )
            })?;
            let built =
                desk_diagnose_core::provider_preflight::read::ReadCallPreflight::build_central_web(
                    &self.provider_registry,
                    ProductSurface::OssPersonalOwner,
                    call,
                    &self.object_binding()?,
                )?;
            preflight_ms = preflight_ms.saturating_add(
                u64::try_from(preflight_sync.elapsed().as_millis()).unwrap_or(u64::MAX),
            );
            Some(built)
        } else if self.selected_device_fence.is_some()
            && !desk_diagnose_core::provider_preflight::text_file::uses_session_file_read(call)?
        {
            desk_diagnose_core::future::boxed(|| self.validate_original_objects()).await?;
            let preflight_sync = std::time::Instant::now();
            let built = desk_diagnose_core::provider_preflight::read::ReadCallPreflight::build_selected_device(
                &self.provider_registry, ProductSurface::OssPersonalOwner, call, &self.object_binding()?,
            )?;
            preflight_ms = preflight_ms.saturating_add(
                u64::try_from(preflight_sync.elapsed().as_millis()).unwrap_or(u64::MAX),
            );
            Some(built)
        } else if desk_diagnose_core::provider_preflight::text_file::uses_session_file_read(call)? {
            desk_diagnose_core::future::boxed(|| async { self.validate_original_objects().await })
                .await?;
            let preflight_sync = std::time::Instant::now();
            let built =
                desk_diagnose_core::provider_preflight::read::ReadCallPreflight::build_file_result(
                    &self.provider_registry,
                    ProductSurface::OssPersonalOwner,
                    call,
                    &self.object_binding()?,
                    &session,
                )
                .inspect_err(|error| {
                    self.observed(call).input_error(error);
                })?;
            preflight_ms = preflight_ms.saturating_add(
                u64::try_from(preflight_sync.elapsed().as_millis()).unwrap_or(u64::MAX),
            );
            Some(built)
        } else if capability.wire.execution_locality == ExecutionLocality::Edge {
            desk_diagnose_core::future::boxed(|| async { self.validate_original_objects().await })
                .await?;
            let preflight_sync = std::time::Instant::now();
            let built = desk_diagnose_core::provider_preflight::read::ReadCallPreflight::build(
                &self.provider_registry,
                ProductSurface::OssPersonalOwner,
                call,
                &self.object_binding()?,
            )
            .inspect_err(|error| {
                self.observed(call).input_error(error);
            })?;
            preflight_ms = preflight_ms.saturating_add(
                u64::try_from(preflight_sync.elapsed().as_millis()).unwrap_or(u64::MAX),
            );
            Some(built)
        } else {
            None
        };
        let mut resource_scope = compiled_scope.as_ref().map_or_else(
            || vec!["target:current_device".to_string()],
            |scope| scope.resources.clone(),
        );
        if capability.wire.authorization_hint.resources
            == [AuthorizationResourceKind::ExternalWebHost]
        {
            resource_scope = validate_fetch_arguments(call)?.resource_scope();
        }
        if capability.wire.authorization_hint.resources
            == [AuthorizationResourceKind::ExternalQuery]
        {
            resource_scope = self
                .provider_registry
                .web_search_binding()
                .ok_or_else(|| {
                    error(
                        AgentErrorKind::PermissionDenied,
                        "Web Search configuration is unavailable",
                        false,
                        true,
                    )
                })?
                .resource_scope(&canonical_input_digest_sha256);
        }
        if let Some(preflight) = &read_preflight {
            resource_scope = preflight.resource_scope().to_vec();
        }
        let operation_scope =
            if desk_diagnose_core::permission_tools::desktop_wait(&call.name, &call.arguments_json)
            {
                vec![desk_diagnose_core::permission_tools::UI_WAIT_OPERATION.into()]
            } else {
                compiled_scope.map_or_else(|| vec!["observe".to_string()], |scope| scope.operations)
            };
        let risk_tier = Self::capability_risk(capability, call)?;
        let now_unix_ms = u64::try_from(jiff::Timestamp::now().as_millisecond()).map_err(|_| {
            error(
                AgentErrorKind::Internal,
                "system clock predates the Unix epoch",
                false,
                false,
            )
        })?;
        let export_destinations = if capability.wire.authorization_hint.resources
            == [AuthorizationResourceKind::ExternalQuery]
        {
            vec![
                self.provider_registry
                    .web_search_binding()
                    .ok_or_else(|| {
                        error(
                            AgentErrorKind::PermissionDenied,
                            "Web Search configuration is unavailable",
                            false,
                            true,
                        )
                    })?
                    .destination()?,
            ]
        } else {
            Vec::new()
        };
        let call_authority = CapabilityGrantCall {
            actor_id: &self.actor_id,
            run_id: &self.run_id,
            input_revision: session.input_revision,
            surface: ProductSurface::OssPersonalOwner,
            target_device_id: &self.target_device_id,
            target_session_id: None,
            provider_id: &provider.wire.provider_id,
            capability_id: &capability.wire.capability_id,
            tool_name: &call.name,
            tool_schema_version: capability.wire.input_schema_version,
            effect: capability.wire.effect,
            risk_tier,
            resource_scope: &resource_scope,
            operation_scope: &operation_scope,
            export_destinations: &export_destinations,
            envelope_ids: &[],
            canonical_input_digest_sha256: &canonical_input_digest_sha256,
            byte_count: 0,
            item_count: read_preflight
                .as_ref()
                .map_or(1, |preflight| preflight.root_count()),
            policy_revision: self.policy_revision,
            readiness_revision: self.readiness_revision,
            now_unix_ms,
        };
        let store = SignalCapabilityGrantStore::new(self.db.clone());
        use desk_diagnose_core::file_model_input::CallAuthority;
        let readback = desk_diagnose_core::permission_tools::is_toggle_readback(call);
        let window_digest = if call.name == desk_diagnose_core::tool_names::READ_TEXT_FILE {
            let window=desk_diagnose_core::provider_preflight::text_file::read_window::selection_with_max_bytes(call)?;
            Some(format!(
                "{:x}",
                Sha256::digest(serde_json::json!(window).to_string().as_bytes())
            ))
        } else {
            None
        };
        let directory_scope = if capability.wire.effect
            == desk_agent_protocol::capability_provider::CapabilityEffect::ReadFile
        {
            desk_diagnose_core::file_model_input::directory_read_authority(
                &session,
                &self.target_device_id,
                call,
                now_unix_ms,
            )?
        } else {
            None
        };
        desk_diagnose_core::future::phase(|| async {
            let source = if let Some(existing) = desk_diagnose_core::future::boxed(|| async {
                store.prepared_authority(&server_call_id).await
            })
            .await
            .map_err(|db_error| {
                error(
                    AgentErrorKind::Internal,
                    format!("failed to load prepared Provider authority: {db_error}"),
                    false,
                    false,
                )
            })? {
                if let CallAuthority::Directory(scope)=&existing && !directory_scope.as_ref().is_some_and(|current|scope.matches(current)){
                    return Err(error(AgentErrorKind::PermissionDenied,"Directory read authority changed",false,true))
                }
                existing
            } else if session.trigger_origin==desk_diagnose_core::session::TriggerOrigin::ScheduledTask {
                if desk_diagnose_core::permission_tools::is_toggle_readback(call) {return Ok(ReadOutcome::GrantRequired{input_mismatch:false});}
                CallAuthority::Grant(crate::capability_grant_store::task_grant::identity(&self.run_id,&server_call_id))
            } else if let Some(scope)=directory_scope {
                CallAuthority::Directory(scope)
            } else {
        let mut available_grants = desk_diagnose_core::future::boxed(|| async {
            store
                .list_for_subject(&self.run_id, &self.actor_id, &self.target_device_id)
                .await
        })
        .await
        .map_err(|db_error| {
            error(
                AgentErrorKind::Internal,
                format!("failed to load Provider grants: {db_error}"),
                false,
                false,
            )
        })?;

        if readback {
            available_grants.retain(|grant| {
                grant.canonical_input_digest_sha256.as_ref() == Some(&canonical_input_digest_sha256)
            });
            if available_grants.is_empty()
                || session.trigger_origin
                    == desk_diagnose_core::session::TriggerOrigin::ScheduledTask
            {
                return Ok(ReadOutcome::GrantRequired {
                    input_mismatch: false,
                });
            }
        }
        let grant_id=if let Some(grant) = desk_diagnose_core::future::boxed(|| async {
                store
                    .find_candidate(&available_grants, &call_authority)
                    .await
            })
            .await
            .map_err(|db_error| {
                error(
                    AgentErrorKind::Internal,
                    format!("failed to load Provider grant uses: {db_error}"),
                    false,
                    false,
                )
            })? {
                grant.grant_id.clone()
            } else if readback {
                return Ok(ReadOutcome::GrantRequired { input_mismatch:false });
            } else if risk_tier == CapabilityRiskTier::R0 {
                if !targetless && capability.wire.execution_locality != ExecutionLocality::Central {
                    desk_diagnose_core::future::boxed(|| {
                        require_connected_target_version(
                            &self.connections,
                            &self.target_connection_id,
                            TargetVersionGate::RemoteTool,
                        )
                    })
                    .await?;
                }
                let grant_id = format!(
                    "policy-auto-{:x}",
                    Sha256::digest(server_call_id.as_bytes())
                );
                let grant = CapabilityGrant {
                    schema_version: CAPABILITY_GRANT_SCHEMA_VERSION,
                    grant_id: grant_id.clone(),
                    actor_id: self.actor_id.clone(),
                    run_id: self.run_id.clone(),
                    input_revision: session.input_revision,
                    surface: ProductSurface::OssPersonalOwner,
                    target_device_id: self.target_device_id.clone(),
                    target_session_id: None,
                    provider_id: provider.wire.provider_id.clone(),
                    capability_id: capability.wire.capability_id.clone(),
                    tool_name: call.name.clone(),
                    tool_schema_version: capability.wire.input_schema_version,
                    effect: capability.wire.effect,
                    risk_tier,
                    resource_scope: resource_scope.clone(),
                    operation_scope: operation_scope.clone(),
                    export_destinations: Vec::new(),
                    allowed_envelope_ids: Vec::new(),
                    use_policy: CapabilityGrantUsePolicy::Reusable,
                    canonical_input_digest_sha256: Some(canonical_input_digest_sha256.clone()),
                    issued_by: CapabilityGrantIssuer::PolicyAuto,
                    issued_at_unix_ms: now_unix_ms,
                    remaining_uses: 1,
                    limits: CapabilityGrantLimits {
                        max_bytes_per_call: capability.wire.limits.max_output_bytes,
                        max_items_per_call: capability.wire.limits.max_objects,
                        max_calls: 1,
                    },
                    policy_revision: self.policy_revision,
                    readiness_revision: self.readiness_revision,
                    revoked_at_unix_ms: None,
                    revoked_reason: None,
                };
                desk_diagnose_core::future::boxed(|| async { store.issue(&grant).await })
                    .await
                    .map_err(|db_error| {
                        error(
                            AgentErrorKind::Internal,
                            format!("failed to issue policy-auto Provider grant: {db_error}"),
                            false,
                            false,
                        )
                    })?;
                grant_id
            } else if let desk_diagnose_core::capability_grant::NoGrant::Required {
                input_mismatch,
            } = desk_diagnose_core::capability_grant::on_no_grant(
                session.trigger_origin,
                desk_diagnose_core::capability_grant::differs_only_in_input(
                    &available_grants,
                    &call_authority,
                ),
            ) {
                return Ok(ReadOutcome::GrantRequired { input_mismatch });
            } else {
                return Err(error(
                    AgentErrorKind::PermissionDenied,
                    desk_diagnose_core::capability_grant::unavailable_grant_message(
                        &available_grants,
                        &call_authority,
                    ),
                    false,
                    true,
                ));
            };

        CallAuthority::Grant(grant_id)
        };
            desk_diagnose_core::future::phase(|| async {
        let prepare = |now_unix_ms| {
            let mut current = call_authority.clone();
            current.now_unix_ms = now_unix_ms;
            PrepareCapabilityCall {
                source:source.clone(),
                call_id: &server_call_id,
                turn_id: &self.turn_id,
                input_revision: session.input_revision,
                input_watermark: session.latest_input_seq,
                generation: 1,
                canonical_input_json: &canonical_input_json,
                call: current,
                exemption: None,
                window_digest:window_digest.clone(),
            }
        };
        let preparation = desk_diagnose_core::future::boxed(|| async {
            store
                .prepare_outcome(prepare(now_unix_ms), &self.provider_registry)
                .await
        })
        .await
        .map_err(|db_error| {
            error(
                AgentErrorKind::PermissionDenied,
                format!("Provider call authorization failed: {db_error}"),
                false,
                true,
            )
        })?;
        match preparation {
            crate::capability_grant_store::CapabilityPreparation::PermissionRequired(request) => {
                self.observed(call).stage(
                    desk_diagnose_core::model_observability::Stage::Preflight,
                    desk_diagnose_core::model_observability::StageOutcome::Passed,
                );
                self.observed(call).permission(
                    desk_diagnose_core::model_observability::PermissionOutcome::Waiting,
                );
                return Ok(ReadOutcome::PermissionRequired { request });
            }
            crate::capability_grant_store::CapabilityPreparation::Ready(work) => {
                if work.idempotent_replay && (readback || operation_scope == [desk_diagnose_core::permission_tools::UI_WAIT_OPERATION]) {
                    return Err(error(AgentErrorKind::PermissionDenied,"UI observation already claimed",false,true));
                }
                self.observe_ready_with_preflight(call, &session, work.work_id, Some(preflight_ms))
            }
        }
        if !targetless && capability.wire.execution_locality != ExecutionLocality::Central {
            desk_diagnose_core::future::boxed(|| {
                require_connected_target_version(
                    &self.connections,
                    &self.target_connection_id,
                    TargetVersionGate::RemoteTool,
                )
            })
            .await?;
        }
        let dispatch_id = match desk_diagnose_core::future::boxed(|| async {
            store.record_dispatch_intent_for_target(prepare(now_unix_ms), self.selected_device_fence.as_ref()).await
        })
        .await
        .map_err(|db_error| {
            error(
                AgentErrorKind::PermissionDenied,
                format!("Provider dispatch authorization failed: {db_error}"),
                false,
                true,
            )
        })? {
            DispatchIntentResult::Recorded { dispatch_id, .. } => dispatch_id,
            DispatchIntentResult::SupersededBeforeIntent { .. } => {
                return Err(error(
                    AgentErrorKind::PermissionDenied,
                    "Provider call was superseded by newer user input",
                    false,
                    true,
                ));
            }
            DispatchIntentResult::RevokedBeforeIntent { .. } => {
                return Err(error(
                    AgentErrorKind::PermissionDenied,
                    "Provider grant was revoked before dispatch",
                    false,
                    true,
                ));
            }
        };
        match desk_diagnose_core::future::boxed(|| async {
            store.claim_dispatch(&dispatch_id, now_unix_ms).await
        })
        .await
        .map_err(|db_error| {
            error(
                AgentErrorKind::Internal,
                format!("failed to claim Provider dispatch: {db_error}"),
                false,
                false,
            )
        })? {
            DispatchClaimResult::Claimed(_) => {}
            DispatchClaimResult::OutcomeUnknown { .. } => {
                return Err(error(
                    AgentErrorKind::PermissionDenied,
                    "Provider dispatch outcome is unknown and cannot be retried automatically",
                    false,
                    true,
                ));
            }
        }

        let current_time = || {
            u64::try_from(jiff::Timestamp::now().as_millisecond()).map_err(|_| {
                error(
                    AgentErrorKind::Internal,
                    "system clock predates the Unix epoch",
                    false,
                    false,
                )
            })
        };
        let (grant, authority_valid_until) = desk_diagnose_core::future::boxed(|| async {
            store
                .validate_claimed_authority(&dispatch_id, prepare(current_time()?), self.selected_device_fence.as_ref())
                .await
                .map_err(|db_error| {
                    error(
                        AgentErrorKind::PermissionDenied,
                        format!("Provider dispatch authority is unavailable: {db_error}"),
                        false,
                        true,
                    )
                })
        })
        .await?;
        let limits=grant.as_ref().map(|g|g.limits.clone()).unwrap_or_else(||desk_diagnose_core::provider_preflight::read::limits::descriptor_limits(capability));
        let authority_expiry = authority_valid_until
            .unwrap_or(u64::MAX)
            .min(
                read_preflight
                    .as_ref()
                    .map_or(u64::MAX, |preflight| preflight.valid_until_unix_ms()),
            );

        desk_diagnose_core::future::phase(|| async {
        let result: Result<ToolRunOutput, ProviderInvokeError> =
            if call.name == PREVIEW_COMPUTER_ACTION_TOOL {
                validate_preview_call(call)
                    .map(|content| ToolRunOutput {
                        ui_retirements: vec![],
                        directory_registration: false,
                        authorization: None,
                        format: desk_diagnose_core::seam::ToolOutputFormat::Text,
                        content,
                        image_data_url: None,
                        document_preview: None,
                    })
                    .map_err(Into::into)
            } else {
                desk_diagnose_core::future::boxed(|| async {
                    let candidates = if allows_retirement_checks(call, grant.as_ref()) {
                        desk_diagnose_core::ui_retirement::candidates(&session, &self.target_device_id, call)
                    } else {
                        Vec::new()
                    };
                    self.invoke(call, &limits, &source, authority_expiry, candidates).await
                })
                .await
            };
        match result {
            Ok(output) => {
                let post_now = current_time()?;
                let post_authority = async {
                    let post_grant = desk_diagnose_core::future::boxed(|| async {
                        store
                            .validate_claimed_authority(&dispatch_id, prepare(post_now), self.selected_device_fence.as_ref())
                            .await
                    })
                    .await
                    .map_err(|db_error| {
                        error(
                            AgentErrorKind::PermissionDenied,
                            format!("Provider result authority is unavailable: {db_error}"),
                            false,
                            true,
                        )
                    })?;
                    if capability.wire.execution_locality == ExecutionLocality::Edge {
                        desk_diagnose_core::future::boxed(|| async {
                            self.verify_current_readiness(capability).await
                        })
                        .await?;
                    }
                    if targetless || capability.wire.execution_locality == ExecutionLocality::Edge {
                        desk_diagnose_core::future::boxed(|| async {
                            self.validate_original_objects().await
                        })
                        .await?;
                    }
                    desk_diagnose_core::provider_preflight::read::limits::validate_output(
                        &self.provider_registry,
                        call,
                        &output,
                        &limits,
                    )?;
                    if desk_diagnose_core::provider_preflight::text_file::uses_session_file_read(
                        call,
                    )? {
                        let binding = self.object_binding()?;
                        desk_diagnose_core::provider_preflight::text_file::ResultFileRead::build_for_device(
                            &desk_diagnose_core::future::boxed(|| async {
                                self.authoritative_session().await
                            })
                            .await?,
                            binding.device_id,
                            call,
                            binding.destination,
                            post_now,
                        )?
                        .validate_output(&output)?;
                    }
                    Ok::<_, AgentError>(post_grant.0)
                }
                .await;
                let (_, result_digest_sha256) = tool_output_fingerprint(&output)?;
                let completion = CapabilityDispatchCompletion {
                    dispatch_id: dispatch_id.clone(),
                    call_id: server_call_id.clone(),
                    generation: 1,
                    outcome: CapabilityDispatchOutcome::Succeeded,
                    result_digest_sha256,
                };
                if let Err(db_error) = store
                    .record_dispatch_completion(&completion, current_time()?)
                    .await
                {
                    let _ = store
                        .mark_dispatch_outcome_unknown(
                            &dispatch_id,
                            &server_call_id,
                            1,
                            current_time()?,
                        )
                        .await;
                    return Err(error(
                        AgentErrorKind::Internal,
                        format!("Provider result could not be persisted safely: {db_error}"),
                        false,
                        false,
                    ));
                }
                let post_grant = post_authority?;
                if post_grant != grant || current_time()? >= authority_expiry {
                    return Err(error(
                        AgentErrorKind::PermissionDenied,
                        "Provider result authority changed or expired",
                        false,
                        true,
                    ));
                }
                self.verified_read_labels
                    .lock()
                    .map_err(|_| {
                        error(
                            AgentErrorKind::Internal,
                            "Provider result label state is unavailable",
                            false,
                            false,
                        )
                    })?
                    .insert(
                        call.id.clone(),
                        VerifiedReadLabel {
                            digest_sha256: completion.result_digest_sha256,
                            expires_at_unix_ms: authority_expiry,
                            failed: false,
                        },
                    );
                let mut output = output;
                output.authorization=match &source {
                    CallAuthority::Directory(scope)=>Some(scope.authorization()),
                    CallAuthority::Grant(_)=>grant.as_ref().and_then(|g|desk_diagnose_core::permission_grant::tool_authorization(&session,g,false))
                };
                Ok(ReadOutcome::Completed {
                    output,
                    ok: true,
                    event_id: None,
                    data_envelope: None,
                    background_task: None,
                })
            }
            Err(mut provider_error) => {
                let now=current_time()?;
                if now>=authority_expiry || store.validate_claimed_authority(&dispatch_id,prepare(now),self.selected_device_fence.as_ref()).await.is_err()
                    || (capability.wire.execution_locality==ExecutionLocality::Edge && self.verify_current_readiness(capability).await.is_err())
                    || self.validate_original_objects().await.is_err() {
                    provider_error.error=error(AgentErrorKind::PermissionDenied,"Provider result authority changed or expired",false,true);
                }
                if let Some((outcome, result_digest_sha256)) = provider_error.known_completion {
                    let completion = CapabilityDispatchCompletion {
                        dispatch_id: dispatch_id.clone(),
                        call_id: server_call_id.clone(),
                        generation: 1,
                        outcome,
                        result_digest_sha256,
                    };
                    if let Err(db_error) = store
                        .record_dispatch_completion(&completion, current_time()?)
                        .await
                    {
                        let _ = store
                            .mark_dispatch_outcome_unknown(
                                &dispatch_id,
                                &server_call_id,
                                1,
                                current_time()?,
                            )
                            .await;
                        return Err(error(
                            AgentErrorKind::Internal,
                            format!("Provider result could not be persisted safely: {db_error}"),
                            false,
                            false,
                        ));
                    }
                    return Err(provider_error.error);
                }
                desk_diagnose_core::future::boxed(|| async {
                    store
                        .mark_dispatch_outcome_unknown(
                            &dispatch_id,
                            &server_call_id,
                            1,
                            current_time()?,
                        )
                        .await
                        .map_err(|db_error| {
                            error(
                                AgentErrorKind::Internal,
                                format!(
                                    "Provider unknown outcome could not be persisted: {db_error}"
                                ),
                                false,
                                false,
                            )
                        })
                })
                .await?;
                Err(provider_error.error)
            }
        }
            }).await
        }).await
        })
        .await
    }
}
