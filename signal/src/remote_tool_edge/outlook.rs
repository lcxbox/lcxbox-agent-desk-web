use super::*;

impl SignalAiAgentTools {
    // Keep child execution state on the heap instead of embedding it in each caller.
    #[inline(never)]
    pub(super) fn authorize_and_execute_outlook_handoff<'a>(
        &'a self,
        call: &'a desk_diagnose_core::resolved_call::ResolvedCall,
    ) -> std::pin::Pin<Box<impl std::future::Future<Output = Result<ExecOutcome, AgentError>> + 'a>>
    {
        Box::pin(self.authorize_and_execute_outlook_handoff_inner(call))
    }

    pub(super) async fn authorize_and_execute_outlook_handoff_inner(
        &self,
        call: &desk_diagnose_core::resolved_call::ResolvedCall,
    ) -> Result<ExecOutcome, AgentError> {
        let surface_ref = self.selected_outlook_surface.clone().ok_or_else(|| {
            error(
                AgentErrorKind::PermissionDenied,
                "no fresh Outlook (new) application surface is available for this turn",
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
                    "Outlook handoff Provider is not registered",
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
        let initial_readiness =
            crate::computer_use_readiness::global_computer_use_readiness_cache()
                .get_fresh(&self.target_connection_id, jiff::Timestamp::now())
                .ok_or_else(|| {
                    error(
                        AgentErrorKind::TargetOffline,
                        "Outlook readiness expired before request sealing",
                        false,
                        true,
                    )
                })?;
        if initial_readiness.readiness.revision != self.readiness_revision {
            return Err(error(
                AgentErrorKind::PermissionDenied,
                "Outlook readiness changed before request sealing",
                false,
                true,
            ));
        }
        let interactive_session_incarnation = initial_readiness
            .readiness
            .interactive_session_incarnation
            .clone();
        let provider = self
            .provider_registry
            .provider_for_capability(&capability.wire.capability_id)
            .expect("registered Outlook capability has a Provider");
        let session =
            desk_diagnose_core::future::boxed(|| async { self.authoritative_session().await })
                .await?;
        let frozen = crate::capability_grant_store::computer_binding::FrozenAction::capture(
            &self.provider_registry,
            &session,
            &self.target_device_id,
            call,
        )?;

        let (canonical_input_json, canonical_input_digest_sha256) =
            Self::canonical_call_input(call)?;
        let now_unix_ms = u64::try_from(jiff::Timestamp::now().as_millisecond()).map_err(|_| {
            error(
                AgentErrorKind::Internal,
                "system clock predates the Unix epoch",
                false,
                false,
            )
        })?;
        let server_call_id = desk_diagnose_core::native_ids::background_action(
            &self.run_id,
            &self.turn_id,
            &call.id,
        );
        let evaluated = desk_diagnose_core::provider_preflight::OutlookCallPreflight::build(
            &self.provider_registry,
            ProductSurface::OssPersonalOwner,
            call,
            &server_call_id,
            &self.run_id,
            &self.target_device_id,
            &interactive_session_incarnation,
            self.readiness_revision,
            &surface_ref,
            now_unix_ms,
        )
        .inspect_err(|error| {
            self.observed(call).input_error(error);
        })?;
        if evaluated.canonical_input_json() != canonical_input_json {
            return Err(error(
                AgentErrorKind::PermissionDenied,
                "Outlook canonical input changed during request sealing",
                false,
                false,
            ));
        }
        let request = evaluated.request().clone();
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
        if call_authority.canonical_input_digest_sha256 != canonical_input_digest_sha256 {
            return Err(error(
                AgentErrorKind::PermissionDenied,
                "Outlook canonical input digest changed during request sealing",
                false,
                false,
            ));
        }
        let destination = call_authority
            .export_destinations
            .first()
            .cloned()
            .ok_or_else(|| {
                error(
                    AgentErrorKind::Internal,
                    "Outlook handoff has no fixed account destination",
                    false,
                    false,
                )
            })?;
        let store = SignalCapabilityGrantStore::new(self.db.clone());
        let grant_id = if let Some(existing) = desk_diagnose_core::future::boxed(|| async {
            store.prepared_grant_id(&server_call_id).await
        })
        .await
        .map_err(|db_error| {
            error(
                AgentErrorKind::Internal,
                format!("failed to load prepared Outlook authority: {db_error}"),
                false,
                false,
            )
        })? {
            existing
        } else if session.trigger_origin
            == desk_diagnose_core::session::TriggerOrigin::ScheduledTask
        {
            crate::capability_grant_store::task_grant::identity(&self.run_id, &server_call_id)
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
                        format!("failed to load Outlook grants: {db_error}"),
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
                            "Outlook draft handoff requires an active exact WriteExternalDraft grant",
                            false,
                            true,
                        ));
                    }
                }
            }
        };

        // The exact canonical tool bytes cross into an external, potentially
        // cloud-synchronised draft sink. Expand their destination only under
        // the matched grant, then run the unified sink check before dispatch.
        let source_envelope_id = format!("outlook-source-{server_call_id}");
        let source = DataEnvelope {
            schema_version: DATA_ENVELOPE_SCHEMA_VERSION,
            envelope_id: source_envelope_id.clone(),
            content: ContentRef::ImmutableBlob {
                blob_id: format!("outlook-input-{server_call_id}"),
                sha256: canonical_input_digest_sha256.clone(),
                size_bytes: canonical_input_json.len() as u64,
                media_type: "application/json".into(),
            },
            provenance: DataProvenance {
                source_provider_id: provider.wire.provider_id.clone(),
                source_tool_name: call.name.clone(),
                source_object_id: Some(server_call_id.clone()),
                source_envelope_ids: Vec::new(),
            },
            sensitivity: Sensitivity::Sensitive,
            allowed_destinations: Vec::new(),
            retention: RetentionBoundary {
                expires_at_unix_ms: Some(now_unix_ms.saturating_add(60_000)),
                delete_with_run: true,
            },
        };
        let (exported, _) = authorize_export(
            &source,
            &format!("outlook-export-{server_call_id}"),
            &ExportDataAuthorization {
                authorization_id: grant_id.clone(),
                source_envelope_ids: vec![source_envelope_id],
                destination: destination.clone(),
                max_sensitivity: Sensitivity::Sensitive,
                expires_at_unix_ms: now_unix_ms.saturating_add(60_000),
                max_bytes: capability.wire.limits.max_input_bytes,
            },
            now_unix_ms,
        )
        .map_err(|authorization_error| {
            error(
                AgentErrorKind::PermissionDenied,
                format!("Outlook sink authorization failed: {authorization_error}"),
                false,
                true,
            )
        })?;
        DefaultSinkAuthorizer
            .authorize(
                &destination,
                &[SinkInput {
                    envelope: &exported,
                    bytes: canonical_input_json.as_bytes(),
                }],
                now_unix_ms,
                capability.wire.limits.max_input_bytes as usize,
            )
            .map_err(|authorization_error| {
                error(
                    AgentErrorKind::PermissionDenied,
                    format!("Outlook sink projection was rejected: {authorization_error}"),
                    false,
                    true,
                )
            })?;

        // Re-resolve all mutable target/session bindings before creating the
        // durable dispatch intent. After intent, any transport uncertainty is
        // OutcomeUnknown and the one-shot grant is never restored.
        let dispatch_readiness =
            crate::computer_use_readiness::global_computer_use_readiness_cache()
                .get_fresh(&self.target_connection_id, jiff::Timestamp::now())
                .ok_or_else(|| {
                    error(
                        AgentErrorKind::TargetOffline,
                        "Outlook readiness expired before dispatch intent",
                        false,
                        true,
                    )
                })?;
        if dispatch_readiness.readiness.revision != self.readiness_revision
            || dispatch_readiness.readiness.interactive_session_incarnation
                != interactive_session_incarnation
        {
            return Err(error(
                AgentErrorKind::PermissionDenied,
                "Outlook readiness or interactive session changed before dispatch intent",
                false,
                true,
            ));
        }
        let target = {
            let map =
                desk_diagnose_core::future::boxed(|| async { self.connections.read().await }).await;
            map.get(&self.target_connection_id).cloned()
        }
        .ok_or_else(|| {
            error(
                AgentErrorKind::TargetOffline,
                "target host is not connected",
                false,
                true,
            )
        })?;
        check_target_version(&target, TargetVersionGate::ComputerUse)?;
        let audience = target.client_id.clone().ok_or_else(|| {
            error(
                AgentErrorKind::PermissionDenied,
                "target host has no bound client id",
                false,
                false,
            )
        })?;
        if audience != self.target_device_id {
            return Err(error(
                AgentErrorKind::PermissionDenied,
                "target device binding changed before Outlook dispatch intent",
                false,
                false,
            ));
        }

        let prepare = || PrepareCapabilityCall {
            proposal: Some(frozen.proposal().clone()),
            source: desk_diagnose_core::file_model_input::CallAuthority::Grant(grant_id.clone()),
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
                format!("Outlook handoff authorization failed: {db_error}"),
                false,
                true,
            )
        })?;
        let prepared = match prepared {
            crate::capability_grant_store::CapabilityPreparation::Ready(work) => {
                self.observe_ready(call, &session, work.work_id);
                work
            }
            crate::capability_grant_store::CapabilityPreparation::PermissionRequired(request) => {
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
        let dispatch_id = match desk_diagnose_core::future::boxed(|| async {
            store
                .record_dispatch_intent_for_target(prepare(), self.selected_device_fence.as_ref())
                .await
        })
        .await
        .map_err(|db_error| {
            error(
                AgentErrorKind::PermissionDenied,
                format!("Outlook dispatch authorization failed: {db_error}"),
                false,
                true,
            )
        })? {
            DispatchIntentResult::Recorded { dispatch_id, .. } => dispatch_id,
            DispatchIntentResult::SupersededBeforeIntent { .. } => {
                return Err(error(
                    AgentErrorKind::PermissionDenied,
                    "Outlook handoff was superseded by newer user input",
                    false,
                    true,
                ));
            }
            DispatchIntentResult::RevokedBeforeIntent { .. } => {
                return Err(error(
                    AgentErrorKind::PermissionDenied,
                    "Outlook grant was revoked before dispatch",
                    false,
                    true,
                ));
            }
        };
        let claimed = match desk_diagnose_core::future::boxed(|| async {
            store.claim_dispatch(&dispatch_id, now_unix_ms).await
        })
        .await
        .map_err(|db_error| {
            error(
                AgentErrorKind::Internal,
                format!("failed to claim Outlook dispatch: {db_error}"),
                false,
                false,
            )
        })? {
            DispatchClaimResult::Claimed(payload) => payload,
            DispatchClaimResult::OutcomeUnknown { .. } => {
                return Ok(ExecOutcome::Unknown(
                    desk_diagnose_core::session::ActionIdentity::new(
                        prepared.work_id,
                        server_call_id,
                        dispatch_id,
                        desk_diagnose_core::session::WorkKind::ComputerAction,
                    ),
                ));
            }
        };
        let generation = dispatch_id.clone();
        let plan = SealedComputerActionPlan {
        turn_scope: self.selected_device_fence.as_ref().map(|held| held.computer_action_scope()).transpose()?,
        schema_version: COMPUTER_USE_SCHEMA_VERSION,
        work_id: claimed.work_id.to_string(),
        action_request_id: server_call_id.clone(),
        execution_generation: generation.clone(),
        device_id: self.target_device_id.clone(),
        interactive_session_incarnation,
        adapter: ComputerUseAdapterRef {
            kind: ComputerUseAdapterKind::OutlookNewMailto,
            version:
                desk_diagnose_core::ai_agent::OUTLOOK_NEW_MAILTO_ADAPTER_VERSION
                    .into(),
        },
        approval_id: grant_id.clone(),
        approved_actor_id: self.actor_id.clone(),
        draft_hash: canonical_input_digest_sha256.clone(),
        expires_at: desk_utils::datetime::rfc3339(jiff::Timestamp::now() + jiff::SignedDuration::from_secs(30)),
        timeout_ms: 30_000,
        actions: vec![ComputerActionStep {
            target: surface_ref,
            action: ComputerActionKind::Communication(request),
            before_summary: "the reviewed Outlook (new) mailto handler is ready in the current interactive session".into(),
            after_intent: "open one bounded compose surface and stop before send".into(),
            verification: "return only AssistiveUnverified ManualOnly HandedOffToUser".into(),
        }],
    };
        plan.validate().map_err(|validation_error| {
            error(
                AgentErrorKind::Internal,
                format!("failed to seal Outlook handoff plan: {validation_error}"),
                false,
                false,
            )
        })?;
        let authz = AuthorizationBlock {
            snapshot_input: None,
            file_recovery_registration: None,
            version: AUTHORIZATION_BLOCK_VERSION,
            exec_admission_policy: ExecAdmissionPolicy::OwnerInteractive,
            scope: AgentScope {
                granted: vec![capability.required_capability],
                expires_at: None,
                policy_name: Some("oss-ai-agent-outlook-handoff".into()),
            },
            orchestrator_grants: vec![capability.wire.capability_id.clone()],
            max_risk: desk_agent_protocol::RiskLevel::Medium,
            actor: AuthzActor {
                user_id: self.actor_id.parse().ok(),
            },
            device: AuthzDevice { device_id: None },
            request_id: generation.clone(),
            session_id: Some(self.run_id.clone()),
            expires_at: Some(desk_utils::datetime::rfc3339(
                jiff::Timestamp::now() + jiff::SignedDuration::from_secs(30),
            )),
            issuer: "signal".into(),
            audience,
            signature: None,
        };
        let wrapper = AuthorizedControlPayload {
            inner: serde_json::to_value(&plan).map_err(|encode_error| {
                error(
                    AgentErrorKind::Internal,
                    format!("failed to encode Outlook handoff plan: {encode_error}"),
                    false,
                    false,
                )
            })?,
            authz,
        };
        let mut frame = SignalingModel::new_request(
            SignalingType::DispatchComputerAction,
            None,
            Some(&wrapper),
        )
        .map_err(|frame_error| {
            error(
                AgentErrorKind::TransportError,
                format!("failed to build Outlook handoff frame: {frame_error}"),
                false,
                false,
            )
        })?;
        frame.request_id = generation.clone();
        let text = serde_json::to_string(&frame).map_err(|encode_error| {
            error(
                AgentErrorKind::TransportError,
                format!("failed to encode Outlook handoff frame: {encode_error}"),
                false,
                false,
            )
        })?;
        desk_diagnose_core::future::boxed(|| async {
            store
                .bind_computer_transport(
                    &self.target_connection_id,
                    &plan,
                    &session,
                    &frozen,
                    self.model_egress_policy.as_ref(),
                )
                .await
        })
        .await
        .map_err(|_| {
            error(
                AgentErrorKind::Internal,
                "failed to freeze original Computer Action transport",
                false,
                false,
            )
        })?;
        let (completion_tx, completion_rx) = oneshot::channel();
        if !global_computer_action_pending().register(
            generation.clone(),
            self.target_connection_id.clone(),
            completion_tx,
        ) {
            return Err(error(
                AgentErrorKind::Internal,
                "duplicate Outlook execution generation",
                false,
                false,
            ));
        }
        if self.selected_device_fence.is_some() {
            store
                .validate_claimed_dispatch_for_target(
                    &dispatch_id,
                    prepare(),
                    self.selected_device_fence.as_ref(),
                )
                .await
                .map_err(|_| {
                    error(
                        AgentErrorKind::PermissionDenied,
                        "Device action authority changed before dispatch",
                        false,
                        true,
                    )
                })?;
        }
        let target = match desk_diagnose_core::future::boxed(|| {
            require_connected_target_version(
                &self.connections,
                &self.target_connection_id,
                TargetVersionGate::ComputerUse,
            )
        })
        .await
        {
            Ok(target) => target,
            Err(dispatch_error) => {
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
        };
        let sent = desk_diagnose_core::future::boxed(|| async { target.session.write().await })
            .await
            .text(text)
            .await
            .is_ok();
        desk_diagnose_core::future::boxed(|| async {
            self.finish_computer_action(&store, &frozen, &plan, completion_rx, sent, true)
                .await
        })
        .await
    }
}
