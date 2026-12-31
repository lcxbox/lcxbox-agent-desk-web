//! Audited, fail-closed model seam shared by foreground and completion turns.

use crate::config::connection::DatabaseConnection;
use crate::model_dial::SignalModelSeam;
use desk_agent_protocol::{AgentError, AgentErrorKind, data_lineage::DestinationIdentity};
use desk_diagnose_core::{
    model_egress::ModelEgressPolicy,
    seam::{ModelRequest, ModelSeam, TurnSink},
};

use sha2::{Digest, Sha256};

mod scheduled;
pub(crate) use scheduled::FreshTaskModelContext;

fn transport_error(message: impl Into<String>) -> AgentError {
    AgentError {
        kind: AgentErrorKind::TransportError,
        message: message.into(),
        retryable: false,
        safe_for_model: true,
        error_code: None,
    }
}

pub(crate) struct MeteredModel {
    pub(crate) fresh_task: Option<FreshTaskModelContext>,
    pub(crate) inner: SignalModelSeam,
    pub(crate) db: DatabaseConnection,
    pub(crate) destination: DestinationIdentity,
    pub(crate) selected_source_tools: std::collections::BTreeSet<String>,
    pub(crate) export_authorization_id: String,
    pub(crate) permission_resume: bool,
    pub(crate) completed_compression_receipt: std::cell::RefCell<Option<String>>,
    pub(crate) model_call_ordinal: std::sync::atomic::AtomicU64,
    pub(crate) collaboration:
        Option<std::sync::Arc<crate::desktop_assistance::CollaborationTurnGuard>>,
}

impl MeteredModel {
    fn verify_collaboration_egress(&self) -> Result<(), AgentError> {
        let Some(collab) = self.collaboration.as_deref() else {
            return Ok(());
        };
        crate::desktop_assistance::global_desktop_assistance()
            .verify_checkpoint(
                desk_agent_protocol::desktop_assistance::CollaborationBindingCheckpoint::ModelEgress,
                &collab.binding,
                &collab.ctx.request_id,
                collab.frame_ref.as_ref(),
            )
            .map_err(|err| err.into_agent_error())
    }

    fn project_collaboration_request(
        &self,
        request: &ModelRequest,
    ) -> Result<Option<ModelRequest>, AgentError> {
        let Some(collab) = self.collaboration.as_deref() else {
            return Ok(None);
        };
        if !collab.has_ephemeral_frame() {
            return Ok(None);
        }
        let mut projected = request.clone();
        collab.project_model_request(&mut projected)?;
        Ok(Some(projected))
    }

    fn verify_collaboration_output(
        &self,
        turn: &desk_diagnose_core::chat::ModelTurn,
    ) -> Result<(), AgentError> {
        let Some(collab) = self.collaboration.as_deref() else {
            return Ok(());
        };
        let status = collab
            .frame_ref
            .as_ref()
            .and_then(|frame| {
                crate::desktop_assistance::global_desktop_assistance()
                    .frame_review_status(&frame.request_id)
            })
            .unwrap_or(desk_agent_data_store::main_request::FrameReviewStatus::Approved);
        match collab.delivery_control.evaluate_output(
            !turn.text.trim().is_empty(),
            !turn.tool_calls.is_empty(),
            status,
        ) {
            crate::desktop_assistance::DeliveryDecision::DeliverDirect => Ok(()),
            crate::desktop_assistance::DeliveryDecision::HoldForReview => Err(AgentError {
                kind: AgentErrorKind::PermissionDenied,
                message: "collaboration output is pending safety review".into(),
                retryable: false,
                safe_for_model: false,
                error_code: Some(desk_utils::error::DeskErrorCode::PRECONDITION_FAILED.code()),
            }),
            crate::desktop_assistance::DeliveryDecision::Block => Err(AgentError {
                kind: AgentErrorKind::PermissionDenied,
                message: "collaboration output blocked by safety policy".into(),
                retryable: false,
                safe_for_model: false,
                error_code: Some(desk_utils::error::DeskErrorCode::AI_CONTENT_BLOCKED.code()),
            }),
        }
    }
}

#[async_trait::async_trait(?Send)]
impl ModelSeam for MeteredModel {
    fn supports_image_input(&self) -> bool {
        self.inner.supports_image_input()
    }
    fn native_batch_tokens(&self, request: &ModelRequest) -> Option<usize> {
        self.inner.native_batch_tokens(request)
    }

    fn prepare_request(
        &self,
        request: &ModelRequest,
    ) -> Result<Option<desk_diagnose_core::model_preparation::ModelRequestPreparation>, AgentError>
    {
        let projected = self.project_collaboration_request(request)?;
        let request = projected.as_ref().unwrap_or(request);
        let policy = self
            .model_egress_policy()?
            .ok_or_else(|| transport_error("AI agent model egress policy is unavailable"))?;
        let authorized = policy
            .for_request(request)
            .map_err(|error| error.agent_error())?
            .authorize_request(request.clone())
            .map_err(|error| {
                log::warn!("[ai-agent] model egress denied: {error}");
                error.agent_error()
            })?;
        self.inner.prepare_request(&authorized.request)
    }
    fn context_planning_options(
        &self,
    ) -> desk_diagnose_core::model_context::ContextPlanningOptions {
        self.inner.context_planning_options()
    }

    fn observation_context(
        &self,
        use_case: desk_diagnose_core::model_profile::ModelUseCase,
        origin: desk_diagnose_core::model_observability::Origin,
    ) -> Option<desk_diagnose_core::model_observability::ObservationContext> {
        self.inner.observation_context(use_case, origin)
    }
    fn submit_deferred_observation(
        &self,
        _session: &desk_diagnose_core::session::PersistedAgentSession,
        event: desk_diagnose_core::model_observability::ObservationEvent,
    ) {
        crate::model_metrics::runtime::submit(event);
    }
    fn model_output_token_limit(&self, request: &ModelRequest) -> Result<i64, AgentError> {
        self.inner.model_output_token_limit(request)
    }
    fn model_input_token_upper_bound(
        &self,
        request: &ModelRequest,
    ) -> Result<Option<u64>, AgentError> {
        let projected = self.project_collaboration_request(request)?;
        let request = projected.as_ref().unwrap_or(request);
        let policy = self
            .model_egress_policy()?
            .ok_or_else(|| transport_error("AI agent model egress policy is unavailable"))?;
        let authorized = policy
            .for_request(request)
            .map_err(|error| error.agent_error())?
            .authorize_request(request.clone())
            .map_err(|error| {
                log::warn!("[ai-agent] model egress denied: {error}");
                error.agent_error()
            })?;
        self.inner
            .model_input_token_upper_bound(&authorized.request)
    }
    fn context_compression_provenance(
        &self,
        turn_id: &str,
        created_at: &str,
    ) -> Result<desk_diagnose_core::model_context::CompressorProvenanceV1, AgentError> {
        let receipt = self.completed_compression_receipt.borrow();
        let receipt = receipt
            .as_ref()
            .ok_or_else(|| transport_error("compression receipt has not completed"))?;
        let mut provenance = self
            .inner
            .context_compression_provenance(turn_id, created_at)?;
        provenance.provider_call_key = format!("{:x}", Sha256::digest(receipt.as_bytes()));
        Ok(provenance)
    }
    fn model_egress_policy(&self) -> Result<Option<ModelEgressPolicy>, AgentError> {
        let now_unix_ms = u64::try_from(jiff::Timestamp::now().as_millisecond())
            .map_err(|_| transport_error("system clock predates the Unix epoch"))?;
        Ok(Some(ModelEgressPolicy {
            destination: self.destination.clone(),
            selected_source_tools: self.selected_source_tools.clone(),
            export_authorization_id: self.export_authorization_id.clone(),
            now_unix_ms,
            byte_cap: desk_diagnose_core::sink_authorizer::MAX_SINK_BYTES,
            permission_resume: self.permission_resume,
        }))
    }

    async fn issue_supplements(
        &self,
        session: &desk_diagnose_core::session::PersistedAgentSession,
    ) -> Result<Vec<desk_diagnose_core::chat::ChatMessage>, AgentError> {
        desk_agent_data_store::issue_events::supplements::model_material_on(
            &self.db,
            session,
            &self.destination,
            jiff::Timestamp::now().as_millisecond(),
        )
        .await
        .map_err(|error| error.into_agent_error())
    }

    async fn context_policy(
        &self,
        requirements: desk_diagnose_core::model_capability::ModelRequirements,
    ) -> Result<desk_diagnose_core::model_context::PinnedContextPolicy, AgentError> {
        self.inner.context_policy(requirements).await
    }

    fn on_context_compression_format_issue(
        &self,
        generation: u32,
        attempt: u32,
        issue: desk_diagnose_core::model_context::SummaryFormatIssue,
        output_bytes: usize,
        had_code_fence: bool,
        detail: &str,
    ) {
        log::warn!(
            "[ai-agent] context compression format issue: generation={}, attempt={}, issue={}, output_bytes={}, had_code_fence={}, detail={}",
            generation,
            attempt,
            issue.as_str(),
            output_bytes,
            had_code_fence,
            detail
        );
    }

    fn collects_projection_metrics(&self) -> bool {
        log::log_enabled!(log::Level::Debug)
    }

    fn on_model_request_projected(
        &self,
        metrics: desk_diagnose_core::seam::ModelRequestProjectionMetrics,
    ) {
        log::debug!(
            "[ai-agent] model projection static_bytes={} runtime_bytes={} definition_revision={} messages={} message_json_bytes={} tools={} tool_json_bytes={} registry={} ready={} permission_candidates={} catalog_bytes={} index_bytes={} detail_bytes={} conversation_messages={} session_snapshot_bytes={} attachments={} permission_requests={} pending_work={}",
            metrics.static_instruction_bytes,
            metrics.runtime_context_bytes,
            metrics.definition_revision,
            metrics.message_count,
            metrics.message_json_bytes,
            metrics.advertised_tool_count,
            metrics.advertised_tool_json_bytes,
            metrics.capability_registry_count,
            metrics.runtime_ready_count,
            metrics.permission_candidate_count,
            metrics.capability_catalog_utf8_bytes,
            metrics.capability_index_utf8_bytes,
            metrics.loaded_capability_detail_utf8_bytes,
            metrics.conversation_message_count,
            metrics.session_snapshot_json_bytes,
            metrics.context_attachment_count,
            metrics.permission_request_count,
            metrics.pending_work_trigger_count,
        );
    }

    async fn call(
        &self,
        request: ModelRequest,
        sink: &mut dyn TurnSink,
    ) -> Result<desk_diagnose_core::chat::ModelTurn, AgentError> {
        let mut request = Box::new(request);
        if request.observation.is_none() {
            request.observation = self.observation_context(
                request.use_case,
                desk_diagnose_core::model_observability::Origin::Unknown,
            );
        }
        let observation = request.observation.clone();
        let mut preflight =
            desk_diagnose_core::model_observability::PreflightObservation::new(observation.clone());
        preflight.reason(desk_diagnose_core::model_observability::NotStartedReason::Permission);
        request.validate_delegation_call()?;
        let is_compression =
            request.use_case == desk_diagnose_core::model_profile::ModelUseCase::ContextCompression;
        if is_compression {
            *self.completed_compression_receipt.borrow_mut() = None;
        }
        preflight.reason(desk_diagnose_core::model_observability::NotStartedReason::Admission);
        request.timing.step("admission");
        let permit =
            desk_diagnose_core::future::boxed(|| async {
                tokio::select! {
                    biased;
                    permit=self.inner.acquire_admission()=>permit,
                    _=desk_agent_data_store::main_request::steering::wait_for_adjustment()=>Err(desk_agent_data_store::main_request::steering::interrupted()),
                }
            })
                .await
                .inspect_err(|error| {
                    if error.kind == AgentErrorKind::Cancelled {
                        preflight.reason(
                            desk_diagnose_core::model_observability::NotStartedReason::Cancelled,
                        );
                    }
                })?;
        preflight.reason(desk_diagnose_core::model_observability::NotStartedReason::Permission);
        request.timing.step("authorize");
        self.verify_collaboration_egress()?;
        if let Some(collab) = self.collaboration.as_deref() {
            collab.project_model_request(&mut request)?;
        }
        let policy = self
            .model_egress_policy()?
            .ok_or_else(|| transport_error("AI agent model egress policy is unavailable"))?;
        let policy = policy
            .for_request(&request)
            .map_err(|error| error.agent_error())?;
        let authorized = Box::new(policy.authorize_request(*request).map_err(|error| {
            log::warn!("[ai-agent] model egress denied: {error}");
            error.agent_error()
        })?);
        authorized.request.timing.step("verify");
        let prepared_dispatch = self
            .inner
            .prepare_dispatch(&authorized.request, Some(&mut preflight))?;
        authorized.request.timing.step("identity");
        let model_call_ordinal = self
            .model_call_ordinal
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            .saturating_add(1);
        let physical_identity = if let Some(identity) =
            desk_diagnose_core::conversation_title::call_identity(&authorized.request)
        {
            format!("title:{identity}")
        } else {
            authorized.request.delegation_call.as_ref().map_or_else(
                || {
                    authorized
                        .request
                        .compression_identity
                        .as_ref()
                        .map_or_else(
                            || format!("ordinal:{model_call_ordinal}"),
                            |identity| format!("compression:{identity}"),
                        )
                },
                |reservation| format!("delegation:{}", reservation.reservation_id),
            )
        };
        let ordinary_receipt_id = format!(
            "model-egress-{:x}",
            Sha256::digest(
                format!("{}:{physical_identity}", policy.export_authorization_id).as_bytes(),
            )
        );
        let egress_store = crate::model_egress_store::SignalModelEgressStore::new(self.db.clone());
        preflight.reason(desk_diagnose_core::model_observability::NotStartedReason::Unknown);
        let dispatch = desk_diagnose_core::future::boxed(|| async {
            self.record_dispatch(
                &authorized,
                &prepared_dispatch,
                model_call_ordinal,
                ordinary_receipt_id,
                &policy.export_authorization_id,
            )
            .await
        })
        .await
        .map_err(|error| {
            preflight.reason(match &error {
                desk_diagnose_core::schedule::model_admission::ModelAdmissionError::BudgetExceeded => desk_diagnose_core::model_observability::NotStartedReason::Budget,
                desk_diagnose_core::schedule::model_admission::ModelAdmissionError::AgentDataChanged => desk_diagnose_core::model_observability::NotStartedReason::Permission,
                desk_diagnose_core::schedule::model_admission::ModelAdmissionError::Backend(_) => desk_diagnose_core::model_observability::NotStartedReason::Unknown,
            });
            error.into_agent_error(|error| {
                log::warn!("[ai-agent] failed to persist model egress: {error}");
                AgentError {
                    kind: AgentErrorKind::Internal,
                    message: "The AI model request could not be audited safely.".into(),
                    retryable: false,
                    safe_for_model: true,
                    error_code: None,
                }
            })
        })?;
        authorized.request.timing.step("post_commit");
        desk_agent_data_store::main_request::steering::stream::dispatched(
            authorized.request.use_case,
        );
        let receipt_id = dispatch.receipt_id;
        log::info!(
            "[ai-agent] authorized model egress receipt_id={} destination={:?} envelopes={:?} total_bytes={}",
            receipt_id,
            authorized.audit.destination,
            authorized.audit.envelope_ids,
            authorized.audit.total_bytes
        );
        let delegated = authorized.request.delegation_call.is_some();
        let compression_identity = authorized.request.compression_identity.clone();
        let (mut turn, rejection) = match desk_diagnose_core::future::boxed(|| async {
            tokio::select! {
                biased;
                result=self.inner
                .call_for_settlement_prepared(
                    &authorized.request,
                    prepared_dispatch,
                    sink,
                    permit,
                    dispatch.agent_data_deadline,
                ) => result,
                _=desk_agent_data_store::main_request::steering::wait_for_adjustment() => Err(desk_agent_data_store::main_request::steering::interrupted()),
            }
        })
        .await
        {
            Ok(turn) => turn,
            Err(error) => {
                if let Err(audit_error) = desk_diagnose_core::future::boxed(|| async {
                    egress_store.mark_failed(&receipt_id).await
                })
                .await
                {
                    log::warn!(
                        "[ai-agent] failed to close rejected model egress receipt_id={receipt_id}: {audit_error}"
                    );
                }
                return Err(error);
            }
        };
        desk_diagnose_core::model_input::lenient::normalize_model_turn(
            &mut turn,
            &authorized.request,
        );
        if let Some(context) = &mut turn.provider_meta.context_observation {
            context.call_id = receipt_id.clone();
        }
        desk_diagnose_core::future::boxed(|| async {
            egress_store
                .record_terminal_usage(
                    &receipt_id,
                    &turn.usage,
                    turn.provider_meta.context_observation.as_ref(),
                )
                .await
        })
        .await
        .map_err(|error| {
            log::warn!(
                "[ai-agent] model usage write failed: receipt_id={receipt_id}, error={error}"
            );
            transport_error("The AI model usage could not be recorded safely.")
        })?;
        desk_diagnose_core::future::boxed(|| async {
            self.settle_task_dispatch(
                model_call_ordinal,
                compression_identity.as_deref(),
                &turn.usage,
                delegated,
            )
            .await
        })
        .await?;
        if (turn.text.trim().is_empty() && turn.tool_calls.is_empty())
            || (self.inner.is_responses()
                && turn.stop_reason == desk_diagnose_core::chat::StopReason::MaxTokens)
        {
            // Reject unusable output after recording actual usage. Only empty
            // turns return to the agent loop's bounded empty-EndTurn recovery.
            desk_diagnose_core::future::boxed(|| async { egress_store
                .mark_failed(&receipt_id)
                .await }).await
                .map_err(|error| {
                    log::warn!(
                        "[ai-agent] failed to close unusable model egress receipt_id={receipt_id}: {error}"
                    );
                    AgentError {
                        kind: AgentErrorKind::Internal,
                        message: "The AI model response could not be audited safely.".into(),
                        retryable: false,
                        safe_for_model: true,
                        error_code: None,
                    }
                })?;
            crate::agent_runtime::record_metered(observation.as_ref());

            return rejection.map_or(Ok(turn), Err);
        }
        // A provider call may outlive an ephemeral input that was valid at
        // dispatch. Re-evaluate retention against the completion clock before
        // accepting the model output or allowing any requested tool call to
        // execute. The egress projector already removes historical inputs that
        // lack bounded model-call headroom; this completion check is the final
        // fail-closed guard for current-turn observations.
        let completion_unix_ms = u64::try_from(jiff::Timestamp::now().as_millisecond())
            .map_err(|_| transport_error("system clock predates the Unix epoch"))?;
        let completion_policy = ModelEgressPolicy {
            now_unix_ms: completion_unix_ms,
            ..policy.clone()
        };
        let output_envelope = match completion_policy
            .derive_model_output_envelope(&turn, &authorized.input_envelopes)
        {
            Ok(envelope) => envelope,
            Err(error) => {
                log::warn!("[ai-agent] failed to label model output: {error}");
                if let Err(audit_error) = desk_diagnose_core::future::boxed(|| async {
                    egress_store.mark_failed(&receipt_id).await
                })
                .await
                {
                    log::warn!(
                        "[ai-agent] failed to close unlabeled model egress receipt_id={receipt_id}: {audit_error}"
                    );
                }
                return Err(AgentError {
                    kind: AgentErrorKind::Internal,
                    message: "The AI model output could not be labeled safely.".into(),
                    retryable: false,
                    safe_for_model: true,
                    error_code: None,
                });
            }
        };
        let acceptance = desk_diagnose_core::future::boxed(|| async {
            egress_store
                .mark_succeeded(&receipt_id, &output_envelope)
                .await
        })
        .await;
        if let Err(error) = acceptance {
            log::warn!(
                "[ai-agent] failed to complete model egress receipt_id={receipt_id}: {error}"
            );
            if matches!(&error, desk_diagnose_core::schedule::model_admission::ModelAdmissionError::AgentDataChanged) {
                // Actual usage remains recorded even when its output is rejected.
                let _ = desk_diagnose_core::future::boxed(|| async { egress_store.mark_failed(&receipt_id).await }).await;
            }
            crate::agent_runtime::record_metered(observation.as_ref());
            return Err(error.into_agent_error(|_| AgentError {
                kind: AgentErrorKind::Internal,
                message: "The AI model response could not be audited safely.".into(),
                retryable: false,
                safe_for_model: true,
                error_code: None,
            }));
        }
        if is_compression {
            *self.completed_compression_receipt.borrow_mut() = Some(receipt_id);
        }
        self.verify_collaboration_output(&turn)?;
        turn.provider_meta.data_envelope = Some(output_envelope);
        crate::agent_runtime::record_metered(observation.as_ref());
        Ok(turn)
    }
}

mod identity;
pub(crate) use identity::{ModelExportSource, model_export_id};

#[cfg(test)]
mod tests;
