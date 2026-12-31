use super::*;

impl SignalAiAgentTools {
    // Keep child execution state on the heap instead of embedding it in each caller.
    #[inline(never)]
    pub(super) fn authorize_and_execute_semantic_action<'a>(
        &'a self,
        call: &'a desk_diagnose_core::resolved_call::ResolvedCall,
        ctx: &'a ExecContext,
    ) -> std::pin::Pin<Box<impl std::future::Future<Output = Result<ExecOutcome, AgentError>> + 'a>>
    {
        Box::pin(self.authorize_and_execute_semantic_action_inner(call, ctx))
    }

    /// Both semantic text mutations and artifact dispatch must freeze the same
    /// trusted backup namespace before sending any native file mutation.
    pub(super) async fn prepare_file_recovery_registration(
        &self,
        plan: &SealedComputerActionPlan,
    ) -> Result<Option<desk_agent_protocol::authz::FileRecoveryRegistration>, AgentError> {
        if !plan.actions.iter().any(|step| {
            desk_diagnose_core::provider_preflight::text_file::uses_file_recovery(&step.action)
        }) {
            return Ok(None);
        }
        self.file_recovery_registration().await.map(Some)
    }

    #[expect(clippy::too_many_arguments)]
    pub(super) async fn stage_skill_bundle(
        &self,
        session: &desk_diagnose_core::session::PersistedAgentSession,
        audience: &str,
        plan: &SealedComputerActionPlan,
        skill_id: &str,
        version: u64,
        include_assets: bool,
        paths: &[String],
        bundle_sha256: &str,
    ) -> Result<(), AgentError> {
        use desk_agent_data_store::skill_store::SkillStoreError;
        use desk_signal_facade::service::staged_computer_payload::{
            StageBundleRequest, StagePayloadError, stage_bundle_authorized,
        };
        let scopes = desk_agent_data_store::skill_store::service::visible_scopes(
            &self.actor_id,
            desk_diagnose_core::skills::personal_visible(session),
        );
        let disabled = crate::agent_skills::disabled_bundled(&self.db).await;
        let bundle_bytes = desk_agent_data_store::skill_store::bundle::pack_approved_bundle_on(
            &self.db,
            &scopes,
            &disabled,
            &self.skill_assets,
            skill_id,
            version,
            include_assets,
            paths,
            bundle_sha256,
        )
        .await
        .map_err(|err| match err {
            SkillStoreError::NotFound => error(
                AgentErrorKind::PermissionDenied,
                "approved skill bundle version is no longer available",
                false,
                true,
            ),
            SkillStoreError::Conflict => error(
                AgentErrorKind::PermissionDenied,
                "approved skill bundle content changed before dispatch",
                false,
                true,
            ),
            _ => error(
                AgentErrorKind::Internal,
                "failed to pack skill bundle",
                false,
                false,
            ),
        })?;
        stage_bundle_authorized(
            &self.connections,
            StageBundleRequest {
                connection_id: &self.target_connection_id,
                actor_user_id: self.actor_id.parse().ok(),
                device_id: None,
                session_id: &self.run_id,
                audience,
                issuer: "signal",
                capability_id: desk_diagnose_core::ai_agent::SKILL_BUNDLE_MATERIALIZE_CAPABILITY_ID,
                work_id: &plan.work_id,
                action_request_id: &plan.action_request_id,
                execution_generation: &plan.execution_generation,
                payload_sha256: bundle_sha256,
                payload_bytes: &bundle_bytes,
            },
        )
        .await
        .map_err(|err| match err {
            StagePayloadError::Offline => error(
                AgentErrorKind::TargetOffline,
                "target host went offline while staging skill bundle",
                false,
                true,
            ),
            StagePayloadError::Timeout => error(
                AgentErrorKind::TransportError,
                "timed out waiting for edge to stage skill bundle",
                false,
                true,
            ),
            StagePayloadError::Capacity => error(
                AgentErrorKind::Internal,
                "staging queue is busy",
                true,
                true,
            ),
            StagePayloadError::InvalidRequest | StagePayloadError::Rejected => error(
                AgentErrorKind::PermissionDenied,
                "target host rejected staged skill bundle",
                false,
                true,
            ),
        })
    }

    /// Register this conversation's backup namespace on the target device for
    /// the owner who acts here.
    pub(super) async fn file_recovery_registration(
        &self,
    ) -> Result<desk_agent_protocol::authz::FileRecoveryRegistration, AgentError> {
        let actor = self.actor_id.parse::<i32>().map_err(|_| {
            error(
                AgentErrorKind::PermissionDenied,
                "Invalid backup owner",
                false,
                true,
            )
        })?;
        crate::file_recovery_scope_store::FileRecoveryScopeStore::new(self.db.clone())
            .prepare_dispatch(
                &self.connections,
                &self.target_connection_id,
                actor,
                None,
                &self.target_device_id,
                &self.run_id,
            )
            .await
            .map_err(|_| {
                error(
                    AgentErrorKind::Internal,
                    "Backup namespace registration failed; file was not changed",
                    false,
                    true,
                )
            })
    }

    pub(super) async fn authorize_and_execute_semantic_action_inner(
        &self,
        call: &desk_diagnose_core::resolved_call::ResolvedCall,
        ctx: &ExecContext,
    ) -> Result<ExecOutcome, AgentError> {
        #[cfg(test)]
        crate::stack_probe::observe(&self.run_id, "tool_execute");
        desk_diagnose_core::future::boxed(|| {
            ensure_target_version_if_connected(
                &self.connections,
                &self.target_connection_id,
                TargetVersionGate::ComputerUse,
            )
        })
        .await?;
        // A launch is approved through its own exact request. Without one, a
        // call-time approval session proposes it instead of failing the call.
        if call.name == desk_agent_protocol::tool_names::APP_LAUNCH {
            let session =
                desk_diagnose_core::future::boxed(|| async { self.authoritative_session().await })
                    .await?;
            if desk_diagnose_core::capability_grant::on_no_grant(session.trigger_origin, false)
                != desk_diagnose_core::capability_grant::NoGrant::Unavailable
                && desk_diagnose_core::application_launch::find_approved_binding(
                    &session,
                    &self.target_device_id,
                    call,
                    self.readiness_revision,
                )?
                .is_none()
            {
                return Ok(ExecOutcome::GrantRequired {
                    input_mismatch: false,
                });
            }
        }
        if call.name == desk_diagnose_core::tool_names::SKILL_MATERIALIZE_BUNDLE {
            let _ =
                desk_diagnose_core::skill_materialize::SkillMaterializeArgs::parse_from_call(call)?;
            let session =
                desk_diagnose_core::future::boxed(|| async { self.authoritative_session().await })
                    .await?;
            let now_unix_ms =
                u64::try_from(jiff::Timestamp::now().as_millisecond()).map_err(|_| {
                    error(
                        AgentErrorKind::Internal,
                        "system clock predates the Unix epoch",
                        false,
                        false,
                    )
                })?;
            if desk_diagnose_core::capability_grant::on_no_grant(session.trigger_origin, false)
                != desk_diagnose_core::capability_grant::NoGrant::Unavailable
                && let Ok(target) = desk_diagnose_core::file_scope::select_device_directory(
                    &session,
                    &self.target_device_id,
                    call,
                    now_unix_ms,
                )
            {
                let scope = desk_diagnose_core::capability_grant::fresh_object_resource_scope(
                    std::slice::from_ref(&target),
                );
                if desk_diagnose_core::skill_materialize::approved_confirmation_on_device(
                    &session,
                    &self.target_device_id,
                    call,
                    &scope,
                )
                .is_err()
                {
                    return Ok(ExecOutcome::GrantRequired {
                        input_mismatch: false,
                    });
                }
            }
        }
        let execution =
            desk_diagnose_core::future::boxed(|| self.prepare_semantic_action(call, ctx)).await?;
        execution.await
    }

    pub(super) async fn prepare_semantic_bindings(
        &self,
        call: &ToolCall,
        now_unix_ms: u64,
    ) -> Result<Box<SemanticBindings>, AgentError> {
        let mut preflight_ms: u64 = 0;
        let shared_launch = desk_diagnose_core::future::phase(|| async {
            let shared_launch = if call.name == desk_agent_protocol::tool_names::APP_LAUNCH {
                Some(
                    desk_diagnose_core::application_launch::approved_binding_on_device(
                        &desk_diagnose_core::future::boxed(|| async {
                            self.authoritative_session().await
                        })
                        .await?,
                        &self.target_device_id,
                        call,
                        self.readiness_revision,
                    )
                    .inspect_err(|error| {
                        self.observed(call).input_error(error);
                    })?,
                )
            } else {
                None
            };
            Ok::<_, AgentError>(shared_launch.map(Box::new))
        })
        .await?;
        let shared_iwork = desk_diagnose_core::future::phase(|| async {
            let shared_iwork =
                if desk_diagnose_core::provider_preflight::IworkCallPreflight::supports(&call.name)
                {
                    desk_diagnose_core::future::boxed(|| async {
                        self.validate_original_objects().await
                    })
                    .await?;
                    let current =
                        crate::computer_use_readiness::global_computer_use_readiness_cache()
                            .get_fresh(&self.target_connection_id, jiff::Timestamp::now())
                            .filter(|record| record.readiness.revision == self.readiness_revision)
                            .ok_or_else(desk_diagnose_core::directory_tools::unavailable)?;
                    Some(
                        desk_diagnose_core::provider_preflight::IworkCallPreflight::from_device_session(
                            &self.provider_registry,
                            ProductSurface::OssPersonalOwner,
                            call,
                            self.object_binding()?.original,
                            &desk_diagnose_core::future::boxed(|| async {
                                self.authoritative_session().await
                            })
                            .await?,
                            &self.target_device_id,
                            &current.readiness.interactive_session_incarnation,
                            now_unix_ms,
                        )
                        .inspect_err(|error| {
                            self.observed(call).input_error(error);
                        })?,
                    )
                } else {
                    None
                };
            Ok::<_, AgentError>(shared_iwork.map(Box::new))
        })
        .await?;
        let shared_text = desk_diagnose_core::future::phase(|| async {
        let shared_text =
            if desk_diagnose_core::provider_preflight::text_file::TextMutationPreflight::supports(
                &call.name,
            ) {
                Some(desk_diagnose_core::provider_preflight::text_file::TextMutationPreflight::from_device_session(&desk_diagnose_core::future::boxed(|| async { self.authoritative_session().await }).await?, &self.target_device_id, ProductSurface::OssPersonalOwner, call, now_unix_ms).inspect_err(|error| { self.observed(call).input_error(error); })?)
            } else if call.name == desk_agent_protocol::tool_names::FILE_RESTORE_CHANGES {
                Some(
                    desk_diagnose_core::future::boxed(|| self.restore_changes_preflight(call, now_unix_ms))
                        .await
                        .inspect_err(|error| {
                            self.observed(call).input_error(error);
                        })?,
                )
            } else {
                None
            };
        Ok::<_, AgentError>(shared_text.map(Box::new))
        }).await?;
        let shared_skill_materialize = desk_diagnose_core::future::phase(|| async {
            let shared_skill_materialize = if call.name
                == desk_diagnose_core::tool_names::SKILL_MATERIALIZE_BUNDLE
            {
                let session = desk_diagnose_core::future::boxed(|| async {
                    self.authoritative_session().await
                })
                .await?;
                Some(
                    desk_diagnose_core::skill_materialize::SkillMaterializePreflight::from_device_session(
                        &self.provider_registry,
                        ProductSurface::OssPersonalOwner,
                        &session,
                        &self.target_device_id,
                        call,
                        now_unix_ms,
                    )
                    .inspect_err(|error| {
                        self.observed(call).input_error(error);
                    })?,
                )
            } else {
                None
            };
            Ok::<_, AgentError>(shared_skill_materialize.map(Box::new))
        })
        .await?;
        let (shared_ui, ui_ms) = desk_diagnose_core::future::phase(|| async {
            let sync_start = std::time::Instant::now();
            let shared_ui = if call.name == desk_agent_protocol::tool_names::DESKTOP_RUN_UI_ACTIONS
            {
                Some(
                    desk_diagnose_core::provider_preflight::UiCallPreflight::build(
                        &self.provider_registry,
                        ProductSurface::OssPersonalOwner,
                        call,
                        now_unix_ms,
                    )
                    .inspect_err(|error| {
                        self.observed(call).input_error(error);
                    })?,
                )
            } else {
                None
            };
            let elapsed = u64::try_from(sync_start.elapsed().as_millis()).unwrap_or(u64::MAX);
            Ok::<_, AgentError>((shared_ui.map(Box::new), elapsed))
        })
        .await?;
        preflight_ms = preflight_ms.saturating_add(ui_ms);
        let (shared_background, bg_ms) = desk_diagnose_core::future::phase(|| async {
            let sync_start = std::time::Instant::now();
            let shared_background =
                if call.name == desk_agent_protocol::tool_names::DESKTOP_SEND_BACKGROUND_INPUT {
                    Some(
                    desk_diagnose_core::provider_preflight::BackgroundInputCallPreflight::build(
                        &self.provider_registry,
                        ProductSurface::OssPersonalOwner,
                        call,
                        now_unix_ms,
                    )
                    .inspect_err(|error| {
                        self.observed(call).input_error(error);
                    })?,
                )
                } else {
                    None
                };
            let elapsed = u64::try_from(sync_start.elapsed().as_millis()).unwrap_or(u64::MAX);
            Ok::<_, AgentError>((shared_background.map(Box::new), elapsed))
        })
        .await?;
        preflight_ms = preflight_ms.saturating_add(bg_ms);
        let shared_output = desk_diagnose_core::future::phase(|| async {
            let shared_output =
                if call.name == desk_agent_protocol::tool_names::DESKTOP_SEND_OUTPUT_INPUT {
                    Some(
                desk_diagnose_core::provider_preflight::WaylandOutputInputPreflight::from_history(
                    &self.provider_registry,
                    ProductSurface::OssPersonalOwner,
                    call,
                    &desk_diagnose_core::future::boxed(|| async {
                        self.authoritative_session().await
                    })
                    .await?
                    .conversation,
                    now_unix_ms,
                )
                .inspect_err(|error| {
                    self.observed(call).input_error(error);
                })?,
            )
                } else {
                    None
                };
            Ok::<_, AgentError>(shared_output.map(Box::new))
        })
        .await?;
        let shared_raw_input = desk_diagnose_core::future::phase(|| async {
            let shared_raw_input =
                if call.name == desk_agent_protocol::tool_names::DESKTOP_SEND_RAW_INPUT {
                    let current_readiness =
                        crate::computer_use_readiness::global_computer_use_readiness_cache()
                            .get_fresh(&self.target_connection_id, jiff::Timestamp::now())
                            .filter(|record| record.readiness.revision == self.readiness_revision)
                            .ok_or_else(desk_diagnose_core::directory_tools::unavailable)?;
                    let session = desk_diagnose_core::future::boxed(|| async {
                        self.authoritative_session().await
                    })
                    .await?;
                    Some(
                    desk_diagnose_core::provider_preflight::RawInputCallPreflight::from_history(
                        &self.provider_registry,
                        ProductSurface::OssPersonalOwner,
                        call,
                        &session.conversation,
                        &current_readiness.readiness.os,
                        now_unix_ms,
                    )
                    .inspect_err(|error| {
                        self.observed(call).input_error(error);
                    })?,
                )
                } else {
                    None
                };
            Ok::<_, AgentError>(shared_raw_input.map(Box::new))
        })
        .await?;
        Ok(Box::new(SemanticBindings {
            launch: shared_launch,
            iwork: shared_iwork,
            text: shared_text,
            skill_materialize: shared_skill_materialize,
            ui: shared_ui,
            background: shared_background,
            output: shared_output,
            raw_input: shared_raw_input,
            preflight_ms,
        }))
    }

    /// `restore_changes` against the authoritative session and the
    /// target device's current command policy (a policy that is unavailable or
    /// disallows commands leaves working-directory roots unrestorable).
    pub(super) async fn restore_changes_preflight(
        &self,
        call: &ToolCall,
        now_unix_ms: u64,
    ) -> Result<desk_diagnose_core::provider_preflight::text_file::TextMutationPreflight, AgentError>
    {
        let session = Box::new(
            desk_diagnose_core::future::boxed(|| async { self.authoritative_session().await })
                .await?,
        );
        let commands_enabled = desk_diagnose_core::future::boxed(|| async {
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
        .await
        .is_ok_and(|policy| policy.commands_enabled);
        desk_diagnose_core::provider_preflight::text_file::TextMutationPreflight::restore_dispatch(
            &session,
            &self.target_device_id,
            ProductSurface::OssPersonalOwner,
            call,
            commands_enabled,
            now_unix_ms,
        )
    }

    pub(super) async fn prepare_semantic_action<'a>(
        &'a self,
        call: &'a desk_diagnose_core::resolved_call::ResolvedCall,
        ctx: &'a ExecContext,
    ) -> Result<PreparedAction<'a>, AgentError> {
        #[derive(serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        struct SpreadsheetActionArgs {
            target: ObjectRef,
            action: SpreadsheetLivePatchAction,
        }
        #[derive(serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        struct DocumentActionArgs {
            target: ObjectRef,
            text: String,
        }
        #[derive(serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        struct PresentationActionArgs {
            target: ObjectRef,
            action: PresentationLivePatchAction,
        }
        #[derive(serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        struct SpreadsheetBatchActionArgs {
            target: ObjectRef,
            output: BatchDocumentOutput,
            action: SpreadsheetLivePatchAction,
        }
        #[derive(serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        struct DocumentBatchActionArgs {
            target: ObjectRef,
            output: BatchDocumentOutput,
            text: String,
        }
        #[derive(serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        struct PresentationBatchActionArgs {
            target: ObjectRef,
            output: BatchDocumentOutput,
            action: PresentationLivePatchAction,
        }

        let decode = |decode_error| {
            error(
                AgentErrorKind::InvalidInput,
                format!("invalid bounded semantic action input: {decode_error}"),
                false,
                true,
            )
        };
        let now_unix_ms = u64::try_from(jiff::Timestamp::now().as_millisecond()).map_err(|_| {
            error(
                AgentErrorKind::Internal,
                "system clock predates the Unix epoch",
                false,
                false,
            )
        })?;
        let shared =
            desk_diagnose_core::future::phase(|| self.prepare_semantic_bindings(call, now_unix_ms))
                .await?;
        let shared_launch = &shared.launch;
        let shared_iwork = &shared.iwork;
        let shared_text = &shared.text;
        let shared_skill_materialize = &shared.skill_materialize;
        let shared_ui = &shared.ui;
        let shared_background = &shared.background;
        let shared_output = &shared.output;
        let shared_raw_input = &shared.raw_input;
        let (
            target_ref,
            authority_refs,
            computer_action,
            required_capability,
            adapter_kind,
            action_name,
        ) = *match call.name.as_str() {
            "app_launch" => {
                desk_diagnose_core::future::boxed(|| async {
                    Ok::<_, AgentError>(Box::new({
                        let binding = shared_launch.as_ref().expect("launch preflight");
                        let target = binding.target().expect("approved launch target").clone();
                        (
                            target.clone(),
                            vec![target],
                            ComputerActionKind::LaunchApplication((**binding).clone()),
                            desk_agent_protocol::Capability::AppLaunchConfirmed,
                            ComputerUseAdapterKind::NativeApplication,
                            "application launch",
                        )
                    }))
                })
                .await?
            }
            desk_agent_protocol::tool_names::FILE_UPDATE_TEXT
            | desk_agent_protocol::tool_names::FILE_DELETE_TEXT
            | desk_agent_protocol::tool_names::FILE_RESTORE_CHANGES => {
                desk_diagnose_core::future::boxed(|| async {
                    Ok::<_, AgentError>(Box::new({
                        let input = shared_text.as_ref().expect("text mutation preflight");
                        // A restore targets its directory; the file names are
                        // part of the frozen action.
                        let (resources, action_name) = match input.action() {
                            FilePatchAction::UpdateText { directory, .. }
                            | FilePatchAction::DeleteText { directory, .. } => (
                                vec![directory.clone(), input.target().clone()],
                                "recoverable text file change",
                            ),
                            FilePatchAction::RestoreChanges { entries, .. } => (
                                entries
                                    .iter()
                                    .flat_map(|entry| {
                                        std::iter::once(entry.target.clone()).chain(
                                            entry.overwrite.iter().map(|read| read.file.clone()),
                                        )
                                    })
                                    .collect(),
                                "file change restore",
                            ),
                            _ => unreachable!(),
                        };
                        (
                            input.target().clone(),
                            resources,
                            ComputerActionKind::File(input.action().clone()),
                            input.required_capability(),
                            ComputerUseAdapterKind::FileSystem,
                            action_name,
                        )
                    }))
                })
                .await?
            }
            desk_diagnose_core::tool_names::SKILL_MATERIALIZE_BUNDLE => {
                desk_diagnose_core::future::boxed(|| async {
                    Ok::<_, AgentError>(Box::new({
                        let input = shared_skill_materialize
                            .as_ref()
                            .expect("skill materialize preflight");
                        (
                            input.target().clone(),
                            vec![input.target().clone()],
                            input.action().clone(),
                            input.required_capability(),
                            ComputerUseAdapterKind::FileSystem,
                            "materialize skill bundle",
                        )
                    }))
                })
                .await?
            }
            desk_agent_protocol::tool_names::DESKTOP_RUN_UI_ACTIONS => {
                desk_diagnose_core::future::boxed(|| async {
                    Ok::<_, AgentError>(Box::new({
                        let (target, action) =
                            desk_diagnose_core::provider_preflight::ui_action_from_call(call)?;
                        let action_name = match &action {
                            UiSemanticAction::Invoke => "invoke",
                            UiSemanticAction::Select => "select",
                            UiSemanticAction::Focus => "focus",
                            UiSemanticAction::SetValue { .. } => "set value",
                            UiSemanticAction::SetRangeValue { .. } => "set range value",
                            UiSemanticAction::SetExpanded { desired: true } => "expand",
                            UiSemanticAction::SetExpanded { desired: false } => "collapse",
                            UiSemanticAction::Toggle { .. } => "toggle",
                            UiSemanticAction::Scroll { .. } => "scroll",
                        };
                        let current =
                            crate::computer_use_readiness::global_computer_use_readiness_cache()
                                .get_fresh(&self.target_connection_id, jiff::Timestamp::now())
                                .filter(|record| {
                                    record.readiness.revision == self.readiness_revision
                                })
                                .ok_or_else(|| {
                                    desk_diagnose_core::directory_tools::unavailable()
                                })?;
                        let ui_adapter = current
                            .readiness
                            .capabilities
                            .iter()
                            .find(|entry| {
                                entry.capability
                                    == desk_agent_protocol::Capability::DesktopRunUiActionsConfirmed
                                    && entry.supported
                                    && entry.ready
                            })
                            .ok_or_else(desk_diagnose_core::directory_tools::unavailable)?;
                        if !desk_diagnose_core::ai_agent::valid_ui_adapter(&ui_adapter.adapter) {
                            return Err(desk_diagnose_core::directory_tools::unavailable());
                        }
                        let ui_adapter_kind = ui_adapter.adapter.kind;
                        (
                            target.clone(),
                            vec![target],
                            shared_ui.as_ref().expect("UI preflight").computer_action(),
                            desk_agent_protocol::Capability::DesktopRunUiActionsConfirmed,
                            ui_adapter_kind,
                            action_name,
                        )
                    }))
                })
                .await?
            }
            desk_agent_protocol::tool_names::DESKTOP_SEND_BACKGROUND_INPUT => {
                desk_diagnose_core::future::boxed(|| async {
                    Ok::<_, AgentError>(Box::new({
                        let input = shared_background
                            .as_ref()
                            .expect("background input preflight");
                        (
                            input.target().clone(),
                            vec![input.target().clone()],
                            input.computer_action(),
                            input.required_capability(),
                            ComputerUseAdapterKind::MacosBackgroundInput,
                            "background input dispatch",
                        )
                    }))
                })
                .await?
            }
            desk_agent_protocol::tool_names::DESKTOP_SEND_OUTPUT_INPUT => {
                desk_diagnose_core::future::boxed(|| async {
                    Ok::<_, AgentError>(Box::new({
                        let input = shared_output.as_ref().expect("output input preflight");
                        (
                            input.target().clone(),
                            vec![input.target().clone()],
                            ComputerActionKind::WaylandOutputInput(input.action().clone()),
                            input.required_capability(),
                            ComputerUseAdapterKind::LinuxWaylandOutput,
                            "whole-output input",
                        )
                    }))
                })
                .await?
            }
            desk_agent_protocol::tool_names::DESKTOP_SEND_RAW_INPUT => {
                desk_diagnose_core::future::checked_boxed(|| async {
                    Ok::<_, AgentError>(Box::new({
                        let input = shared_raw_input.as_ref().expect("raw-input preflight");
                        let current =
                            crate::computer_use_readiness::global_computer_use_readiness_cache()
                                .get_fresh(&self.target_connection_id, jiff::Timestamp::now())
                                .filter(|record| {
                                    record.readiness.revision == self.readiness_revision
                                })
                                .ok_or_else(desk_diagnose_core::directory_tools::unavailable)?;
                        let raw_adapter = current
                            .readiness
                            .capabilities
                            .iter()
                            .find(|entry| {
                                entry.capability
                                    == desk_agent_protocol::Capability::DesktopSendRawInputConfirmed
                                    && entry.supported
                                    && entry.ready
                            })
                            .ok_or_else(desk_diagnose_core::directory_tools::unavailable)?;
                        if !desk_diagnose_core::ai_agent::valid_raw_input_adapter_for_platform(
                            &current.readiness.os,
                            &raw_adapter.adapter,
                        ) {
                            return Err(desk_diagnose_core::directory_tools::unavailable());
                        }
                        if current.readiness.os == "macos"
                            && input.action().observation_id.is_none()
                        {
                            return Err(desk_diagnose_core::directory_tools::unavailable());
                        }
                        (
                            input.target().clone(),
                            vec![input.target().clone()],
                            ComputerActionKind::RawInput(input.action().clone()),
                            input.required_capability(),
                            raw_adapter.adapter.kind,
                            "single raw-input fallback",
                        )
                    }))
                })
                .await?
            }
            "spreadsheet_update_live" => desk_diagnose_core::future::boxed(|| async {
                Ok::<_, AgentError>(Box::new({
                    let args: SpreadsheetActionArgs =
                        serde_json::from_str(&call.arguments_json).map_err(decode)?;
                    if shared_iwork.as_ref().map(|preflight| preflight.target())
                        != Some(&args.target)
                    {
                        return Err(error(
                            AgentErrorKind::PermissionDenied,
                            "spreadsheet patch requires the exact current Numbers cell reference",
                            false,
                            true,
                        ));
                    }
                    (
                        args.target.clone(),
                        vec![args.target],
                        ComputerActionKind::SpreadsheetLive(args.action),
                        desk_agent_protocol::Capability::SpreadsheetUpdateLiveConfirmed,
                        ComputerUseAdapterKind::IworkNumbers,
                        "spreadsheet cell patch",
                    )
                }))
            })
            .await?,
            "document_replace_live_body" => desk_diagnose_core::future::boxed(|| async {
                Ok::<_, AgentError>(Box::new({
                    let args: DocumentActionArgs =
                        serde_json::from_str(&call.arguments_json).map_err(decode)?;
                    if shared_iwork.as_ref().map(|preflight| preflight.target())
                        != Some(&args.target)
                    {
                        return Err(error(
                            AgentErrorKind::PermissionDenied,
                            "document patch requires the exact current Pages document reference",
                            false,
                            true,
                        ));
                    }
                    (
                        args.target.clone(),
                        vec![args.target],
                        ComputerActionKind::DocumentLive(
                            DocumentLivePatchAction::ReplaceBodyText { text: args.text },
                        ),
                        desk_agent_protocol::Capability::DocumentReplaceLiveBodyConfirmed,
                        ComputerUseAdapterKind::IworkPages,
                        "document body replacement",
                    )
                }))
            })
            .await?,
            "presentation_update_live" => desk_diagnose_core::future::boxed(|| async {
                Ok::<_, AgentError>(Box::new({
                    let args: PresentationActionArgs =
                        serde_json::from_str(&call.arguments_json).map_err(decode)?;
                    if shared_iwork.as_ref().map(|preflight| preflight.target())
                        != Some(&args.target)
                    {
                        return Err(error(
                            AgentErrorKind::PermissionDenied,
                            "presentation patch requires the exact current Keynote slide reference",
                            false,
                            true,
                        ));
                    }
                    (
                        args.target.clone(),
                        vec![args.target],
                        ComputerActionKind::PresentationLive(args.action),
                        desk_agent_protocol::Capability::PresentationUpdateLiveConfirmed,
                        ComputerUseAdapterKind::IworkKeynote,
                        "presentation slide patch",
                    )
                }))
            })
            .await?,
            "spreadsheet_update_copy" => {
                desk_diagnose_core::future::boxed(|| async {
                    Ok::<_, AgentError>(Box::new({
                        let args: SpreadsheetBatchActionArgs =
                            serde_json::from_str(&call.arguments_json).map_err(decode)?;
                        let authority_refs =
                            vec![args.target.clone(), args.output.destination_parent.clone()];
                        (
                            args.target,
                            authority_refs,
                            ComputerActionKind::SpreadsheetCopy(SpreadsheetCopyPatchAction {
                                output: args.output,
                                action: args.action,
                            }),
                            desk_agent_protocol::Capability::SpreadsheetUpdateLiveConfirmed,
                            if call.name == "spreadsheet_update_copy" {
                                ComputerUseAdapterKind::OfficeExcel
                            } else {
                                ComputerUseAdapterKind::IworkNumbers
                            },
                            "selected spreadsheet copy patch",
                        )
                    }))
                })
                .await?
            }
            "document_replace_copy_body" => {
                desk_diagnose_core::future::boxed(|| async {
                    Ok::<_, AgentError>(Box::new({
                        let args: DocumentBatchActionArgs =
                            serde_json::from_str(&call.arguments_json).map_err(decode)?;
                        let authority_refs =
                            vec![args.target.clone(), args.output.destination_parent.clone()];
                        (
                            args.target,
                            authority_refs,
                            ComputerActionKind::DocumentCopy(DocumentCopyPatchAction {
                                output: args.output,
                                action: DocumentLivePatchAction::ReplaceBodyText {
                                    text: args.text,
                                },
                            }),
                            desk_agent_protocol::Capability::DocumentReplaceLiveBodyConfirmed,
                            if call.name == "document_replace_copy_body" {
                                ComputerUseAdapterKind::OfficeWord
                            } else {
                                ComputerUseAdapterKind::IworkPages
                            },
                            "selected document copy body replacement",
                        )
                    }))
                })
                .await?
            }
            "presentation_update_copy" => {
                desk_diagnose_core::future::boxed(|| async {
                    Ok::<_, AgentError>(Box::new({
                        let args: PresentationBatchActionArgs =
                            serde_json::from_str(&call.arguments_json).map_err(decode)?;
                        let authority_refs =
                            vec![args.target.clone(), args.output.destination_parent.clone()];
                        (
                            args.target,
                            authority_refs,
                            ComputerActionKind::PresentationCopy(PresentationCopyPatchAction {
                                output: args.output,
                                action: args.action,
                            }),
                            desk_agent_protocol::Capability::PresentationUpdateLiveConfirmed,
                            if call.name == "presentation_update_copy" {
                                ComputerUseAdapterKind::OfficePowerPoint
                            } else {
                                ComputerUseAdapterKind::IworkKeynote
                            },
                            "selected presentation copy patch",
                        )
                    }))
                })
                .await?
            }
            _ => {
                return Err(error(
                    AgentErrorKind::UnsupportedCapability,
                    "bounded semantic action Provider is not registered",
                    false,
                    true,
                ));
            }
        };
        let target_kind = if adapter_kind == ComputerUseAdapterKind::OfficeWord {
            Some(ObjectKind::Document)
        } else if adapter_kind == ComputerUseAdapterKind::OfficeExcel {
            Some(ObjectKind::Range)
        } else {
            semantic_action_target_kind(&computer_action)
        };
        if target_kind != Some(target_ref.object_kind) {
            return Err(error(
                AgentErrorKind::InvalidInput,
                "semantic action target kind does not match the selected Provider",
                false,
                true,
            ));
        }
        if shared_iwork.as_ref().is_some_and(|preflight| {
            preflight.target() != &target_ref
                || preflight.action() != &computer_action
                || preflight.required_capability() != required_capability
                || preflight.adapter_kind() != adapter_kind
        }) {
            return Err(error(
                AgentErrorKind::PermissionDenied,
                "iWork action no longer matches the original selected object",
                false,
                true,
            ));
        }

        let capability = self
            .provider_registry
            .capability_for_tool(&call.name)
            .filter(|capability| capability.required_capability == required_capability)
            .ok_or_else(|| {
                error(
                    AgentErrorKind::UnsupportedCapability,
                    "bounded semantic action Provider is not registered",
                    false,
                    true,
                )
            })?;
        let provider = self
            .provider_registry
            .provider_for_capability(&capability.wire.capability_id)
            .expect("registered semantic UI action capability has a Provider");
        desk_diagnose_core::future::boxed(|| async {
            self.verify_current_readiness(capability).await
        })
        .await?;
        Ok(Box::pin(async move {
            let shared_launch = &shared.launch;
            let shared_iwork = &shared.iwork;
            let shared_text = &shared.text;
            let shared_skill_materialize = &shared.skill_materialize;
            let shared_ui = &shared.ui;
            let shared_background = &shared.background;
            let shared_output = &shared.output;
            let shared_raw_input = &shared.raw_input;

            let session = Box::new(
                desk_diagnose_core::future::boxed(|| async { self.authoritative_session().await })
                    .await?,
            );

            let frozen = crate::capability_grant_store::computer_binding::FrozenAction::capture(
                &self.provider_registry,
                &session,
                &self.target_device_id,
                call,
            )?;
            let turn_scope = desk_diagnose_core::action_turn_fence::AgentTurnFence::computer_action_scope_for_session(
            ctx.agent_turn_fence.as_ref(), &session,
        )?;
            let (canonical_input_json, canonical_input_digest_sha256) =
                Self::canonical_call_input(call)?;
            let resource_scope = shared_launch.as_ref().map_or_else(
                || {
                    shared_iwork.as_ref().map_or_else(
                        || fresh_object_resource_scope(&authority_refs),
                        |preflight| preflight.resource_scope().to_vec(),
                    )
                },
                |binding| binding.resource_scope(),
            );
            let operation_scope = if shared_launch.is_some() {
                vec![desk_agent_protocol::tool_names::APP_LAUNCH.to_string()]
            } else if let Some(preflight) = shared_iwork.as_ref() {
                preflight.operation_scope().to_vec()
            } else {
                vec!["use_selected_object".to_string()]
            };
            let risk_tier = Self::capability_risk(capability, call)?;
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
            let call_authority = if let Some(preflight) = &shared_ui {
                preflight.grant_call(&subject)?
            } else if let Some(preflight) = &shared_background {
                preflight.grant_call(&subject)?
            } else if let Some(preflight) = &shared_output {
                preflight.grant_call(&subject)?
            } else if let Some(preflight) = &shared_text {
                preflight.grant_call(&subject)?
            } else if let Some(preflight) = &shared_skill_materialize {
                preflight.grant_call(&subject)?
            } else if let Some(preflight) = &shared_iwork {
                preflight.grant_call(&subject)?
            } else {
                CapabilityGrantCall {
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
                    export_destinations: &[],
                    envelope_ids: &[],
                    canonical_input_digest_sha256: &canonical_input_digest_sha256,
                    byte_count: canonical_input_json.len() as u64,
                    item_count: 1,
                    policy_revision: self.policy_revision,
                    readiness_revision: self.readiness_revision,
                    now_unix_ms,
                }
            };
            let required_grant_id = shared_skill_materialize
                .as_deref()
                .map(|preflight| preflight.required_grant_id());
            let store = SignalCapabilityGrantStore::new(self.db.clone());
            let grant_id = if let Some(existing) = desk_diagnose_core::future::boxed(|| async {
                store.prepared_grant_id(&server_call_id).await
            })
            .await
            .map_err(|db_error| {
                error(
                    AgentErrorKind::Internal,
                    format!("failed to load prepared semantic UI authority: {db_error}"),
                    false,
                    false,
                )
            })? {
                if required_grant_id.is_some_and(|expected| existing != expected) {
                    return Err(error(
                        AgentErrorKind::PermissionDenied,
                        "prepared skill materialization grant does not match the approved confirmation",
                        false,
                        true,
                    ));
                }
                existing
            } else if required_grant_id.is_none()
                && session.trigger_origin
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
                            .filter_live_ai_parents(
                                &self.run_id,
                                grants,
                                call_authority.now_unix_ms,
                            )
                            .await
                    })
                    .await
                    .map_err(|db_error| {
                        error(
                            AgentErrorKind::Internal,
                            format!("failed to load semantic UI grants: {db_error}"),
                            false,
                            false,
                        )
                    })?;
                    match desk_diagnose_core::capability_grant::select_grant_with_required_id(
                        &grants,
                        &call_authority,
                        session.trigger_origin,
                        required_grant_id,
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
                                "semantic UI action requires an active approved application scope matching the target and action",
                                false,
                                true,
                            ));
                        }
                    }
                }
            };
            let prepare = || PrepareCapabilityCall {
                proposal: Some(frozen.proposal().clone()),
                source: desk_diagnose_core::file_model_input::CallAuthority::Grant(
                    grant_id.clone(),
                ),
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
                    format!("semantic UI call authorization failed: {db_error}"),
                    false,
                    true,
                )
            })?;
            let prepared = match prepared {
                crate::capability_grant_store::CapabilityPreparation::Ready(work) => {
                    self.observe_ready_with_preflight(
                        call,
                        &session,
                        work.work_id,
                        Some(shared.preflight_ms),
                    );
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
            if matches!(
                call.name.as_str(),
                desk_agent_protocol::tool_names::DESKTOP_RUN_UI_ACTIONS
                    | desk_agent_protocol::tool_names::DESKTOP_SEND_BACKGROUND_INPUT
            ) && !desk_diagnose_core::future::boxed(|| async {
                store
                    .prepared_has_dispatch_intent(&server_call_id, prepared.work_id)
                    .await
            })
            .await
            .map_err(|_| {
                error(
                    AgentErrorKind::SessionUnavailable,
                    "unable to determine the original UI dispatch state",
                    false,
                    false,
                )
            })? {
                let review = desk_diagnose_core::future::boxed(|| async {
                    crate::agent_approval_concrete::review_prepared_call(
                        &self.db,
                        &self.provider_registry,
                        &crate::agent_approval_concrete::ConcreteSubject {
                            work_id: prepared.work_id,
                            server_call_id: &server_call_id,
                            turn_id: &self.turn_id,
                            conversation_id: &self.run_id,
                            actor_id: &self.actor_id,
                            device_id: &self.target_device_id,
                            canonical_input_json: &canonical_input_json,
                            call,
                        },
                    )
                    .await
                })
                .await
                .unwrap_or_else(|error| {
                    log::warn!(
                        "[approval] concrete UI review preparation failed for work {}: {error}",
                        prepared.work_id,
                    );
                    crate::agent_approval_concrete::ConcreteReviewResult::Unavailable
                });
                let closure = match &review {
                    crate::agent_approval_concrete::ConcreteReviewResult::NotRequired
                    | crate::agent_approval_concrete::ConcreteReviewResult::Approved => None,
                    crate::agent_approval_concrete::ConcreteReviewResult::Limited => {
                        Some("ai_review_limited")
                    }
                    crate::agent_approval_concrete::ConcreteReviewResult::Denied(_) => {
                        Some("ai_review_denied")
                    }
                    crate::agent_approval_concrete::ConcreteReviewResult::Unavailable => {
                        Some("ai_review_unavailable")
                    }
                };
                if let Some(resolution) = closure {
                    let review_now_unix_ms = u64::try_from(jiff::Timestamp::now().as_millisecond())
                        .map_err(|_| {
                            error(
                                AgentErrorKind::SessionUnavailable,
                                "unable to date the completed UI review",
                                false,
                                false,
                            )
                        })?;
                    desk_diagnose_core::future::boxed(|| async {
                        store
                            .close_prepared_after_review(
                                &server_call_id,
                                prepared.work_id,
                                review_now_unix_ms,
                                resolution,
                            )
                            .await
                    })
                    .await
                    .map_err(|_| {
                        error(
                            AgentErrorKind::SessionUnavailable,
                            "concrete UI review could not prove the action was unstarted",
                            false,
                            false,
                        )
                    })?;
                    return Ok(match review {
                        crate::agent_approval_concrete::ConcreteReviewResult::Limited => {
                            ExecOutcome::Rejected {
                                reason: Some(desk_diagnose_core::seam::ExecReason::Server(
                                    desk_diagnose_core::approval_review::denial::LIMIT_REASON,
                                )),
                            }
                        }
                        crate::agent_approval_concrete::ConcreteReviewResult::Denied(reason) => {
                            ExecOutcome::ReviewDenied { reason }
                        }
                        crate::agent_approval_concrete::ConcreteReviewResult::Unavailable => {
                            ExecOutcome::Rejected {
                                reason: Some(desk_diagnose_core::seam::ExecReason::Server(
                                    "independent AI review was unavailable; this UI action was not executed. Retry later or ask the owner for another safe approach",
                                )),
                            }
                        }
                        _ => unreachable!(
                            "only denied or unavailable review closes prepared UI work"
                        ),
                    });
                }
            }
            desk_diagnose_core::future::boxed(|| {
                require_connected_target_version(
                    &self.connections,
                    &self.target_connection_id,
                    TargetVersionGate::ComputerUse,
                )
            })
            .await?;
            let dispatch_now_unix_ms = u64::try_from(jiff::Timestamp::now().as_millisecond())
                .map_err(|_| {
                    error(
                        AgentErrorKind::SessionUnavailable,
                        "unable to date the approved UI dispatch",
                        false,
                        false,
                    )
                })?;
            let mut dispatch_call_authority = call_authority.clone();
            dispatch_call_authority.now_unix_ms = dispatch_now_unix_ms;
            let prepare_dispatch = || PrepareCapabilityCall {
                proposal: Some(frozen.proposal().clone()),
                source: desk_diagnose_core::file_model_input::CallAuthority::Grant(
                    grant_id.clone(),
                ),
                call_id: &server_call_id,
                turn_id: &self.turn_id,
                input_revision: session.input_revision,
                input_watermark: session.latest_input_seq,
                generation: 1,
                canonical_input_json: &canonical_input_json,
                call: dispatch_call_authority.clone(),
                exemption: None,
                window_digest: None,
            };
            let dispatch_id = match desk_diagnose_core::future::boxed(|| async {
                store
                    .record_dispatch_intent_for_target(
                        prepare_dispatch(),
                        self.selected_device_fence.as_ref(),
                    )
                    .await
            })
            .await
            .map_err(|db_error| {
                error(
                    AgentErrorKind::PermissionDenied,
                    format!("semantic UI dispatch authorization failed: {db_error}"),
                    false,
                    true,
                )
            })? {
                DispatchIntentResult::Recorded { dispatch_id, .. } => dispatch_id,
                DispatchIntentResult::SupersededBeforeIntent { .. } => {
                    return Err(error(
                        AgentErrorKind::PermissionDenied,
                        "semantic UI action was superseded by newer user input",
                        false,
                        true,
                    ));
                }
                DispatchIntentResult::RevokedBeforeIntent { .. } => {
                    return Err(error(
                        AgentErrorKind::PermissionDenied,
                        "semantic UI grant was revoked before dispatch",
                        false,
                        true,
                    ));
                }
            };
            let claimed = match desk_diagnose_core::future::boxed(|| async {
                store
                    .claim_dispatch(&dispatch_id, dispatch_now_unix_ms)
                    .await
            })
            .await
            .map_err(|db_error| {
                error(
                    AgentErrorKind::Internal,
                    format!("failed to claim semantic UI dispatch: {db_error}"),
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

            let dispatch_material = async {
        let readiness = crate::computer_use_readiness::global_computer_use_readiness_cache()
            .get_fresh(&self.target_connection_id, jiff::Timestamp::now())
            .filter(|record| record.readiness.revision == self.readiness_revision)
            .ok_or_else(|| {
                error(
                    AgentErrorKind::TargetOffline,
                    "semantic UI readiness expired or changed before dispatch",
                    false,
                    true,
                )
            })?;
        let adapter = readiness
            .readiness
            .capabilities
            .iter()
            .find(|item| item.capability == required_capability && item.supported && item.ready && desk_agent_protocol::computer_use::office_batch::matches_capability(required_capability,&item.adapter))
            .map(|item| item.adapter.clone())
            .ok_or_else(|| {
                error(
                    AgentErrorKind::PermissionDenied,
                    "semantic UI adapter is no longer ready",
                    false,
                    true,
                )
            })?;
        if adapter.kind != adapter_kind
            || (shared_ui.is_some() && !desk_diagnose_core::ai_agent::valid_ui_adapter(&adapter))
            || (shared_output.is_some() && adapter.version != desk_diagnose_core::ai_agent::linux::OUTPUT_ADAPTER_VERSION)
            || shared_raw_input.as_ref().is_some_and(|raw| {
                !desk_diagnose_core::ai_agent::valid_raw_input_adapter_for_platform(
                    &readiness.readiness.os,
                    &adapter,
                ) || (readiness.readiness.os == "macos" && raw.action().observation_id.is_none())
            })
        {
            return Err(error(
                AgentErrorKind::UnsupportedCapability,
                "the ready adapter does not match the selected semantic Provider",
                false,
                true,
            ));
        }
        let generation = dispatch_id.clone();
        let background_input = required_capability == desk_agent_protocol::Capability::DesktopSendBackgroundInputConfirmed;
        let raw_input = required_capability
            == desk_agent_protocol::Capability::DesktopSendRawInputConfirmed;
        let timeout_ms: u32 = 30_000;
        let hard_deadline = dispatch_now_unix_ms.saturating_add(u64::from(timeout_ms));
        let hard_expiry = sea_orm::prelude::DateTimeUtc::from_timestamp_millis(
            i64::try_from(hard_deadline).map_err(|_| {
                error(
                    AgentErrorKind::Internal,
                    "semantic UI hard deadline exceeds timestamp bounds",
                    false,
                    false,
                )
            })?,
        )
        .ok_or_else(|| {
            error(
                AgentErrorKind::Internal,
                "semantic UI hard deadline is invalid",
                false,
                false,
            )
        })?;
        let mut plan = SealedComputerActionPlan {
            turn_scope,
            schema_version: COMPUTER_USE_SCHEMA_VERSION,
            work_id: claimed.work_id.to_string(),
            action_request_id: server_call_id.clone(),
            execution_generation: generation.clone(),
            device_id: self.target_device_id.clone(),
            interactive_session_incarnation: readiness
                .readiness
                .interactive_session_incarnation,
            adapter,
            approval_id: grant_id.clone(),
            approved_actor_id: self.actor_id.clone(),
            draft_hash: canonical_input_digest_sha256.clone(),
            expires_at: hard_expiry.to_rfc3339(),
            timeout_ms,
            actions: vec![ComputerActionStep {
                target: target_ref,
                action: computer_action,
                before_summary: "fresh exact object resolved from the inspected snapshot"
                    .into(),
                after_intent: if raw_input {
                    format!("perform one bounded {action_name} action")
                } else {
                    format!("perform one bounded semantic {action_name} action")
                },
                verification: if shared_output.is_some() {
                    "Verify original output, frame freshness, input ownership and sensitive-target gates before dispatch; Portal completion is not UI-effect verification".into()
                } else if background_input {
                    "Report event dispatch only; the agent must read the target UI or screenshot to verify application state".into()
                } else if raw_input {
                    "Re-verify live foreground application or dialog window, display/DPI and observation_id before single-step input dispatch; require a later observation"
                        .into()
                } else {
                    "re-locate the exact object and independently read back semantic state"
                        .into()
                },
            }],
        };
        if let Some(binding) = shared_launch.as_ref() {
            plan.interactive_session_incarnation = binding.subject().session_id.clone();
            plan.actions[0].before_summary = "exact application identity resolved before owner approval".into();
            plan.actions[0].after_intent = "launch the application independently of this task".into();
            plan.actions[0].verification = "report native submission only; observe application readiness separately".into();
        }
        if let Some(input) = shared_ui.as_ref() { plan.actions = input.steps().to_vec(); }
        if let Some(input) = shared_background.as_ref() { plan.actions = input.steps().to_vec(); }
        if desk_diagnose_core::application_batch::supports(&call.name) {
            let now_ms = u64::try_from(jiff::Timestamp::now().as_millisecond())
                .map_err(|_| error(AgentErrorKind::SessionUnavailable, "unable to check batch grant expiry", false, true))?;
            let (_, authority_valid_until) = desk_diagnose_core::future::boxed(|| async {
                let mut req = prepare_dispatch();
                req.call.now_unix_ms = now_ms;
                store
                    .validate_claimed_dispatch_for_target_with_deadline(
                        &dispatch_id,
                        req,
                        self.selected_device_fence.as_ref(),
                    )
                    .await
            })
            .await
            .map_err(|_| error(AgentErrorKind::PermissionDenied, "batch application grant is unavailable", false, true))?;
            let expiry = authority_valid_until
                .unwrap_or(u64::MAX)
                .min(hard_deadline);
            if expiry <= now_ms {
                return Err(error(AgentErrorKind::PermissionDenied, "batch application grant has expired; no steps executed", false, true));
            }
            plan.expires_at = sea_orm::prelude::DateTimeUtc::from_timestamp_millis(expiry as i64)
                .expect("bounded expiry")
                .to_rfc3339();
        }

        let target = {
            let map = desk_diagnose_core::future::boxed(|| async { self.connections.read().await }).await;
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
                "target device binding changed before semantic UI dispatch",
                false,
                false,
            ));
        }
        if call.name == desk_agent_protocol::tool_names::FILE_RESTORE_CHANGES {
            let current = desk_diagnose_core::future::boxed(|| self.restore_changes_preflight(call, jiff::Timestamp::now().as_millisecond() as u64)).await?;
            plan.actions[0].target = current.target().clone();
            plan.actions[0].action = ComputerActionKind::File(current.action().clone());
        }
        let registration = desk_diagnose_core::future::boxed(|| self.prepare_file_recovery_registration(&plan)).await?;

        plan.validate().map_err(|validation_error| {
            error(
                AgentErrorKind::Internal,
                format!("failed to seal semantic UI plan: {validation_error}"),
                false,
                false,
            )
        })?;
        if let ComputerActionKind::File(FilePatchAction::MaterializeSkillBundle {
            skill_id,
            version,
            include_assets,
            paths,
            bundle_sha256,
            ..
        }) = &plan.actions[0].action
        {
            desk_diagnose_core::future::boxed(|| {
                self.stage_skill_bundle(
                    &session,
                    &audience,
                    &plan,
                    skill_id,
                    *version,
                    *include_assets,
                    paths,
                    bundle_sha256,
                )
            })
            .await?;
        }
        let snapshot_input = if let (Some(reg), Some(_)) = (&registration, &plan.turn_scope) {
            let input = desk_diagnose_core::future::boxed(|| {
                desk_agent_data_store::snapshot_input::native_writer(
                    &self.db, &self.actor_id, &plan, reg,
                )
            })
            .await
            .map_err(|_| error(AgentErrorKind::PermissionDenied, "file input closed before dispatch", false, true))?;
            Some(input)
        } else {
            None
        };
        let authz = AuthorizationBlock {
            snapshot_input,
            file_recovery_registration: registration,
            version: AUTHORIZATION_BLOCK_VERSION,
            exec_admission_policy: ExecAdmissionPolicy::OwnerInteractive,
            scope: AgentScope {
                granted: vec![required_capability],
                expires_at: None,
                policy_name: Some("oss-ai-agent-semantic-action".into()),
            },
            orchestrator_grants: vec![capability.wire.capability_id.clone()],
            max_risk: desk_agent_protocol::RiskLevel::Medium,
            actor: AuthzActor {
                user_id: self.actor_id.parse().ok(),
            },
            device: AuthzDevice { device_id: None },
            request_id: generation.clone(),
            session_id: Some(self.run_id.clone()),
            expires_at: Some(plan.expires_at.clone()),
            issuer: "signal".into(),
            audience,
            signature: None,
        };
        let wrapper = AuthorizedControlPayload {
            inner: serde_json::to_value(&plan).map_err(|encode_error| {
                error(
                    AgentErrorKind::Internal,
                    format!("failed to encode semantic UI plan: {encode_error}"),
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
                format!("failed to build semantic UI frame: {frame_error}"),
                false,
                false,
            )
        })?;
        frame.request_id = generation.clone();
        let text = serde_json::to_string(&frame).map_err(|encode_error| {
            error(
                AgentErrorKind::TransportError,
                format!("failed to encode semantic UI frame: {encode_error}"),
                false,
                false,
            )
        })?;
        desk_diagnose_core::future::boxed(|| async { store.bind_computer_transport(&self.target_connection_id, &plan, &session, &frozen, self.model_egress_policy.as_ref())
            .await }).await.map_err(|_| error(AgentErrorKind::Internal,
                "failed to freeze original Computer Action transport", false, false))?;
        if self.selected_device_fence.is_some() {
            store
                .validate_claimed_dispatch_for_target(
                    &dispatch_id,
                    prepare_dispatch(),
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
        Ok::<_, AgentError>((target, generation, text, plan))
    }
    .await;
            let (target, generation, text, plan) = match dispatch_material {
                Ok(material) => material,
                Err(dispatch_error) => {
                    desk_diagnose_core::future::boxed(|| async {
                        record_computer_action_pre_send_failure(
                            &store,
                            &dispatch_id,
                            &server_call_id,
                            dispatch_now_unix_ms,
                            &dispatch_error,
                        )
                        .await
                    })
                    .await?;
                    return Err(dispatch_error);
                }
            };
            let (completion_tx, completion_rx) = oneshot::channel();
            if !global_computer_action_pending().register(
                generation.clone(),
                self.target_connection_id.clone(),
                completion_tx,
            ) {
                let dispatch_error = error(
                    AgentErrorKind::Internal,
                    "duplicate semantic UI execution generation",
                    false,
                    false,
                );
                desk_diagnose_core::future::boxed(|| async {
                    record_computer_action_pre_send_failure(
                        &store,
                        &dispatch_id,
                        &server_call_id,
                        dispatch_now_unix_ms,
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
        }))
    }
}
