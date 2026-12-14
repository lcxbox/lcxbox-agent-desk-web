use super::*;

impl SignalAiAgentTools {
    // Keep child execution state on the heap instead of embedding it in each caller.
    #[inline(never)]
    pub(super) fn authorize_and_execute_artifact<'a>(
        &'a self,
        call: &'a ToolCall,
    ) -> std::pin::Pin<Box<impl std::future::Future<Output = Result<ExecOutcome, AgentError>> + 'a>>
    {
        Box::pin(self.authorize_and_execute_artifact_inner(call))
    }

    pub(super) async fn authorize_and_execute_artifact_inner(
        &self,
        call: &ToolCall,
    ) -> Result<ExecOutcome, AgentError> {
        #[derive(serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        struct TextArgs {
            file_name: String,
            content_utf8: String,
        }
        #[derive(serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        struct SpreadsheetArgs {
            preview_id: String,
            file_name: String,
        }
        #[derive(serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        struct SpreadsheetFormulaArgs {
            preview_id: String,
            file_name: String,
            target_cell: String,
            formula: String,
            locale: String,
        }
        #[derive(serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        struct WordArgs {
            preview_id: String,
            file_name: String,
            title: String,
            #[serde(default)]
            web_search_call_id: Option<String>,
            #[serde(default)]
            web_sources: Vec<desk_agent_protocol::computer_use::WordReportWebSource>,
        }
        #[derive(serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        struct LocalDraftArgs {
            file_name: String,
            draft: desk_agent_protocol::communication::LocalDraftDocument,
        }
        #[derive(serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        struct DocumentConvertArgs {
            output_name: String,
            conversion: desk_agent_protocol::document_conversion::DocumentConversionOptions,
        }
        enum ArtifactRequest {
            Text(TextArgs),
            Spreadsheet(SpreadsheetArgs),
            SpreadsheetFormula {
                args: SpreadsheetFormulaArgs,
                policy_digest_sha256: String,
            },
            Word(WordArgs),
            LocalDraft(LocalDraftArgs),
            Document(DocumentConvertArgs),
        }

        let source_selector_call = call.clone();
        let action_call = if call.name == desk_diagnose_core::tool_names::CONVERT_DOCUMENT {
            let without_source =
                desk_diagnose_core::provider_preflight::text_file::selection::without_selectors(
                    call,
                )?;
            desk_diagnose_core::provider_preflight::without_directory_selector(&without_source)?
        } else {
            desk_diagnose_core::provider_preflight::without_directory_selector(call)?
        };
        let canonical_call = call;
        let call = &action_call;
        let (args, required_capability, _operation, orchestrator_grant) = *match call.name.as_str() {
            desk_diagnose_core::tool_names::CREATE_TEXT_FILE => { desk_diagnose_core::future::boxed(|| async { Ok::<_, AgentError>(Box::new((
                ArtifactRequest::Text(serde_json::from_str(&call.arguments_json).map_err(
                    |decode_error| {
                        error(
                            AgentErrorKind::InvalidInput,
                            format!("invalid text artifact Provider input: {decode_error}"),
                            false,
                            true,
                        )
                    },
                )?),
                desk_agent_protocol::Capability::FileArtifactCreateConfirmed,
                "create_new_artifact",
                desk_diagnose_core::ai_agent::FILE_ARTIFACT_CREATE_CAPABILITY_ID,
            ))) }).await? },
            "create_local_message_draft" => { desk_diagnose_core::future::boxed(|| async { Ok::<_, AgentError>(Box::new({
                let args: LocalDraftArgs =
                    serde_json::from_str(&call.arguments_json).map_err(|decode_error| {
                        error(
                            AgentErrorKind::InvalidInput,
                            format!("invalid local communication draft input: {decode_error}"),
                            false,
                            true,
                        )
                    })?;
                args.draft.validate().map_err(|validation_error| {
                    error(
                        AgentErrorKind::InvalidInput,
                        format!("invalid local communication draft: {validation_error}"),
                        false,
                        true,
                    )
                })?;
                (
                ArtifactRequest::LocalDraft(args),
                desk_agent_protocol::Capability::CommunicationLocalDraftCreateConfirmed,
                "create_new_artifact",
                desk_diagnose_core::ai_agent::LOCAL_COMMUNICATION_DRAFT_CREATE_CAPABILITY_ID,
            )
            })) }).await? }
            "create_workbook" => { desk_diagnose_core::future::boxed(|| async { Ok::<_, AgentError>(Box::new((
                ArtifactRequest::Spreadsheet(serde_json::from_str(&call.arguments_json).map_err(
                    |decode_error| {
                        error(
                            AgentErrorKind::InvalidInput,
                            format!("invalid spreadsheet artifact Provider input: {decode_error}"),
                            false,
                            true,
                        )
                    },
                )?),
                desk_agent_protocol::Capability::SpreadsheetWorkbookCreateConfirmed,
                "create_new_artifact",
                desk_diagnose_core::ai_agent::SPREADSHEET_WORKBOOK_CREATE_CAPABILITY_ID,
            ))) }).await? },
            "create_formula_workbook" => { desk_diagnose_core::future::boxed(|| async { Ok::<_, AgentError>(Box::new({
                let args: SpreadsheetFormulaArgs =
                serde_json::from_str(&call.arguments_json).map_err(|decode_error| {
                    error(
                        AgentErrorKind::InvalidInput,
                        format!(
                            "invalid spreadsheet formula artifact Provider input: {decode_error}"
                        ),
                        false,
                        true,
                    )
                })?;
                let validated = desk_diagnose_core::spreadsheet_formula::validate_formula_patch(
                    &args.formula,
                    &args.target_cell,
                    &args.locale,
                    &["Merged".into(), "Statistics".into()],
                )
                .map_err(|validation_error| {
                    error(
                        AgentErrorKind::InvalidInput,
                        validation_error.message(),
                        false,
                        true,
                    )
                })?;
                if !matches!(
                    &validated.target,
                    desk_diagnose_core::spreadsheet_formula::FormulaExpr::Cell { reference }
                        if reference.sheet.as_deref() == Some("Merged")
                ) {
                    return Err(error(
                        AgentErrorKind::InvalidInput,
                        "batch formula target must be one explicit cell on the Merged sheet",
                        false,
                        true,
                    ));
                }
                (
                ArtifactRequest::SpreadsheetFormula {
                    args,
                    policy_digest_sha256: validated.ast_digest_sha256,
                },
                desk_agent_protocol::Capability::SpreadsheetFormulaWorkbookCreateConfirmed,
                "create_new_artifact",
                desk_diagnose_core::ai_agent::SPREADSHEET_FORMULA_WORKBOOK_CREATE_CAPABILITY_ID,
            )
            })) }).await? }
            "create_word_report" => { desk_diagnose_core::future::boxed(|| async { Ok::<_, AgentError>(Box::new({
                let args: WordArgs =
                    serde_json::from_str(&call.arguments_json).map_err(|decode_error| {
                        error(
                            AgentErrorKind::InvalidInput,
                            format!("invalid Word report artifact Provider input: {decode_error}"),
                            false,
                            true,
                        )
                    })?;
                if args.web_search_call_id.is_some() == args.web_sources.is_empty()
                    || args.web_sources.len() > 8
                {
                    return Err(error(
                        AgentErrorKind::InvalidInput,
                        "Word report Web sources require one prior Web Search call id and 1 to 8 exact source entries",
                        false,
                        true,
                    ));
                }
                (
                    ArtifactRequest::Word(args),
                    desk_agent_protocol::Capability::WordDocumentCreateConfirmed,
                    "create_new_artifact",
                    desk_diagnose_core::ai_agent::WORD_DOCUMENT_CREATE_CAPABILITY_ID,
                )
            })) }).await? }
            desk_diagnose_core::tool_names::CONVERT_DOCUMENT => { desk_diagnose_core::future::boxed(|| async { Ok::<_, AgentError>(Box::new((
                ArtifactRequest::Document(serde_json::from_str(&call.arguments_json).map_err(
                    |decode_error| {
                        error(
                            AgentErrorKind::InvalidInput,
                            format!("invalid document conversion input: {decode_error}"),
                            false,
                            true,
                        )
                    },
                )?),
                desk_agent_protocol::Capability::DocumentConvertConfirmed,
                "convert_document_create_new",
                desk_diagnose_core::ai_agent::DOCUMENT_CONVERT_CAPABILITY_ID,
            ))) }).await? },
            _ => { return Err(error(
                    AgentErrorKind::UnsupportedCapability,
                    "artifact Provider is not registered",
                    false,
                    true,
                )); }
        };
        let call = canonical_call;
        let current_session =
            desk_diagnose_core::future::boxed(|| async { self.authoritative_session().await })
                .await?;
        let now_ms = u64::try_from(jiff::Timestamp::now().as_millisecond())
            .map_err(|_| desk_diagnose_core::directory_tools::unavailable())?;
        let selected_directories = vec![
            desk_diagnose_core::file_scope::select_device_directory(
                &current_session,
                &self.target_device_id,
                call,
                now_ms,
            )
            .map_err(|_| {
                error(
                    AgentErrorKind::PermissionDenied,
                    "Select an approved conversation directory before creating a file",
                    false,
                    true,
                )
            })?,
        ];
        if selected_directories.len() != 1 {
            return Err(error(
                AgentErrorKind::PermissionDenied,
                "artifact creation requires exactly one active directory selection",
                false,
                true,
            ));
        }
        let artifact_preflight = if canonical_call.name
            == desk_diagnose_core::tool_names::CONVERT_DOCUMENT
        {
            let source =
                desk_diagnose_core::provider_preflight::text_file::document_source_evidence_on_device(
                    &current_session,
                    &self.target_device_id,
                    &source_selector_call,
                    now_ms,
                )?;
            desk_diagnose_core::provider_preflight::ArtifactCallPreflight::build_document(
                &self.provider_registry,
                ProductSurface::OssPersonalOwner,
                canonical_call,
                &source.reference,
                source.sha256,
                &selected_directories[0],
                now_ms,
            )?
        } else {
            desk_diagnose_core::provider_preflight::ArtifactCallPreflight::build(
                &self.provider_registry,
                ProductSurface::OssPersonalOwner,
                canonical_call,
                &selected_directories,
                now_ms,
            )
            .inspect_err(|error| {
                self.observed(call).input_error(error);
            })?
        };
        if artifact_preflight.required_capability() != required_capability
            || artifact_preflight.target() != &selected_directories[0]
        {
            return Err(error(
                AgentErrorKind::PermissionDenied,
                "artifact Provider authority does not match the selected directory",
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
                    "artifact Provider is not registered",
                    false,
                    true,
                )
            })?;
        desk_diagnose_core::future::boxed(|| async {
            self.verify_current_readiness(capability).await
        })
        .await?;
        desk_diagnose_core::future::phase(|| async {
        let session =
            desk_diagnose_core::future::boxed(|| async { self.authoritative_session().await })
                .await?;
        let (canonical_input_json, canonical_input_digest_sha256) =
            Self::canonical_call_input(call)?;
        if canonical_input_json != artifact_preflight.canonical_input_json() {
            return Err(error(
                AgentErrorKind::Internal,
                "artifact Provider canonical inputs diverged",
                false,
                false,
            ));
        }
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
        let call_authority = artifact_preflight.grant_call(&subject)?;
        if call_authority.canonical_input_digest_sha256 != canonical_input_digest_sha256 {
            return Err(error(
                AgentErrorKind::Internal,
                "artifact Provider canonical digests diverged",
                false,
                false,
            ));
        }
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
                store
                    .list_for_subject(&self.run_id, &self.actor_id, &self.target_device_id)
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
        let prepare = || PrepareCapabilityCall {
            grant_id: &grant_id,
            call_id: &server_call_id,
            turn_id: &self.turn_id,
            input_revision: session.input_revision,
            input_watermark: session.latest_input_seq,
            generation: 1,
            canonical_input_json: &canonical_input_json,
            call: call_authority.clone(),
            exemption: None,
            directory_scope: None,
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
        let (decoded_action, before_summary, after_intent, verification) = match args {
        ArtifactRequest::Text(args) => (
            ComputerActionKind::File(FilePatchAction::CreateTextArtifact {
                file_name: args.file_name,
                content_utf8: args.content_utf8,
            }),
            "new artifact does not exist in the selected directory".into(),
            "create one new UTF-8 artifact without overwrite".into(),
            "reopen through the retained parent handle and verify exact bytes plus SHA-256"
                .into(),
        ),
        ArtifactRequest::Spreadsheet(args) => (
            ComputerActionKind::File(FilePatchAction::CreateSpreadsheetArtifact {
                preview_id: args.preview_id,
                file_name: args.file_name,
            }),
            "new workbook does not exist in the selected directory".into(),
            "materialize the retained merge preview as one new formula-free XLSX without overwrite".into(),
            "reopen through the retained parent handle and verify the exact generated XLSX bytes plus SHA-256".into(),
        ),
        ArtifactRequest::SpreadsheetFormula {
            args,
            policy_digest_sha256,
        } => (
            ComputerActionKind::File(FilePatchAction::CreateSpreadsheetFormulaArtifact {
                preview_id: args.preview_id,
                file_name: args.file_name,
                target_cell: args.target_cell,
                formula: args.formula,
                locale: args.locale,
                formula_policy_digest_sha256: policy_digest_sha256,
            }),
            "new formula workbook does not exist in the selected directory".into(),
            "materialize the retained merge preview as one new XLSX copy with one AST-approved formula cell and no overwrite".into(),
            "reopen the generated package, verify the exact formula cell and policy digest, then verify exact artifact bytes plus SHA-256".into(),
        ),
        ArtifactRequest::Word(args) => (
            ComputerActionKind::File(FilePatchAction::CreateWordReportArtifact {
                preview_id: args.preview_id,
                file_name: args.file_name,
                title: args.title,
                web_sources: args.web_sources,
            }),
            "new Word report does not exist in the selected directory".into(),
            "materialize the retained merge preview as one new deterministic macro-free DOCX without overwrite".into(),
            "reopen through the retained parent handle and verify the exact generated DOCX bytes plus SHA-256".into(),
        ),
        ArtifactRequest::LocalDraft(args) => (
            ComputerActionKind::File(
                FilePatchAction::CreateLocalCommunicationDraftArtifact {
                    file_name: args.file_name,
                    draft: args.draft,
                },
            ),
            "new local communication draft does not exist in the selected directory".into(),
            "create one inert local-only UTF-8 plain-text draft without overwrite or external delivery".into(),
            "re-render with shared trusted logic, reopen through the retained parent handle, and verify exact bytes plus SHA-256".into(),
        ),
        ArtifactRequest::Document(args) => {
            let action = artifact_preflight.action().clone();
            let ComputerActionKind::DocumentConversion(sealed) = &action else {
                return Err(error(
                    AgentErrorKind::Internal,
                    "document conversion preflight returned the wrong action",
                    false,
                    false,
                ));
            };
            if sealed.output_name != args.output_name || sealed.conversion != args.conversion {
                return Err(error(
                    AgentErrorKind::Internal,
                    "document conversion parsers produced different typed input",
                    false,
                    false,
                ));
            }
            (
                action,
                "new converted document does not exist in the selected directory".into(),
                "convert the verified source in process and create one new output without overwrite".into(),
                "verify the source identity and digest, then reopen the new output and verify exact bytes plus SHA-256".into(),
            )
        }
    };
        let action = artifact_preflight.action().clone();
        if action != decoded_action {
            let dispatch_error = error(
                AgentErrorKind::Internal,
                "artifact Provider parsers produced different typed actions",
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
                target: selected_directories[0].clone(),
                action,
                before_summary,
                after_intent,
                verification,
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
            artifact_pre_send!(self.prepare_file_recovery_registration(&plan).await);
        let authz = AuthorizationBlock {
            file_recovery_registration,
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
        artifact_pre_send!(
            store
                .bind_computer_transport(
                    &self.target_connection_id,
                    &plan,
                    &session,
                    call,
                    self.model_egress_policy.as_ref()
                )
                .await
                .map_err(|_| error(
                    AgentErrorKind::Internal,
                    "failed to freeze original Computer Action transport",
                    false,
                    false
                ))
        );
        if self.selected_device_fence.is_some()
            && store
                .validate_claimed_dispatch_for_target(
                    &dispatch_id,
                    prepare(),
                    self.selected_device_fence.as_ref(),
                )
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
            self.finish_computer_action(&store, call, &plan, completion_rx, sent, true)
                .await
        })
        .await
            }).await
        }).await
        }).await
        }).await
    }
}
