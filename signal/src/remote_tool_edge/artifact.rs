use super::*;

impl SignalAiAgentTools {
    // Keep child execution state on the heap instead of embedding it in each caller.
    #[inline(never)]
    pub(super) fn authorize_and_execute_artifact<'a>(
        &'a self,
        call: &'a desk_diagnose_core::resolved_call::ResolvedCall,
    ) -> std::pin::Pin<Box<impl std::future::Future<Output = Result<ExecOutcome, AgentError>> + 'a>>
    {
        Box::pin(self.authorize_and_execute_artifact_inner(call))
    }

    pub(super) async fn authorize_and_execute_artifact_inner(
        &self,
        call: &desk_diagnose_core::resolved_call::ResolvedCall,
    ) -> Result<ExecOutcome, AgentError> {
        let capability = self
            .provider_registry
            .capability_for_tool(&call.name)
            .ok_or_else(|| {
                error(
                    AgentErrorKind::UnsupportedCapability,
                    "artifact Provider is not registered",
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
        desk_diagnose_core::future::phase(|| async {
        let session =
            desk_diagnose_core::future::boxed(|| async { self.authoritative_session().await })
                .await?;
        let frozen = crate::capability_grant_store::computer_binding::FrozenAction::capture(
            &self.provider_registry,&session,&self.target_device_id,call)?;

        let required_capability=capability.required_capability;
        let orchestrator_grant=capability.wire.capability_id.as_str();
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
        let subject = desk_diagnose_core::provider_preflight::ProviderCallSubject {
            actor_id: &self.actor_id,
            run_id: &self.run_id,
            input_revision: session.input_revision,
            target_device_id: &self.target_device_id,
            policy_revision: self.policy_revision,
            readiness_revision: self.readiness_revision,
            now_unix_ms,
        };
        let artifact_preflight=desk_diagnose_core::provider_preflight::ArtifactCallPreflight::from_device_session(
            &self.provider_registry,ProductSurface::OssPersonalOwner,&session,&self.target_device_id,call,now_unix_ms
        ).inspect_err(|error|self.observed(call).input_error(error))?;
        let call_authority = artifact_preflight.grant_call(&subject)?;
        let canonical_input_json=artifact_preflight.canonical_input_json();
        let canonical_input_digest_sha256=call_authority.canonical_input_digest_sha256.to_owned();
        let store = SignalCapabilityGrantStore::new(self.db.clone());
        desk_diagnose_core::future::phase(|| async {
        let grant_id = if let Some(existing) = desk_diagnose_core::future::boxed(|| async {
            store.prepared_grant_id(&server_call_id).await
        })
        .await
        .map_err(|db_error| {
            error(
                AgentErrorKind::Internal,
                format!("failed to load prepared artifact authority: {db_error}"),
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
                    format!("failed to load artifact grants: {db_error}"),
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
                            "artifact creation requires an active approved capability grant",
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
            canonical_input_json,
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
                format!("artifact call authorization failed: {db_error}"),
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
        desk_diagnose_core::future::boxed(|| {
            require_connected_target_version(
                &self.connections,
                &self.target_connection_id,
                TargetVersionGate::ComputerUse,
            )
        })
        .await?;
        let dispatch_id = match desk_diagnose_core::future::boxed(|| async {
            store.record_dispatch_intent_for_target(prepare(), self.selected_device_fence.as_ref()).await
        })
        .await
        .map_err(|db_error| {
            error(
                AgentErrorKind::PermissionDenied,
                format!("artifact dispatch authorization failed: {db_error}"),
                false,
                true,
            )
        })? {
            DispatchIntentResult::Recorded { dispatch_id, .. } => dispatch_id,
            DispatchIntentResult::SupersededBeforeIntent { .. } => {
                return Err(error(
                    AgentErrorKind::PermissionDenied,
                    "artifact call was superseded by newer user input",
                    false,
                    true,
                ));
            }
            DispatchIntentResult::RevokedBeforeIntent { .. } => {
                return Err(error(
                    AgentErrorKind::PermissionDenied,
                    "artifact grant was revoked before dispatch",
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
                format!("failed to claim artifact dispatch: {db_error}"),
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
                        dispatch_id,
                        desk_diagnose_core::session::WorkKind::ComputerAction,
                    ),
                ));
            }
        };

        macro_rules! artifact_pre_send {
            ($result:expr) => {
                match $result {
                    Ok(value) => value,
                    Err(dispatch_error) => {
                        desk_diagnose_core::future::boxed(|| record_computer_action_pre_send_failure(
                            &store,
                            &dispatch_id,
                            &server_call_id,
                            now_unix_ms,
                            &dispatch_error,
                        ))
                        .await?;
                        return Err(dispatch_error);
                    }
                }
            };
        }

        let readiness = artifact_pre_send!(
            crate::computer_use_readiness::global_computer_use_readiness_cache()
                .get_fresh(&self.target_connection_id, jiff::Timestamp::now())
                .ok_or_else(|| {
                    error(
                        AgentErrorKind::TargetOffline,
                        "artifact readiness expired before dispatch",
                        false,
                        true,
                    )
                })
        );
        let generation = dispatch_id.clone();
        let action=artifact_preflight.action().clone();
        let (before_summary,after_intent,verification)=match &action {
            ComputerActionKind::File(FilePatchAction::CreateWorkDirectory{..})=>(
                "new child directory must not exist",
                "create one empty work directory without overwrite",
                "verify parent and new directory identity",
            ),
            ComputerActionKind::File(FilePatchAction::CreateTextArtifact{..})=>(
                "new artifact does not exist in the selected directory",
                "create one new UTF-8 artifact without overwrite",
                "reopen through the retained parent handle and verify exact bytes plus SHA-256",
            ),
            ComputerActionKind::File(FilePatchAction::CreateLocalCommunicationDraftArtifact{..})=>(
                "new local communication draft does not exist in the selected directory",
                "create one inert local-only UTF-8 plain-text draft without overwrite or external delivery",
                "re-render with shared trusted logic, reopen through the retained parent handle, and verify exact bytes plus SHA-256",
            ),
            ComputerActionKind::DocumentConversion(_)=>(
                "new converted document does not exist in the selected directory",
                "convert the verified source in process and create one new output without overwrite",
                "verify the source identity and digest, then reopen the new output and verify exact bytes plus SHA-256",
            ),
            ComputerActionKind::File(FilePatchAction::CreateSpreadsheetArtifact{..}|FilePatchAction::CreateSpreadsheetFormulaArtifact{..}|FilePatchAction::CreateWordReportArtifact{..})=>(
                "new Office artifact does not exist in the selected directory",
                "materialize approved table data as a new Office file without overwrite",
                "verify the generated package and any approved formula, then reopen and verify exact bytes plus SHA-256",
            ),
            _=>unreachable!("artifact preflight only admits creation actions"),
        };
        let plan = SealedComputerActionPlan {
            turn_scope: self.selected_device_fence.as_ref().map(|held| held.computer_action_scope()).transpose()?,
            schema_version: COMPUTER_USE_SCHEMA_VERSION,
            work_id: claimed.work_id.to_string(),
            action_request_id: server_call_id.clone(),
            execution_generation: generation.clone(),
            device_id: self.target_device_id.clone(),
            interactive_session_incarnation: readiness.readiness.interactive_session_incarnation,
            adapter: ComputerUseAdapterRef {
                kind: if matches!(action, ComputerActionKind::DocumentConversion(_)) {
                    ComputerUseAdapterKind::DocumentConversion
                } else {
                    ComputerUseAdapterKind::FileSystem
                },
                version: artifact_preflight.adapter_version().into(),
            },
            approval_id: grant_id.clone(),
            approved_actor_id: self.actor_id.clone(),
            draft_hash: canonical_input_digest_sha256.clone(),
            expires_at: desk_utils::datetime::rfc3339(jiff::Timestamp::now() + jiff::SignedDuration::from_secs(30)),
            timeout_ms: if matches!(action, ComputerActionKind::DocumentConversion(_)) {
                60_000
            } else {
                30_000
            },
            actions: vec![ComputerActionStep {
                target: artifact_preflight.target().clone(),
                action,
                before_summary:before_summary.into(),
                after_intent:after_intent.into(),
                verification:verification.into(),
            }],
        };
        artifact_pre_send!(plan.validate().map_err(|validation_error| {
            error(
                AgentErrorKind::Internal,
                format!("failed to seal artifact plan: {validation_error}"),
                false,
                false,
            )
        }));
        let target = artifact_pre_send!({
            let map = self.connections.read().await;
            map.get(&self.target_connection_id).cloned().ok_or_else(|| {
                error(
                    AgentErrorKind::TargetOffline,
                    "target host is not connected",
                    false,
                    true,
                )
            })
        });
        artifact_pre_send!(check_target_version(&target, TargetVersionGate::ComputerUse));
        let audience =
            artifact_pre_send!(target.client_id.clone().ok_or_else(|| {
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
                "target device binding changed before artifact dispatch",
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
        let file_recovery_registration =
            artifact_pre_send!(desk_diagnose_core::future::checked_boxed(|| self.prepare_file_recovery_registration(&plan)).await);
        let text = desk_diagnose_core::future::phase(|| async {
        let authz = AuthorizationBlock {
            snapshot_input: None,            file_recovery_registration,
            version: AUTHORIZATION_BLOCK_VERSION,
            exec_admission_policy: ExecAdmissionPolicy::OwnerInteractive,
            scope: AgentScope {
                granted: vec![required_capability],
                expires_at: None,
                policy_name: Some("oss-ai-agent-artifact".into()),
            },
            orchestrator_grants: vec![orchestrator_grant.into()],
            max_risk: desk_agent_protocol::RiskLevel::Medium,
            actor: AuthzActor {
                user_id: self.actor_id.parse().ok(),
            },
            device: AuthzDevice { device_id: None },
            request_id: generation.clone(),
            session_id: Some(self.run_id.clone()),
            expires_at: Some(desk_utils::datetime::rfc3339(jiff::Timestamp::now() + jiff::SignedDuration::from_secs(30))),
            issuer: "signal".into(),
            audience,
            signature: None,
        };
        let wrapper = AuthorizedControlPayload {
            inner: artifact_pre_send!(serde_json::to_value(&plan).map_err(|encode_error| {
                error(
                    AgentErrorKind::Internal,
                    format!("failed to encode artifact plan: {encode_error}"),
                    false,
                    false,
                )
            })),
            authz,
        };
        let frame = artifact_pre_send!(
            SignalingModel::new_request(
                SignalingType::DispatchComputerAction,
                None,
                Some(&wrapper),
            )
            .map_err(|frame_error| {
                error(
                    AgentErrorKind::TransportError,
                    format!("failed to build artifact frame: {frame_error}"),
                    false,
                    false,
                )
            })
        );
        let mut frame = frame;
        frame.request_id = generation.clone();
        let text = artifact_pre_send!(serde_json::to_string(&frame).map_err(|encode_error| {
            error(
                AgentErrorKind::TransportError,
                format!("failed to encode artifact frame: {encode_error}"),
                false,
                false,
            )
        }));
        Ok::<_,AgentError>(text)
        }).await?;
        artifact_pre_send!(
            desk_diagnose_core::future::checked_boxed(|| store
                .bind_computer_transport(
                    &self.target_connection_id,
                    &plan,
                    &session,
                    &frozen,
                    self.model_egress_policy.as_ref()
                ))
                .await
                .map_err(|_| error(
                    AgentErrorKind::Internal,
                    "failed to freeze original Computer Action transport",
                    false,
                    false
                ))
        );
        if self.selected_device_fence.is_some()
            && desk_diagnose_core::future::checked_boxed(|| store
                .validate_claimed_dispatch_for_target(
                    &dispatch_id,
                    prepare(),
                    self.selected_device_fence.as_ref(),
                ))
                .await
                .is_err()
        {
            let dispatch_error = error(
                AgentErrorKind::PermissionDenied,
                "Device action authority changed before dispatch",
                false,
                true,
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
        let (completion_tx, completion_rx) = oneshot::channel();
        if !global_computer_action_pending().register(
            generation.clone(),
            self.target_connection_id.clone(),
            completion_tx,
        ) {
            let dispatch_error = error(
                AgentErrorKind::Internal,
                "duplicate artifact execution generation",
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
            }).await
        }).await
        }).await
        }).await
    }
}
