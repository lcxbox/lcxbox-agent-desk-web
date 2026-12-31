use super::*;

impl SignalAiAgentTools {
    // Keep child execution state on the heap instead of embedding it in each caller.
    #[inline(never)]
    pub(super) fn authorize_and_execute_command<'a>(
        &'a self,
        call: &'a ToolCall,
        ctx: &'a ExecContext,
        authority: Option<&'a desk_diagnose_core::command_confirmation::CommandAuthority>,
    ) -> std::pin::Pin<Box<impl std::future::Future<Output = Result<ExecOutcome, AgentError>> + 'a>>
    {
        Box::pin(self.authorize_and_execute_command_inner(call, ctx, authority))
    }

    /// Execute a command call under `authority`, the approval or exemption
    /// the selected-device loop resolved; without one, the call needs an
    /// approved request for its exact input.
    pub(super) async fn authorize_and_execute_command_inner(
        &self,
        call: &ToolCall,
        ctx: &ExecContext,
        authority: Option<&desk_diagnose_core::command_confirmation::CommandAuthority>,
    ) -> Result<ExecOutcome, AgentError> {
        use desk_diagnose_core::command_confirmation::CommandAuthority;
        if call.name != desk_agent_protocol::tool_names::COMMAND_RUN {
            return Err(error(
                AgentErrorKind::UnsupportedCapability,
                "command Provider is not registered",
                false,
                true,
            ));
        }
        let session =
            desk_diagnose_core::future::boxed(|| async { self.authoritative_session().await })
                .await?;
        if session.input_revision == 0 || session.latest_input_seq == 0 {
            return Err(error(
                AgentErrorKind::Internal,
                "command execution requires an accepted run input",
                false,
                false,
            ));
        }
        desk_diagnose_core::future::boxed(|| {
            ensure_target_version_if_connected(
                &self.connections,
                &self.target_connection_id,
                TargetVersionGate::EdgeExec,
            )
        })
        .await?;
        let (_, canonical_input_json) = desk_diagnose_core::request_devices::command_input(
            call,
            self.selected_device_fence.is_some(),
        )?;
        let canonical_input_digest_sha256 =
            format!("{:x}", Sha256::digest(canonical_input_json.as_bytes()));
        let authority = match authority {
            Some(authority) => authority.clone(),
            None => {
                let (request_id, confirmation) =
                    desk_diagnose_core::command_confirmation::CommandConfirmation::approved_request_for_call(
                        &session,
                        &self.target_device_id,
                        &canonical_input_json,
                    )?;
                CommandAuthority::Approved {
                    request_id: request_id.into(),
                    confirmation: Box::new(confirmation.clone()),
                }
            }
        };
        let confirmation = authority.confirmation().clone();
        let exemption = authority.exemption();
        let now_unix_ms = u64::try_from(jiff::Timestamp::now().as_millisecond()).map_err(|_| {
            error(
                AgentErrorKind::Internal,
                "system clock predates the Unix epoch",
                false,
                false,
            )
        })?;
        let policy = desk_diagnose_core::future::boxed(|| async {
            crate::command_policy::current(
                &self.db,
                self.connections.as_ref(),
                &self.target_connection_id,
                &self.actor_id,
                &session,
                now_unix_ms,
            )
            .await
        })
        .await?;
        if exemption == Some(desk_agent_protocol::exec::ApprovalExemption::CommandTemplate)
            && !crate::desktop_assistance::allows_command_template_exemption_for_session(
                &session,
                policy.commands_enabled,
            )
        {
            return Err(error(
                AgentErrorKind::PermissionDenied,
                "command template exemption is not allowed in the current collaboration scope",
                false,
                true,
            ));
        }
        policy.revalidate(&confirmation, &canonical_input_json, session.input_revision)?;
        let validation_input = confirmation.validation_input.clone();

        let capability = self
            .provider_registry
            .capability_for_tool(&call.name)
            .filter(|capability| {
                capability.required_capability
                    == desk_agent_protocol::Capability::CommandRunConfirmed
            })
            .ok_or_else(|| {
                error(
                    AgentErrorKind::UnsupportedCapability,
                    "command Provider is not registered",
                    false,
                    true,
                )
            })?;
        let provider = self
            .provider_registry
            .provider_for_capability(&capability.wire.capability_id)
            .expect("registered command capability has a Provider");
        desk_diagnose_core::future::boxed(|| async {
            self.verify_current_readiness(capability).await
        })
        .await?;
        let resource_scope = confirmation.resource_scope()?;
        let operation_scope = vec![desk_agent_protocol::tool_names::COMMAND_RUN.into()];
        // An interactive command runs under the id its approved permission
        // derived: the owner's carrier was prepared and consumed for that id.
        // An exempt command is never interactive.
        let server_call_id = match &authority {
            CommandAuthority::Approved { request_id, .. } => {
                confirmation.interactive_request_id(&session.conversation_id, request_id)
            }
            CommandAuthority::Exempt { .. } => None,
        }
        .unwrap_or_else(|| {
            desk_diagnose_core::native_ids::background_action(&self.run_id, &self.turn_id, &call.id)
        });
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
            risk_tier: CapabilityRiskTier::R3,
            resource_scope: &resource_scope,
            operation_scope: &operation_scope,
            export_destinations: &[],
            envelope_ids: &[],
            canonical_input_digest_sha256: &canonical_input_digest_sha256,
            byte_count: canonical_input_json.len() as u64,
            item_count: 1,
            policy_revision: self.policy_revision,
            readiness_revision: self.readiness_revision,
            now_unix_ms,
        };
        let store = SignalCapabilityGrantStore::new(self.db.clone());
        let prepared_grant_id = desk_diagnose_core::future::boxed(|| async {
            store.prepared_grant_id(&server_call_id).await
        })
        .await
        .map_err(|db_error| {
            error(
                AgentErrorKind::Internal,
                format!("failed to load prepared command authority: {db_error}"),
                false,
                false,
            )
        })?;
        // A first execution freezes the result origin and export context
        // before anything is reserved, so a failed capture leaves no use
        // consumed and no dispatch intent.
        let capture_origin = || {
            let origin =
                desk_diagnose_core::action_result::ActionResultOrigin::capture_confirmed_command(
                    &self.provider_registry,
                    &session,
                    &confirmation,
                    call,
                    now_unix_ms,
                )?;
            let completion_context = origin
                .command_completion
                .as_ref()
                .ok_or_else(completion::invalid)?;
            let model_export = self
                .model_egress_policy
                .as_ref()
                .map(|policy| {
                    crate::capability_grant_store::computer_export::ComputerExportContext::capture_command(
                        policy,
                        &session,
                        completion_context,
                    )
                })
                .transpose()
                .map_err(|_| completion::invalid())?;
            Ok::<_, AgentError>((origin, model_export))
        };
        let captured = if prepared_grant_id.is_none() {
            Some(capture_origin()?)
        } else {
            None
        };
        let exemption_grant_id =
            crate::capability_grant_store::exemption_grant::identity(&self.run_id, &server_call_id);
        let grant_id = if let Some(existing) = prepared_grant_id {
            existing
        } else if exemption.is_some() {
            exemption_grant_id.clone()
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
                        format!("failed to load command grants: {db_error}"),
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
                            "command execution requires an active one-shot exact grant",
                            false,
                            true,
                        ));
                    }
                }
            }
        };
        let prepare = || PrepareCapabilityCall {
            proposal: None,
            source: desk_diagnose_core::file_model_input::CallAuthority::Grant(grant_id.clone()),
            call_id: &server_call_id,
            turn_id: &self.turn_id,
            input_revision: session.input_revision,
            input_watermark: session.latest_input_seq,
            generation: 1,
            canonical_input_json: &canonical_input_json,
            call: call_authority.clone(),
            exemption,
            window_digest: None,
        };
        // The consumed grant names the call's authority source.
        let permission = if grant_id == exemption_grant_id {
            desk_diagnose_core::model_observability::PermissionOutcome::Exempt
        } else {
            desk_diagnose_core::model_observability::PermissionOutcome::Approved
        };
        let _prepared = desk_diagnose_core::future::boxed(|| async {
            store
                .prepare_outcome(prepare(), &self.provider_registry)
                .await
        })
        .await
        .map_err(|db_error| {
            error(
                AgentErrorKind::PermissionDenied,
                format!("command call authorization failed: {db_error}"),
                false,
                true,
            )
        })?;
        let _prepared = match _prepared {
            crate::capability_grant_store::CapabilityPreparation::Ready(work) => {
                self.observe_ready_as(call, &session, work.work_id, permission);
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
                TargetVersionGate::EdgeExec,
            )
        })
        .await?;
        let dispatch_id = match desk_diagnose_core::future::boxed(|| async {
            store
                .record_dispatch_intent_for_target(prepare(), self.selected_device_fence.as_ref())
                .await
        })
        .await
        .map_err(|db_error| {
            error(
                AgentErrorKind::PermissionDenied,
                format!("command dispatch authorization failed: {db_error}"),
                false,
                true,
            )
        })? {
            DispatchIntentResult::Recorded { dispatch_id, .. } => dispatch_id,
            DispatchIntentResult::SupersededBeforeIntent { .. } => {
                return Err(error(
                    AgentErrorKind::PermissionDenied,
                    "command call was superseded by newer user input",
                    false,
                    true,
                ));
            }
            DispatchIntentResult::RevokedBeforeIntent { .. } => {
                return Err(error(
                    AgentErrorKind::PermissionDenied,
                    "command grant was revoked before dispatch",
                    false,
                    true,
                ));
            }
        };
        let (origin, model_export) = match captured {
            Some(captured) => captured,
            None => capture_origin()?,
        };
        match desk_diagnose_core::future::boxed(|| async {
            store
                .claim_command_dispatch(
                    &dispatch_id,
                    now_unix_ms,
                    &self.target_connection_id,
                    &ctx.conversation_id,
                    &ctx.tool_call_id,
                    (confirmation.plan.timeout_ms, confirmation.plan.run_mode),
                    &confirmation.plan.snapshot_roots,
                    &origin,
                    model_export.as_ref(),
                )
                .await
        })
        .await
        .map_err(|db_error| {
            error(
                AgentErrorKind::Internal,
                format!("failed to claim command dispatch: {db_error}"),
                false,
                false,
            )
        })? {
            DispatchClaimResult::Claimed(_) => {}
            DispatchClaimResult::OutcomeUnknown { .. } => {
                let task = desk_diagnose_core::future::boxed(|| async {
                    crate::agent_exec_store::SignalAgentExecStore::new(self.db.clone())
                        .find(&server_call_id, &dispatch_id)
                        .await
                })
                .await?
                .ok_or_else(|| {
                    error(
                        AgentErrorKind::Internal,
                        "command recovery task is missing",
                        false,
                        false,
                    )
                })?;
                // A background command answers a re-entered call from its
                // task: the original task id while it is in flight, its result
                // once it settled. Only an expired dispatch is unknown.
                if crate::agent_exec_store::run_mode(&task).is_background() {
                    return desk_diagnose_core::future::boxed(|| self.background_reentry(task))
                        .await;
                }
                return Ok(ExecOutcome::Unknown(
                    desk_diagnose_core::session::ActionIdentity::new(
                        task.id,
                        server_call_id,
                        dispatch_id,
                        desk_diagnose_core::session::WorkKind::AgentExec,
                    ),
                ));
            }
        }

        let checked = desk_diagnose_core::future::boxed(|| async {
            store
                .validate_claimed_dispatch_for_target(
                    &dispatch_id,
                    prepare(),
                    self.selected_device_fence.as_ref(),
                )
                .await
        })
        .await
        .map_err(|_| {
            error(
                AgentErrorKind::PermissionDenied,
                "command authority changed before send",
                false,
                true,
            )
        });
        let result = match checked {
            Err(error) => Err(error),
            Ok(grant) => {
                desk_diagnose_core::future::boxed(|| async {
                    // Snapshots are best effort: without a backup namespace the
                    // device runs the command and reports the snapshot skipped.
                    let file_recovery = if confirmation.plan.snapshot_roots.is_empty() {
                        None
                    } else {
                        let registration =
                            desk_diagnose_core::future::boxed(|| self.file_recovery_registration())
                                .await
                                .inspect_err(|error| {
                                    log::warn!(
                                        "[agent-exec] command snapshot has no backup namespace: {}",
                                        error.message
                                    );
                                })
                                .ok();
                        let input = desk_diagnose_core::future::boxed(|| async {
                            let tx = crate::db::begin_write(
                                &self.db,
                                crate::entity::agent_snapshot_input::Entity,
                            )
                            .await?;
                            let input = desk_agent_data_store::snapshot_input::bind(
                                &tx,
                                desk_agent_data_store::snapshot_input::Dispatch {
                                    conversation: &self.run_id,
                                    actor: &self.actor_id,
                                    device: &self.target_device_id,
                                    lease: session.lease_token,
                                    registration: registration.as_ref(),
                                    roots: &confirmation.plan.snapshot_roots,
                                    generation: &dispatch_id,
                                },
                            )
                            .await?;
                            if !confirmation.plan.snapshot_roots.is_empty() {
                                desk_agent_data_store::agent_view_clock::bump_on(&tx, &self.run_id)
                                    .await?;
                            }
                            tx.commit().await?;
                            Ok::<_, sea_orm::DbErr>(input)
                        })
                        .await
                        .map_err(|_| {
                            error(
                                AgentErrorKind::PermissionDenied,
                                "command input closed before dispatch",
                                false,
                                true,
                            )
                        })?;
                        Some(crate::agent_exec::ExecFileRecovery {
                            conversation_id: self.run_id.clone(),
                            registration,
                            input,
                        })
                    };
                    desk_diagnose_core::future::boxed(|| async {
                        self.exec_tools
                            .execute_preapproved(
                                &session,
                                file_recovery,
                                validation_input,
                                &confirmation,
                                &canonical_input_json,
                                ctx,
                                ExecRequestId(server_call_id.clone()),
                                dispatch_id.clone(),
                                ApprovalId(grant_id),
                                grant.issued_by.clone().into(),
                                secret_release(&session, &grant.issued_by),
                            )
                            .await
                    })
                    .await
                })
                .await
            }
        };
        match result {
            Ok(ExecOutcome::Executed {
                output,
                event_id,
                data_envelope: _,
            }) => {
                let exec_store =
                    crate::agent_exec_store::SignalAgentExecStore::new(self.db.clone());
                let task = desk_diagnose_core::future::boxed(|| async {
                    exec_store.find(&server_call_id, &dispatch_id).await
                })
                .await?
                .ok_or_else(completion::invalid)?;
                let (durable_output, receipt) = desk_diagnose_core::future::boxed(|| async {
                    exec_store.command_result(&task).await
                })
                .await?
                .ok_or_else(completion::invalid)?;
                if durable_output.content != output.content
                    || durable_output.image_data_url != output.image_data_url
                {
                    return Err(completion::invalid());
                }
                let data_envelope = Some(receipt.envelope);
                let (_, result_digest_sha256) = tool_output_fingerprint(&output)?;
                desk_diagnose_core::future::boxed(|| async {
                    store
                        .record_dispatch_completion(
                            &CapabilityDispatchCompletion {
                                dispatch_id,
                                call_id: server_call_id,
                                generation: 1,
                                outcome: CapabilityDispatchOutcome::Succeeded,
                                result_digest_sha256,
                            },
                            now_unix_ms,
                        )
                        .await
                })
                .await
                .map_err(|db_error| {
                    error(
                        AgentErrorKind::Internal,
                        format!("failed to persist command completion: {db_error}"),
                        false,
                        false,
                    )
                })?;
                if crate::agent_exec_store::command_failed(&task) {
                    Ok(ExecOutcome::Failed {
                        output: durable_output,
                        event_id,
                        data_envelope,
                    })
                } else {
                    Ok(ExecOutcome::Executed {
                        output: durable_output,
                        event_id,
                        data_envelope,
                    })
                }
            }
            Ok(ExecOutcome::Rejected { reason }) => {
                desk_diagnose_core::future::boxed(|| async {
                    crate::agent_exec_store::SignalAgentExecStore::new(self.db.clone())
                        .mark_unsent(&dispatch_id)
                        .await
                })
                .await?;
                let digest = format!(
                    "{:x}",
                    Sha256::digest(
                        reason
                            .as_ref()
                            .map_or("command rejected", |reason| reason.as_str())
                            .as_bytes(),
                    )
                );
                desk_diagnose_core::future::boxed(|| async {
                    store
                        .record_dispatch_completion(
                            &CapabilityDispatchCompletion {
                                dispatch_id,
                                call_id: server_call_id,
                                generation: 1,
                                outcome: CapabilityDispatchOutcome::Failed,
                                result_digest_sha256: digest,
                            },
                            now_unix_ms,
                        )
                        .await
                })
                .await
                .map_err(|db_error| {
                    error(
                        AgentErrorKind::Internal,
                        format!("failed to persist command rejection: {db_error}"),
                        false,
                        false,
                    )
                })?;
                Ok(ExecOutcome::Rejected { reason })
            }
            Ok(ExecOutcome::Unknown(identity)) => {
                desk_diagnose_core::future::boxed(|| async {
                    store
                        .mark_dispatch_outcome_unknown(
                            &dispatch_id,
                            &server_call_id,
                            1,
                            now_unix_ms,
                        )
                        .await
                })
                .await
                .map_err(|db_error| {
                    error(
                        AgentErrorKind::Internal,
                        format!("failed to persist command unknown outcome: {db_error}"),
                        false,
                        false,
                    )
                })?;
                Ok(ExecOutcome::Unknown(identity))
            }
            Ok(other @ ExecOutcome::Dispatched(_)) => Ok(other),
            Ok(other) => Ok(other),
            Err(exec_error) => {
                desk_diagnose_core::future::boxed(|| async {
                    crate::agent_exec_store::SignalAgentExecStore::new(self.db.clone())
                        .mark_unsent(&dispatch_id)
                        .await
                })
                .await?;
                let digest = format!("{:x}", Sha256::digest(exec_error.message.as_bytes()));
                desk_diagnose_core::future::boxed(|| async {
                    store
                        .record_dispatch_completion(
                            &CapabilityDispatchCompletion {
                                dispatch_id,
                                call_id: server_call_id,
                                generation: 1,
                                outcome: CapabilityDispatchOutcome::Failed,
                                result_digest_sha256: digest,
                            },
                            now_unix_ms,
                        )
                        .await
                })
                .await
                .map_err(|db_error| {
                    error(
                        AgentErrorKind::Internal,
                        format!("failed to persist command failure: {db_error}"),
                        false,
                        false,
                    )
                })?;
                Err(exec_error)
            }
        }
    }
}
