use super::*;

impl SignalAiAgentTools {
    #[cfg(test)]
    pub(super) fn browser_action_from_call(
        call: &ToolCall,
        server_call_id: &str,
    ) -> Result<BrowserActionRequest, AgentError> {
        desk_diagnose_core::provider_preflight::browser_action_from_call(call, server_call_id)
    }

    // Keep child execution state on the heap instead of embedding it in each caller.
    #[inline(never)]
    pub(super) fn authorize_and_execute_browser<'a>(
        &'a self,
        call: &'a desk_diagnose_core::resolved_call::ResolvedCall,
    ) -> std::pin::Pin<Box<impl std::future::Future<Output = Result<ExecOutcome, AgentError>> + 'a>>
    {
        Box::pin(self.authorize_and_execute_browser_inner(call))
    }

    pub(super) async fn authorize_and_execute_browser_inner(
        &self,
        call: &desk_diagnose_core::resolved_call::ResolvedCall,
    ) -> Result<ExecOutcome, AgentError> {
        let surface = self.selected_browser_surface.clone().ok_or_else(|| {
            error(
                AgentErrorKind::PermissionDenied,
                "no fresh browser surface is available for this turn",
                false,
                true,
            )
        })?;
        let capability = self
            .provider_registry
            .capability_for_tool(&call.name)
            .ok_or_else(|| {
                error(
                    AgentErrorKind::UnsupportedCapability,
                    "browser Provider is not registered",
                    false,
                    true,
                )
            })?;
        desk_diagnose_core::future::boxed(|| async {
            self.verify_current_readiness(capability).await
        })
        .await?;
        desk_diagnose_core::future::boxed(|| {
            ensure_target_version_if_connected(
                &self.connections,
                &self.target_connection_id,
                TargetVersionGate::ComputerUse,
            )
        })
        .await?;
        let provider = self
            .provider_registry
            .provider_for_capability(&capability.wire.capability_id)
            .expect("registered browser capability has a Provider");
        let session =
            desk_diagnose_core::future::boxed(|| async { self.authoritative_session().await })
                .await?;
        let frozen = crate::capability_grant_store::computer_binding::FrozenAction::capture(
            &self.provider_registry,
            &session,
            &self.target_device_id,
            call,
        )?;

        let now_unix_ms = u64::try_from(jiff::Timestamp::now().as_millisecond()).map_err(|_| {
            error(
                AgentErrorKind::Internal,
                "invalid browser preflight clock",
                false,
                false,
            )
        })?;
        let server_call_id = desk_diagnose_core::native_ids::background_action(
            &self.run_id,
            &self.turn_id,
            &call.id,
        );
        let evaluated = desk_diagnose_core::provider_preflight::BrowserCallPreflight::build(
            &self.provider_registry,
            ProductSurface::OssPersonalOwner,
            call,
            &server_call_id,
            &surface,
            now_unix_ms,
        )
        .inspect_err(|error| {
            self.observed(call).input_error(error);
        })?;
        if self.selected_device_fence.is_some() {
            evaluated.require_device_page(&session, &self.target_device_id, now_unix_ms)?;
        }
        let subject = desk_diagnose_core::provider_preflight::ProviderCallSubject {
            actor_id: &self.actor_id,
            run_id: &self.run_id,
            input_revision: session.input_revision,
            target_device_id: &self.target_device_id,
            policy_revision: self.policy_revision,
            readiness_revision: self.readiness_revision,
            now_unix_ms,
        };
        let call_authority = evaluated.grant_call(&subject)?;
        let request = evaluated.request().clone();
        let canonical_input_json = evaluated.canonical_input_json().to_string();
        let canonical_input_digest_sha256 =
            call_authority.canonical_input_digest_sha256.to_string();
        let resource_scope = call_authority.resource_scope.to_vec();
        let operation_scope = call_authority.operation_scope.to_vec();
        let export_destinations = call_authority.export_destinations.to_vec();
        let risk_tier = call_authority.risk_tier;
        let store = SignalCapabilityGrantStore::new(self.db.clone());
        desk_diagnose_core::future::phase(|| async {
            let grant_id = if let Some(existing) = desk_diagnose_core::future::boxed(|| async {
                store.prepared_grant_id(&server_call_id).await
            })
            .await
            .map_err(|db_error| {
                error(
                    AgentErrorKind::Internal,
                    format!("failed to load prepared browser authority: {db_error}"),
                    false,
                    false,
                )
            })? {
                existing
            } else if session.trigger_origin
                == desk_diagnose_core::session::TriggerOrigin::ScheduledTask
            {
                crate::capability_grant_store::task_grant::identity(&self.run_id, &server_call_id)
            } else if browser_policy_auto_authorized(risk_tier) {
                desk_diagnose_core::future::boxed(|| {
                    require_connected_target_version(
                        &self.connections,
                        &self.target_connection_id,
                        TargetVersionGate::ComputerUse,
                    )
                })
                .await?;
                let grant_id = format!(
                    "policy-auto-browser-{:x}",
                    Sha256::digest(
                        format!("{}:{}:{}", self.run_id, self.turn_id, call.id).as_bytes()
                    )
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
                    export_destinations: export_destinations.clone(),
                    allowed_envelope_ids: Vec::new(),
                    use_policy: CapabilityGrantUsePolicy::OneShotExact,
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
                            format!("failed to issue browser policy-auto grant: {db_error}"),
                            false,
                            false,
                        )
                    })?;
                grant_id
            } else {
                {
                    let grants = desk_diagnose_core::future::boxed(|| async {
                        let grants = store
                            .list_for_subject(&self.run_id, &self.actor_id, &self.target_device_id)
                            .await?;
                        store
                            .filter_live_ai_parents(&self.run_id, grants, call_authority.now_unix_ms)
                            .await
                    })
                    .await
                    .map_err(|db_error| {
                        error(
                            AgentErrorKind::Internal,
                            format!("failed to load browser grants: {db_error}"),
                            false,
                            false,
                        )
                    })?;
                    match desk_diagnose_core::capability_grant::select_grant(
                        &grants,
                        &call_authority,
                        session.trigger_origin,
                    ) {
                        desk_diagnose_core::capability_grant::GrantSelection::Selected(grant) => {
                            grant.grant_id.clone()
                        }
                        desk_diagnose_core::capability_grant::GrantSelection::Required {
                            input_mismatch,
                        } => return Ok(ExecOutcome::GrantRequired { input_mismatch }),
                        desk_diagnose_core::capability_grant::GrantSelection::Unavailable => {
                            return Err(error(
                                AgentErrorKind::PermissionDenied,
                                "browser action requires an active approved capability grant",
                                false,
                                true,
                            ));
                        }
                    }
                }
            };
            desk_diagnose_core::future::phase(|| async {
                let prepare = || PrepareCapabilityCall { proposal: Some(frozen.proposal().clone()),
                    source:desk_diagnose_core::file_model_input::CallAuthority::Grant(grant_id.clone()),
                    call_id: &server_call_id,
                    turn_id: &self.turn_id,
                    input_revision: session.input_revision,
                    input_watermark: session.latest_input_seq,
                    generation: 1,
                    canonical_input_json: &canonical_input_json,
                    call: call_authority.clone(),
                    exemption: None,
                    window_digest: None,
                };
                let prepared = desk_diagnose_core::future::boxed(|| async {
                    store
                        .prepare_outcome(prepare(), &self.provider_registry)
                        .await
                })
                .await
                .map_err(|db_error| {
                    error(
                        AgentErrorKind::PermissionDenied,
                        format!("browser call authorization failed: {db_error}"),
                        false,
                        true,
                    )
                })?;
                let prepared = match prepared {
                    crate::capability_grant_store::CapabilityPreparation::Ready(work) => {
                        self.observe_ready(call, &session, work.work_id);
                        work
                    }
                    crate::capability_grant_store::CapabilityPreparation::PermissionRequired(
                        request,
                    ) => {
                        self.observed(call).stage(
                            desk_diagnose_core::model_observability::Stage::Preflight,
                            desk_diagnose_core::model_observability::StageOutcome::Passed,
                        );
                        self.observed(call).permission(
                            desk_diagnose_core::model_observability::PermissionOutcome::Waiting,
                        );
                        return Ok(ExecOutcome::PermissionRequired { request });
                    }
                };
                desk_diagnose_core::future::boxed(|| {
                    require_connected_target_version(
                        &self.connections,
                        &self.target_connection_id,
                        TargetVersionGate::ComputerUse,
                    )
                })
                .await?;
                let dispatch_id = match desk_diagnose_core::future::boxed(|| async {
                    store
                        .record_dispatch_intent_for_target(
                            prepare(),
                            self.selected_device_fence.as_ref(),
                        )
                        .await
                })
                .await
                .map_err(|db_error| {
                    error(
                        AgentErrorKind::PermissionDenied,
                        format!("browser dispatch authorization failed: {db_error}"),
                        false,
                        true,
                    )
                })? {
                    DispatchIntentResult::Recorded { dispatch_id, .. } => dispatch_id,
                    DispatchIntentResult::SupersededBeforeIntent { .. } => {
                        return Err(error(
                            AgentErrorKind::PermissionDenied,
                            "browser call was superseded by newer user input",
                            false,
                            true,
                        ));
                    }
                    DispatchIntentResult::RevokedBeforeIntent { .. } => {
                        return Err(error(
                            AgentErrorKind::PermissionDenied,
                            "browser grant was revoked before dispatch",
                            false,
                            true,
                        ));
                    }
                };
                desk_diagnose_core::future::phase(|| async {
                    let claimed = match desk_diagnose_core::future::boxed(|| async {
                        store.claim_dispatch(&dispatch_id, now_unix_ms).await
                    })
                    .await
                    .map_err(|db_error| {
                        error(
                            AgentErrorKind::Internal,
                            format!("failed to claim browser dispatch: {db_error}"),
                            false,
                            false,
                        )
                    })? {
                        DispatchClaimResult::Claimed(payload) => payload,
                        DispatchClaimResult::OutcomeUnknown { .. } => {
                            return Ok(ExecOutcome::Unknown(
                                desk_diagnose_core::session::ActionIdentity::new(
                                    prepared.work_id,
                                    &server_call_id,
                                    &dispatch_id,
                                    desk_diagnose_core::session::WorkKind::ComputerAction,
                                ),
                            ));
                        }
                    };

                    macro_rules! browser_pre_send {
                        ($result:expr) => {
                            match $result {
                                Ok(value) => value,
                                Err(dispatch_error) => {
                                    desk_diagnose_core::future::boxed(|| {
                                        record_computer_action_pre_send_failure(
                                            &store,
                                            &dispatch_id,
                                            &server_call_id,
                                            now_unix_ms,
                                            &dispatch_error,
                                        )
                                    })
                                    .await?;
                                    return Err(dispatch_error);
                                }
                            }
                        };
                    }

                    let readiness = browser_pre_send!(
                        crate::computer_use_readiness::global_computer_use_readiness_cache()
                            .get_fresh(&self.target_connection_id, jiff::Timestamp::now())
                            .ok_or_else(|| {
                                error(
                                    AgentErrorKind::TargetOffline,
                                    "browser readiness expired before dispatch",
                                    false,
                                    true,
                                )
                            })
                    );
                    let generation = dispatch_id.clone();
                    let plan = SealedComputerActionPlan {
            turn_scope: self.selected_device_fence.as_ref()
                .map(desk_diagnose_core::action_turn_fence::AgentTurnFence::computer_action_scope)
                .transpose()?,
            schema_version: COMPUTER_USE_SCHEMA_VERSION,
            work_id: claimed.work_id.to_string(),
            action_request_id: server_call_id.clone(),
            execution_generation: generation.clone(),
            device_id: self.target_device_id.clone(),
            interactive_session_incarnation: readiness.readiness.interactive_session_incarnation,
            adapter: ComputerUseAdapterRef {
                kind: ComputerUseAdapterKind::BrowserExtension,
                version: desk_diagnose_core::ai_agent::BROWSER_EXTENSION_ADAPTER_VERSION.into(),
            },
            approval_id: grant_id.clone(),
            approved_actor_id: self.actor_id.clone(),
            draft_hash: canonical_input_digest_sha256.clone(),
            expires_at: desk_utils::datetime::rfc3339(jiff::Timestamp::now() + jiff::SignedDuration::from_secs(30)),
            timeout_ms: 30_000,
            actions: vec![ComputerActionStep {
                target: surface,
                action: ComputerActionKind::Browser(request),
                before_summary:
                    "browser surface is bound to the approved profile and page revision".into(),
                after_intent: "perform one closed semantic browser action".into(),
                verification: "return only a typed page-bound semantic result".into(),
            }],
        };
                    browser_pre_send!(plan.validate().map_err(|validation_error| {
                        error(
                            AgentErrorKind::Internal,
                            format!("failed to seal browser plan: {validation_error}"),
                            false,
                            false,
                        )
                    }));
                    let target = browser_pre_send!({
                        let map = self.connections.read().await;
                        let target = if self.selected_device_fence.is_some() {
                            map.current_oss_server(&self.target_device_id)
                                .filter(|state| {
                                    state.model.connection_id == self.target_connection_id
                                        && request_devices::selected_read_connection(state)
                                })
                        } else {
                            map.get(&self.target_connection_id)
                        };
                        target.cloned().ok_or_else(|| {
                            error(
                                AgentErrorKind::TargetOffline,
                                "target host is not connected",
                                false,
                                true,
                            )
                        })
                    });
                    browser_pre_send!(check_target_version(
                        &target,
                        TargetVersionGate::ComputerUse
                    ));
                    let audience = browser_pre_send!(target.client_id.clone().ok_or_else(|| {
                        error(
                            AgentErrorKind::PermissionDenied,
                            "target host has no bound client id",
                            false,
                            false,
                        )
                    }));
                    if audience != self.target_device_id {
                        let dispatch_error = error(
                            AgentErrorKind::PermissionDenied,
                            "target device binding changed before browser dispatch",
                            false,
                            false,
                        );
                        desk_diagnose_core::future::boxed(|| async {
                            record_computer_action_pre_send_failure(
                                &store,
                                &dispatch_id,
                                &server_call_id,
                                now_unix_ms,
                                &dispatch_error,
                            )
                            .await
                        })
                        .await?;
                        return Err(dispatch_error);
                    }
                    let max_risk = match risk_tier {
                        CapabilityRiskTier::R0 | CapabilityRiskTier::R1 => {
                            desk_agent_protocol::RiskLevel::Low
                        }
                        CapabilityRiskTier::R2 => desk_agent_protocol::RiskLevel::Medium,
                        CapabilityRiskTier::R3 => desk_agent_protocol::RiskLevel::High,
                    };
                    let text=desk_diagnose_core::future::phase(|| async {
                    let authz = AuthorizationBlock {
                        snapshot_input: None,                        file_recovery_registration: None,
                        version: AUTHORIZATION_BLOCK_VERSION,
                        exec_admission_policy: ExecAdmissionPolicy::OwnerInteractive,
                        scope: AgentScope {
                            granted: vec![capability.required_capability],
                            expires_at: None,
                            policy_name: Some("oss-ai-agent-browser".into()),
                        },
                        orchestrator_grants: vec![capability.wire.capability_id.clone()],
                        max_risk,
                        actor: AuthzActor {
                            user_id: self.actor_id.parse().ok(),
                        },
                        device: AuthzDevice { device_id: None },
                        request_id: generation.clone(),
                        session_id: Some(self.run_id.clone()),
                        expires_at: Some(
                            desk_utils::datetime::rfc3339(jiff::Timestamp::now() + jiff::SignedDuration::from_secs(30)),
                        ),
                        issuer: "signal".into(),
                        audience,
                        signature: None,
                    };
                    let wrapper = AuthorizedControlPayload {
                        inner: browser_pre_send!(serde_json::to_value(&plan).map_err(
                            |encode_error| {
                                error(
                                    AgentErrorKind::Internal,
                                    format!("failed to encode browser plan: {encode_error}"),
                                    false,
                                    false,
                                )
                            }
                        )),
                        authz,
                    };
                    let mut frame = browser_pre_send!(
                        SignalingModel::new_request(
                            SignalingType::DispatchComputerAction,
                            None,
                            Some(&wrapper),
                        )
                        .map_err(|frame_error| {
                            error(
                                AgentErrorKind::TransportError,
                                format!("failed to build browser frame: {frame_error}"),
                                false,
                                false,
                            )
                        })
                    );
                    frame.request_id = generation.clone();
                    let text =
                        browser_pre_send!(serde_json::to_string(&frame).map_err(|encode_error| {
                            error(
                                AgentErrorKind::TransportError,
                                format!("failed to encode browser frame: {encode_error}"),
                                false,
                                false,
                            )
                        }));
                    Ok::<_,AgentError>(text)
                    }).await?;
                    let durable = !matches!(
                        capability.wire.execution_policy,
                        ExecutionPolicy::InlineOnly
                    );
                    if durable {
                        browser_pre_send!(
                            desk_diagnose_core::future::checked_boxed(|| store
                                .bind_computer_transport(
                                    &self.target_connection_id,
                                    &plan,
                                    &session,
                                    &frozen,
                                    self.model_egress_policy.as_ref()
                                ))
                                .await
                                .map_err(|_| {
                                    error(
                                        AgentErrorKind::Internal,
                                        "failed to freeze original Computer Action transport",
                                        false,
                                        false,
                                    )
                                })
                        );
                    }
                    let (completion_tx, completion_rx) = oneshot::channel();
                    if !global_computer_action_pending().register(
                        generation.clone(),
                        self.target_connection_id.clone(),
                        completion_tx,
                    ) {
                        let dispatch_error = error(
                            AgentErrorKind::Internal,
                            "duplicate browser execution generation",
                            false,
                            false,
                        );
                        desk_diagnose_core::future::boxed(|| async {
                            record_computer_action_pre_send_failure(
                                &store,
                                &dispatch_id,
                                &server_call_id,
                                now_unix_ms,
                                &dispatch_error,
                            )
                            .await
                        })
                        .await?;
                        return Err(dispatch_error);
                    }
                    if self.selected_device_fence.is_some() {
                        browser_pre_send!(
                            desk_diagnose_core::future::checked_boxed(|| store
                                .validate_claimed_dispatch_for_target(
                                    &dispatch_id,
                                    prepare(),
                                    self.selected_device_fence.as_ref(),
                                ))
                                .await
                                .map_err(|_| error(
                                    AgentErrorKind::PermissionDenied,
                                    "Selected browser action no longer has authority",
                                    false,
                                    true,
                                ))
                        );
                    }
                    let sent = desk_diagnose_core::future::boxed(|| async {
                        target.session.write().await
                    })
                    .await
                    .text(text)
                    .await
                    .is_ok();
                    desk_diagnose_core::future::boxed(|| async {
                        self.finish_computer_action(
                            &store,
                            &frozen,
                            &plan,
                            completion_rx,
                            sent,
                            durable,
                        )
                        .await
                    })
                    .await
                })
                .await
            })
            .await
        })
        .await
    }
}
