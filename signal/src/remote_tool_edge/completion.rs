//! Pure projection of the original sealed action's bounded native completion.

use super::*;
use desk_agent_protocol::browser_control::{BrowserAction, BrowserActionOutcome};
use desk_agent_protocol::communication::{
    CommunicationPrepareVerification, CommunicationSendAuthority,
};

struct PendingWaitGuard(String);

impl Drop for PendingWaitGuard {
    fn drop(&mut self) {
        // This removes a wake-up hint, never the durable work or native action.
        global_computer_action_pending().cancel(&self.0);
    }
}

impl SignalAiAgentTools {
    pub(super) async fn finish_computer_action(
        &self,
        store: &SignalCapabilityGrantStore,
        call: &ToolCall,
        plan: &SealedComputerActionPlan,
        receiver: oneshot::Receiver<Result<ComputerActionCompleted, AgentError>>,
        sent: bool,
        durable: bool,
    ) -> Result<ExecOutcome, AgentError> {
        let _pending_guard = PendingWaitGuard(plan.execution_generation.clone());
        let foreground_timeout = if durable {
            desk_diagnose_core::future::boxed(|| async {
                store
                    .computer_foreground_remaining(&plan.execution_generation)
                    .await
            })
            .await
            .map_err(|_| invalid())?
            .min(self.timeout)
        } else {
            self.timeout
        };
        let wait_started = std::time::Instant::now();
        let wait = if sent {
            Some(
                desk_diagnose_core::future::boxed(|| async {
                    tokio::time::timeout(foreground_timeout, receiver).await
                })
                .await,
            )
        } else {
            None
        };
        let waited = wait_started.elapsed();
        // Diagnostic only: distinguishes a slow device or host from a lost reply.
        let wait_note = match &wait {
            None => "not_sent",
            Some(Err(_)) => "foreground_timeout",
            Some(Ok(Err(_))) => "receiver_closed",
            Some(Ok(Ok(Err(_)))) => "device_error",
            Some(Ok(Ok(Ok(_)))) => "completed",
        };
        let completed = wait
            .and_then(Result::ok)
            .and_then(Result::ok)
            .and_then(Result::ok);
        global_computer_action_pending().cancel(&plan.execution_generation);
        let now_ms =
            u64::try_from(jiff::Timestamp::now().as_millisecond()).map_err(|_| invalid())?;
        if durable {
            if let Some(original) = desk_diagnose_core::future::boxed(|| async {
                store
                    .read_computer_result(
                        &plan.execution_generation,
                        &self.run_id,
                        &self.actor_id,
                        &self.target_device_id,
                    )
                    .await
            })
            .await
            .map_err(|_| invalid())?
            {
                return Ok(original.into_exec());
            }
        } else if let Some(completed) = completed {
            let canonical = canonical_tool_permission_input_json(
                &call.name,
                serde_json::from_str(&call.arguments_json).map_err(|_| invalid())?,
            )
            .map_err(|_| invalid())?;
            if let Some(projection) =
                project(plan, &call.name, &self.run_id, &canonical, &completed)?
            {
                desk_diagnose_core::future::boxed(|| async {
                    store
                        .record_dispatch_completion(
                            &CapabilityDispatchCompletion {
                                dispatch_id: plan.execution_generation.clone(),
                                call_id: plan.action_request_id.clone(),
                                generation: 1,
                                outcome: projection.outcome,
                                result_digest_sha256: format!(
                                    "{:x}",
                                    Sha256::digest(projection.content.as_bytes())
                                ),
                            },
                            now_ms,
                        )
                        .await
                })
                .await
                .map_err(|_| invalid())?;
                let output = ToolRunOutput {
                    directory_registration: false,
                    authorization: None,
                    format: desk_diagnose_core::seam::ToolOutputFormat::Json,
                    content: projection.content,
                    image_data_url: None,
                    document_preview: None,
                };
                let data_envelope = if self.selected_device_fence.is_some() {
                    let session = self.authoritative_session().await?;
                    let origin =
                        desk_diagnose_core::action_result::ActionResultOrigin::capture_for_device(
                            &self.provider_registry,
                            &session,
                            &self.target_device_id,
                            call,
                        )?;
                    let action = desk_diagnose_core::session::ActionIdentity::new(
                        plan.work_id.parse().map_err(|_| invalid())?,
                        &plan.action_request_id,
                        &plan.execution_generation,
                        desk_diagnose_core::session::WorkKind::ComputerAction,
                    );
                    Some(origin.receipt(action, 1, now_ms, &output)?.envelope)
                } else {
                    None
                };
                return Ok(match projection.outcome {
                    CapabilityDispatchOutcome::Succeeded => ExecOutcome::Executed {
                        output,
                        event_id: None,
                        data_envelope,
                    },
                    CapabilityDispatchOutcome::Failed => ExecOutcome::Failed {
                        output,
                        event_id: None,
                        data_envelope,
                    },
                });
            }
        }
        if durable
            && sent
            && desk_diagnose_core::future::boxed(|| async {
                store
                    .promote_computer_background(
                        &plan.execution_generation,
                        &self.run_id,
                        &self.actor_id,
                        &self.target_device_id,
                    )
                    .await
            })
            .await
            .map_err(|_| invalid())?
        {
            return Ok(ExecOutcome::Dispatched(
                desk_diagnose_core::session::ActionIdentity::new(
                    plan.work_id.parse().map_err(|_| invalid())?,
                    &plan.action_request_id,
                    &plan.execution_generation,
                    desk_diagnose_core::session::WorkKind::ComputerAction,
                ),
            ));
        }
        log::warn!(
            "[computer-action] outcome unknown: generation={} durable={durable} sent={sent} \
             wait={wait_note} waited_ms={} foreground_budget_ms={}",
            plan.execution_generation,
            waited.as_millis(),
            foreground_timeout.as_millis(),
        );
        desk_diagnose_core::future::boxed(|| async {
            store
                .mark_dispatch_outcome_unknown(
                    &plan.execution_generation,
                    &plan.action_request_id,
                    1,
                    now_ms,
                )
                .await
        })
        .await
        .map_err(|_| invalid())?;
        // A terminal observation can win between the timeout and unknown write.
        if durable
            && let Some(original) = desk_diagnose_core::future::boxed(|| async {
                store
                    .read_computer_result(
                        &plan.execution_generation,
                        &self.run_id,
                        &self.actor_id,
                        &self.target_device_id,
                    )
                    .await
            })
            .await
            .map_err(|_| invalid())?
        {
            return Ok(original.into_exec());
        }
        Ok(ExecOutcome::Unknown(
            desk_diagnose_core::session::ActionIdentity::new(
                plan.work_id.parse().map_err(|_| invalid())?,
                &plan.action_request_id,
                &plan.execution_generation,
                desk_diagnose_core::session::WorkKind::ComputerAction,
            ),
        ))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Projection {
    pub outcome: CapabilityDispatchOutcome,
    pub content: String,
}

/// Ephemeral facts from the same validation that produces the business receipt.
/// This wrapper is never serialized into execution state or receipt digests.
pub(crate) struct ReportedProjection {
    pub projection: Option<Projection>,
    pub batch: Option<desk_diagnose_core::application_batch::BatchExecutionObservation>,
}

pub(crate) fn invalid() -> AgentError {
    error(
        AgentErrorKind::Internal,
        "invalid original Computer Action result",
        false,
        false,
    )
}

pub(crate) fn project(
    plan: &SealedComputerActionPlan,
    tool_name: &str,
    run_id: &str,
    canonical_input: &str,
    completed: &ComputerActionCompleted,
) -> Result<Option<Projection>, AgentError> {
    project_reported(plan, tool_name, run_id, canonical_input, completed)
        .map(|value| value.projection)
}

pub(crate) fn project_reported(
    plan: &SealedComputerActionPlan,
    tool_name: &str,
    run_id: &str,
    canonical_input: &str,
    completed: &ComputerActionCompleted,
) -> Result<ReportedProjection, AgentError> {
    let mut batch = None;
    let projection = project_with_observation(
        plan,
        tool_name,
        run_id,
        canonical_input,
        completed,
        &mut batch,
    )?;
    Ok(ReportedProjection { projection, batch })
}

#[inline(never)]
fn project_with_observation(
    plan: &SealedComputerActionPlan,
    tool_name: &str,
    run_id: &str,
    canonical_input: &str,
    completed: &ComputerActionCompleted,
    batch: &mut Option<desk_diagnose_core::application_batch::BatchExecutionObservation>,
) -> Result<Option<Projection>, AgentError> {
    plan.validate().map_err(|_| invalid())?;
    let content = serde_json::to_string(completed).map_err(|_| invalid())?;
    if (plan.actions.len() != 1 && !desk_diagnose_core::application_batch::supports(tool_name))
        || completed.work_id != plan.work_id
        || completed.action_request_id != plan.action_request_id
        || completed.execution_generation != plan.execution_generation
        || content.len() > 128 * 1024
        || completed.facts.len() > 1
        || completed
            .facts
            .iter()
            .any(|f| f.index != 0 || f.summary.len() > 4096)
        || completed.message.as_ref().is_some_and(|s| s.len() > 4096)
    {
        return Err(invalid());
    }
    if desk_diagnose_core::application_batch::supports(tool_name) {
        let reported = desk_diagnose_core::application_batch::completion_receipt_reported(
            completed,
            Some(plan.actions.len()),
        )?;
        *batch = reported.observation;
        if let Some((failed, content)) = reported.receipt {
            return Ok(Some(Projection {
                outcome: if failed {
                    CapabilityDispatchOutcome::Failed
                } else {
                    CapabilityDispatchOutcome::Succeeded
                },
                content,
            }));
        }
        if plan.actions.len() > 1
            && matches!(
                completed.result,
                ComputerActionResultClass::ChangedButUnverified
                    | ComputerActionResultClass::Verified
            )
        {
            return Err(invalid());
        }
    }
    if let ComputerActionKind::LaunchApplication(binding) = &plan.actions[0].action {
        desk_diagnose_core::application_launch::completion::validate(binding, completed)?;
        let accepted = matches!(&completed.output, Some(ComputerActionOutput::ApplicationLaunch(result))
            if result.launch_outcome == desk_agent_protocol::application_launch::LaunchOutcome::LaunchAccepted);
        return Ok(Some(Projection {
            outcome: if accepted {
                CapabilityDispatchOutcome::Succeeded
            } else {
                CapabilityDispatchOutcome::Failed
            },
            content,
        }));
    }
    let verified = completed.result == ComputerActionResultClass::Verified;
    if verified && (completed.facts.len() != 1 || !completed.facts[0].verified) {
        return Err(invalid());
    }
    if completed.result == ComputerActionResultClass::DefinitelyNotStarted
        && (completed.output.is_some() || completed.facts.iter().any(|f| f.changed || f.verified))
    {
        return Err(invalid());
    }
    let action = &plan.actions[0].action;
    if matches!(action, ComputerActionKind::WaylandOutputInput(_)) {
        desk_diagnose_core::provider_preflight::wayland_output::validate_completion(completed)?;
    }
    // An assistive Outlook handoff is usable but deliberately unverified; it
    // never acquires semantic read-back or send authority from this projection.
    if let ComputerActionKind::Communication(request) = action {
        if let Some(ComputerActionOutput::CommunicationHandoff(handoff)) = &completed.output {
            handoff.validate().map_err(|_| invalid())?;
            let expected = format!(
                "{:x}",
                Sha256::digest(serde_json::to_vec(request).map_err(|_| invalid())?)
            );
            if completed.result != ComputerActionResultClass::ChangedButUnverified
                || completed.facts.len() != 1
                || !completed.facts[0].changed
                || completed.facts[0].verified
                || request.run_id != run_id
                || request.call_id != plan.action_request_id
                || handoff.run_id != run_id
                || handoff.surface != request.surface
                || handoff.prepared_payload_sha256 != expected
                || handoff.verification != CommunicationPrepareVerification::AssistiveUnverified
                || handoff.readback_payload_sha256.is_some()
                || handoff.send_authority != CommunicationSendAuthority::ManualOnly
            {
                return Err(invalid());
            }
            return Ok(Some(Projection {
                outcome: CapabilityDispatchOutcome::Succeeded,
                content: serde_json::to_string(handoff).map_err(|_| invalid())?,
            }));
        }
        if completed.output.is_some() || verified {
            return Err(invalid());
        }
    } else if matches!(
        action,
        ComputerActionKind::File(
            desk_agent_protocol::computer_use::FilePatchAction::RestoreChanges { .. }
        )
    ) {
        desk_diagnose_core::provider_preflight::text_file::validate_restore_completion(
            &plan.actions[0].target,
            action,
            completed,
        )?;
    } else if desk_diagnose_core::provider_preflight::text_file::is_text_mutation(action) {
        desk_diagnose_core::provider_preflight::text_file::validate_completion(
            &plan.actions[0].target,
            action,
            completed,
        )?;
    } else if desk_agent_protocol::computer_use::office_batch::is_pptx(&plan.adapter)
        || desk_agent_protocol::computer_use::office_batch::is_docx(&plan.adapter)
        || desk_agent_protocol::computer_use::office_batch::is_xlsx(&plan.adapter)
    {
        desk_diagnose_core::provider_preflight::office_file_completion::validate(
            &plan.adapter,
            action,
            completed,
            jiff::Timestamp::now()
                .as_millisecond()
                .try_into()
                .map_err(|_| invalid())?,
        )?;
    } else {
        validate_output(action, &plan.device_id, completed)?;
    }
    let content = if matches!(
        action,
        ComputerActionKind::File(FilePatchAction::RestoreChanges { .. })
    ) {
        let settled = desk_diagnose_core::provider_preflight::text_file::settle_restore_completion(
            canonical_input,
            completed,
        )?;
        serde_json::to_string(&settled).map_err(|_| invalid())?
    } else if verified && matches!(action, ComputerActionKind::Browser(_)) {
        browser_projection(completed)?.ok_or_else(invalid)?
    } else {
        content
    };
    Ok(Some(Projection {
        outcome: if verified {
            CapabilityDispatchOutcome::Succeeded
        } else {
            CapabilityDispatchOutcome::Failed
        },
        content,
    }))
}

fn validate_output(
    action: &ComputerActionKind,
    audience: &str,
    completed: &ComputerActionCompleted,
) -> Result<(), AgentError> {
    if let ComputerActionKind::File(
        desk_agent_protocol::computer_use::FilePatchAction::CreateWorkDirectory {
            parent_path,
            name,
        },
    ) = action
    {
        return desk_diagnose_core::work_directory::validate_receipt(parent_path, name, completed)
            .then_some(())
            .ok_or_else(invalid);
    }
    if let ComputerActionKind::File(
        desk_agent_protocol::computer_use::FilePatchAction::CreateTextArtifact {
            file_name,
            content_utf8,
        },
    ) = action
    {
        return desk_diagnose_core::provider_preflight::validate_text_create_completion(
            file_name,
            content_utf8,
            completed,
            jiff::Timestamp::now().as_millisecond(),
        )
        .map_err(|_| invalid());
    }

    let verified = completed.result == ComputerActionResultClass::Verified;
    let Some(output) = &completed.output else {
        return if verified
            && matches!(
                action,
                ComputerActionKind::Browser(_)
                    | ComputerActionKind::File(_)
                    | ComputerActionKind::DocumentConversion(_)
                    | ComputerActionKind::SpreadsheetLiveBatch(_)
                    | ComputerActionKind::DocumentLiveBatch(_)
                    | ComputerActionKind::PresentationLiveBatch(_)
            ) {
            Err(invalid())
        } else {
            Ok(())
        };
    };
    match (action, output) {
        (ComputerActionKind::Browser(request), ComputerActionOutput::Browser(result)) => {
            result.validate().map_err(|_| invalid())?;
            let expected = match request.action {
                BrowserAction::OpenPage { .. } => BrowserActionOutcome::PageOpened,
                BrowserAction::NavigatePage { .. } => BrowserActionOutcome::PageNavigated,
                BrowserAction::TakeSnapshot { .. } => BrowserActionOutcome::SnapshotCaptured,
                BrowserAction::WaitFor { .. } => BrowserActionOutcome::WaitSatisfied,
                BrowserAction::FillForm { .. } => BrowserActionOutcome::FormFilled,
                BrowserAction::UploadFile { .. } => BrowserActionOutcome::FileUploaded,
                BrowserAction::ActivateElement { .. } => BrowserActionOutcome::ElementActivated,
            };
            if result.call_id != completed.action_request_id
                || result.page.adapter.device_id != audience
                || result.outcome != expected
            {
                return Err(invalid());
            }
        }
        (ComputerActionKind::File(action), ComputerActionOutput::FileArtifact(artifact)) => {
            artifact.validate().map_err(|_| invalid())?;
            let expected = match action {
                FilePatchAction::CreateSpreadsheetArtifact { file_name, .. }
                | FilePatchAction::CreateSpreadsheetFormulaArtifact { file_name, .. }
                | FilePatchAction::CreateWordReportArtifact { file_name, .. }
                | FilePatchAction::CreateLocalCommunicationDraftArtifact { file_name, .. } => {
                    file_name
                }
                _ => return Err(invalid()),
            };
            if &artifact.file_name != expected || (verified && !completed.facts[0].changed) {
                return Err(invalid());
            }
        }
        (
            ComputerActionKind::File(FilePatchAction::MaterializeSkillBundle {
                skill_name,
                version,
                bundle_sha256,
                file_count,
                asset_count,
                total_bytes,
                ..
            }),
            ComputerActionOutput::SkillBundleMaterialized(out),
        ) => {
            if !verified
                || !completed
                    .facts
                    .first()
                    .is_some_and(|f| f.changed && f.verified)
                || out.validate().is_err()
                || out.skill_name != *skill_name
                || out.skill_version != *version
                || out.bundle_sha256 != *bundle_sha256
                || out.file_count != *file_count
                || out.asset_count != *asset_count
                || out.total_bytes != *total_bytes
                || out.directory.object_kind
                    != desk_agent_protocol::computer_use::ObjectKind::Directory
                || !desk_utils::datetime::parse_rfc3339(&out.directory.expires_at)
                    .is_ok_and(|ts| ts > jiff::Timestamp::now())
            {
                return Err(invalid());
            }
        }
        (
            ComputerActionKind::DocumentConversion(action),
            ComputerActionOutput::DocumentArtifact(document),
        ) => {
            document.artifact.validate().map_err(|_| invalid())?;
            if document.conversion != action.conversion.kind
                || document.artifact.file_name != action.output_name
                || action
                    .expected_source_sha256
                    .as_ref()
                    .is_some_and(|digest| digest != &document.source_digest_sha256)
                || (verified && !completed.facts[0].changed)
            {
                return Err(invalid());
            }
        }
        (
            ComputerActionKind::SpreadsheetLiveBatch(_)
            | ComputerActionKind::DocumentLiveBatch(_)
            | ComputerActionKind::PresentationLiveBatch(_),
            ComputerActionOutput::BatchDocumentArtifact(artifact),
        ) => {
            let expected = match action {
                ComputerActionKind::SpreadsheetLiveBatch(a) => &a.output.native_file_name,
                ComputerActionKind::DocumentLiveBatch(a) => &a.output.native_file_name,
                ComputerActionKind::PresentationLiveBatch(a) => &a.output.native_file_name,
                _ => unreachable!(),
            };
            let sha = |s: &str| {
                s.len() == 64
                    && s.bytes()
                        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            };
            if artifact.file.object_kind != ObjectKind::File
                || artifact.file.token.is_empty()
                || artifact.file.snapshot_id.is_empty()
                || desk_utils::datetime::parse_rfc3339(&artifact.file.expires_at)
                    .map(desk_agent_data_store::datetime::to_database)
                    .is_err()
                || &artifact.file_name != expected
                || artifact.byte_len == 0
                || artifact.validation_byte_len == 0
                || !sha(&artifact.sha256)
                || !sha(&artifact.validation_sha256)
                || (verified && !completed.facts[0].changed)
            {
                return Err(invalid());
            }
        }
        _ => return Err(invalid()),
    }
    Ok(())
}

fn browser_projection(completion: &ComputerActionCompleted) -> Result<Option<String>, AgentError> {
    completion
        .output
        .as_ref()
        .and_then(|output| match output {
            ComputerActionOutput::Browser(result) => Some(result),
            _ => None,
        })
        .map(serde_json::to_string)
        .transpose()
        .map_err(|_| invalid())
}

#[cfg(test)]
mod wait_tests {
    use super::*;

    #[tokio::test]
    async fn dropping_a_foreground_future_releases_its_wakeup_registration() {
        let generation = uuid::Uuid::new_v4().to_string();
        let (sender, receiver) = oneshot::channel();
        assert!(global_computer_action_pending().register(
            generation.clone(),
            "synthetic-host".into(),
            sender
        ));
        let (ready, observed) = oneshot::channel();
        let mut foreground = Box::pin(async move {
            let _guard = PendingWaitGuard(generation);
            ready.send(()).unwrap();
            std::future::pending::<()>().await;
        });
        tokio::select! {
            _ = &mut foreground => unreachable!(),
            _ = observed => {}
        }
        drop(foreground);
        assert!(receiver.await.is_err());
    }

    #[test]
    fn skill_bundle_materialize_completion_validates_manifest_and_directory_output() {
        use desk_agent_protocol::computer_use::{
            ComputerActionStepFact, FilePatchAction, MaterializedSkillBundleOutput, ObjectKind,
            ObjectRef,
        };

        let hash = "a".repeat(64);
        let action = ComputerActionKind::File(FilePatchAction::MaterializeSkillBundle {
            skill_id: "sk-1".into(),
            skill_name: "brand-kit".into(),
            version: 2,
            include_assets: true,
            paths: Vec::new(),
            bundle_sha256: hash.clone(),
            file_count: 3,
            asset_count: 1,
            total_bytes: 2048,
        });
        let future = desk_utils::datetime::rfc3339(
            jiff::Timestamp::now() + jiff::SignedDuration::from_secs(300),
        );
        let ok = ComputerActionCompleted {
            work_id: "1".into(),
            action_request_id: "req".into(),
            execution_generation: "gen".into(),
            result: ComputerActionResultClass::Verified,
            facts: vec![ComputerActionStepFact {
                index: 0,
                changed: true,
                verified: true,
                summary: "materialized".into(),
            }],
            message: None,
            output: Some(ComputerActionOutput::SkillBundleMaterialized(
                MaterializedSkillBundleOutput {
                    directory: ObjectRef {
                        token: "dir-tok".into(),
                        snapshot_id: "dir-snap".into(),
                        object_kind: ObjectKind::Directory,
                        expires_at: future,
                    },
                    subdirectory_name: ".skill-bundles/brand-kit-v2-abc".into(),
                    skill_name: "brand-kit".into(),
                    skill_version: 2,
                    bundle_sha256: hash.clone(),
                    file_count: 3,
                    asset_count: 1,
                    total_bytes: 2048,
                    sample_paths: vec!["SKILL.md".into()],
                },
            )),
        };
        validate_output(&action, "device", &ok).unwrap();

        let mut mismatch = ok.clone();
        if let Some(ComputerActionOutput::SkillBundleMaterialized(ref mut out)) = mismatch.output {
            out.bundle_sha256 = "b".repeat(64);
        }
        assert!(validate_output(&action, "device", &mismatch).is_err());

        let failed = ComputerActionCompleted {
            result: ComputerActionResultClass::Failed,
            facts: Vec::new(),
            output: None,
            ..ok
        };
        validate_output(&action, "device", &failed).unwrap();
    }
}
