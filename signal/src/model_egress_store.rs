//! Durable, metadata-only model-egress receipts for the OSS runtime.

use crate::config::connection::DatabaseConnection;
use desk_diagnose_core::sink_authorizer::SinkProjectionAudit;
#[cfg(test)]
use sea_orm::TransactionTrait;
use sea_orm::sea_query::Expr;
use sea_orm::{
    ActiveModelTrait, ColumnTrait, ConnectionTrait, DbErr, EntityTrait, QueryFilter, QuerySelect,
    Set,
};
use sha2::{Digest, Sha256};

use crate::agent_data_store::model_gate;
use crate::entity::model_egress_receipt;
use desk_diagnose_core::schedule::model_admission::ModelAdmissionError;

pub const STATE_DISPATCH_INTENT: &str = "dispatch_intent";
pub const STATE_SUCCEEDED: &str = "succeeded";
pub const STATE_FAILED: &str = "failed";

#[derive(Clone)]
pub struct SignalModelEgressStore {
    db: DatabaseConnection,
}

impl SignalModelEgressStore {
    pub(crate) async fn validate_control_on<
        C: sea_orm::ConnectionTrait + crate::config::ConfigConnection,
    >(
        db: &C,
        session: &desk_diagnose_core::session::PersistedAgentSession,
        call: &desk_diagnose_core::chat::ToolCall,
    ) -> Result<(), DbErr> {
        use sea_orm::QuerySelect;
        let invalid = || {
            DbErr::Custom("model control observation is unavailable; query the task again".into())
        };
        let caller =
            desk_diagnose_core::model_controls::caller(session, call).map_err(|_| invalid())?;
        let output = desk_diagnose_core::model_egress::model_output_message_envelope(caller)
            .map_err(|_| invalid())?;
        let rows = model_egress_receipt::Entity::find()
            .filter(
                model_egress_receipt::Column::ContextConversationId.eq(&session.conversation_id),
            )
            .filter(model_egress_receipt::Column::ModelOutputEnvelopeId.eq(&output.envelope_id))
            .filter(
                model_egress_receipt::Column::ModelOutputDigestSha256
                    .eq(output.content_sha256().unwrap_or_default()),
            )
            .limit(2)
            .all(db)
            .await?;
        let [row] = rows.as_slice() else {
            return Err(invalid());
        };
        let inputs = completed_inputs_on(db, row, output).await?;
        desk_diagnose_core::model_controls::current_binding(session, caller)
            .map_err(|_| invalid())?
            .validate_audit(&session.ui_references, call, &inputs)
            .map_err(|_| invalid())
    }

    pub fn new(db: DatabaseConnection) -> Self {
        Self { db }
    }

    #[cfg(test)]
    pub async fn link_context_dispatch(
        &self,
        receipt_id: &str,
        conversation_id: &str,
    ) -> Result<(), DbErr> {
        Self::link_context_dispatch_on(&self.db, receipt_id, conversation_id, false).await
    }

    pub(crate) async fn link_context_dispatch_on<C: ConnectionTrait>(
        db: &C,
        receipt_id: &str,
        conversation_id: &str,
        isolated: bool,
    ) -> Result<(), DbErr> {
        let changed = model_egress_receipt::Entity::update_many()
            .set(model_egress_receipt::ActiveModel {
                context_conversation_id: Set(Some(conversation_id.into())),
                context_isolated: Set(isolated),
                ..Default::default()
            })
            .filter(model_egress_receipt::Column::ReceiptId.eq(receipt_id))
            .filter(model_egress_receipt::Column::ContextConversationId.is_null())
            .exec(db)
            .await?;
        if changed.rows_affected != 1 {
            return Err(DbErr::Custom(
                "model context dispatch identity changed".into(),
            ));
        }
        Ok(())
    }

    /// Some(None) means the latest planning dispatch has no trustworthy terminal
    /// observation. Isolated publication does not replace planning context.
    pub async fn latest_context(
        &self,
        conversation_id: &str,
    ) -> Result<
        Option<Option<desk_diagnose_core::thinking_context::ProviderContextObservation>>,
        DbErr,
    > {
        use sea_orm::QueryOrder;
        let row = model_egress_receipt::Entity::find()
            .filter(model_egress_receipt::Column::ContextConversationId.eq(conversation_id))
            .filter(model_egress_receipt::Column::ContextIsolated.eq(false))
            .order_by_desc(model_egress_receipt::Column::AuthorizedAt)
            .order_by_desc(model_egress_receipt::Column::ModelCallOrdinal)
            .one(&self.db)
            .await?;
        row.map(|row| {
            row.provider_context_observation_json
                .as_deref()
                .map(serde_json::from_str)
                .transpose()
                .map_err(|_| DbErr::Custom("invalid stored model context observation".into()))
        })
        .transpose()
    }

    /// Persist the exact authorizer projection before any provider I/O. Failure
    /// is fail-closed: the caller must not dispatch a request without a receipt.
    #[cfg(test)]
    pub async fn record_dispatch_intent(
        &self,
        receipt_id: String,
        export_authorization_id: String,
        model_call_ordinal: u64,
        audit: &SinkProjectionAudit,
        inputs: &[desk_agent_protocol::data_lineage::DataEnvelope],
    ) -> Result<model_egress_receipt::Model, DbErr> {
        let txn =
            crate::db::begin_write(&self.db, crate::entity::model_egress_receipt::Entity).await?;
        let row = Self::record_dispatch_intent_on(
            &txn,
            receipt_id,
            export_authorization_id,
            model_call_ordinal,
            audit,
            inputs,
        )
        .await?;
        txn.commit().await?;
        Ok(row)
    }

    /// Join task authority and budget admission without committing independently.
    /// A receipt permits no I/O until the caller commits all admission checks.
    /// Roll back on error; duplicate receipt identities must never dispatch again.
    #[cfg(test)]
    pub async fn record_dispatch_intent_on(
        txn: &crate::config::connection::DatabaseTransaction,
        receipt_id: String,
        export_authorization_id: String,
        model_call_ordinal: u64,
        audit: &SinkProjectionAudit,
        inputs: &[desk_agent_protocol::data_lineage::DataEnvelope],
    ) -> Result<model_egress_receipt::Model, DbErr> {
        let input_snapshot =
            desk_diagnose_core::model_egress::NativeModelInputSnapshot::capture(audit, inputs)
                .map_err(|_| DbErr::Custom("invalid native input snapshot".into()))?;
        Self::record_snapshot_intent_on(
            txn,
            receipt_id,
            export_authorization_id,
            model_call_ordinal,
            &input_snapshot,
        )
        .await
    }

    /// The actual authorizer supplies original export labels and transformations
    /// along with the audited inputs. Join the caller's native dispatch transaction.
    pub async fn record_snapshot_intent_on(
        txn: &crate::config::connection::DatabaseTransaction,
        receipt_id: String,
        export_authorization_id: String,
        model_call_ordinal: u64,
        input_snapshot: &desk_diagnose_core::model_egress::NativeModelInputSnapshot,
    ) -> Result<model_egress_receipt::Model, DbErr> {
        Self::record_timed_snapshot_intent_on(
            txn,
            receipt_id,
            export_authorization_id,
            model_call_ordinal,
            input_snapshot,
            &Default::default(),
        )
        .await
    }

    pub(crate) async fn record_timed_snapshot_intent_on(
        txn: &crate::config::connection::DatabaseTransaction,
        receipt_id: String,
        export_authorization_id: String,
        model_call_ordinal: u64,
        input_snapshot: &desk_diagnose_core::model_egress::NativeModelInputSnapshot,
        timing: &desk_diagnose_core::request_timing::RequestTiming,
    ) -> Result<model_egress_receipt::Model, DbErr> {
        timing.step("snapshot_encode");
        let audit = input_snapshot
            .audit()
            .map_err(|_| DbErr::Custom("invalid native input snapshot".into()))?;
        input_snapshot
            .validate_export_authorization(&export_authorization_id)
            .map_err(|_| DbErr::Custom("invalid native export binding".into()))?;
        let inputs = &input_snapshot.envelopes;
        let input_lineage =
            desk_diagnose_core::model_egress::project_model_input_lineage(&audit, inputs)
                .map_err(|_| DbErr::Custom("invalid model input lineage".into()))?;
        desk_diagnose_core::model_egress::sink_metadata_sha256(&(
            &audit.destination,
            &audit.envelope_ids,
            &input_lineage,
            &input_snapshot,
            audit.total_bytes,
        ))
        .map_err(|_| DbErr::Custom("model lineage metadata limit".into()))?;
        let input_lineage_json = serde_json::to_string(&input_lineage)
            .map_err(|_| DbErr::Custom("invalid model input lineage".into()))?;
        let input_snapshot_json = serde_json::to_string(&input_snapshot)
            .map_err(|_| DbErr::Custom("invalid native input snapshot encoding".into()))?;
        let destination_json = serde_json::to_string(&audit.destination)
            .map_err(|error| DbErr::Custom(format!("encode model destination: {error}")))?;
        let envelope_ids_json = serde_json::to_string(&audit.envelope_ids)
            .map_err(|error| DbErr::Custom(format!("encode egress envelope ids: {error}")))?;
        let total_bytes = i64::try_from(audit.total_bytes)
            .map_err(|_| DbErr::Custom("model egress byte count exceeds i64".into()))?;
        let ordinal = i32::try_from(model_call_ordinal)
            .map_err(|_| DbErr::Custom("model call ordinal exceeds i32".into()))?;
        let now = desk_agent_data_store::datetime::utc_now();
        timing.step("receipt_insert");
        model_egress_receipt::ActiveModel {
            receipt_id: Set(receipt_id),
            export_authorization_id: Set(export_authorization_id),
            model_call_ordinal: Set(ordinal),
            destination_json: Set(destination_json),
            envelope_ids_json: Set(envelope_ids_json),
            input_lineage_json: Set(input_lineage_json),
            input_snapshot_json: Set(input_snapshot_json),
            agent_source_set_json: Set(None),

            total_bytes: Set(total_bytes),
            state: Set(STATE_DISPATCH_INTENT.into()),
            model_output_envelope_id: Set(None),
            model_output_digest_sha256: Set(None),
            model_output_label_sha256: Set(None),
            authorized_at: Set(now),
            completed_at: Set(None),
            provider_context_observation_json: Set(None),
            context_conversation_id: Set(None),
            context_isolated: Set(false),
            usage_json: Set(None),
            usage_recorded_at: Set(None),
        }
        .insert(txn)
        .await
    }

    /// Record the provider's normalized terminal usage before interpreting output.
    /// Missing counters stay missing. Replays may only repeat the exact same usage.
    pub async fn record_terminal_usage(
        &self,
        receipt_id: &str,
        usage: &desk_diagnose_core::chat::TokenUsage,
        context: Option<&desk_diagnose_core::thinking_context::ProviderContextObservation>,
    ) -> Result<(), DbErr> {
        let encoded = serde_json::to_string(usage)
            .map_err(|_| DbErr::Custom("model usage could not be encoded".into()))?;
        let context_json = context
            .map(serde_json::to_string)
            .transpose()
            .map_err(|_| DbErr::Custom("model context observation could not be encoded".into()))?;
        let changed = model_egress_receipt::Entity::update_many()
            .set(model_egress_receipt::ActiveModel {
                provider_context_observation_json: Set(context_json.clone()),
                usage_json: Set(Some(encoded.clone())),
                usage_recorded_at: Set(Some(desk_agent_data_store::datetime::utc_now())),
                ..Default::default()
            })
            .filter(model_egress_receipt::Column::ReceiptId.eq(receipt_id))
            .filter(model_egress_receipt::Column::UsageJson.is_null())
            .exec(&self.db)
            .await?;
        if changed.rows_affected == 1 {
            return Ok(());
        }
        let row = model_egress_receipt::Entity::find_by_id(receipt_id)
            .one(&self.db)
            .await?
            .ok_or_else(|| DbErr::Custom("model usage receipt is missing".into()))?;
        if row.usage_json.as_deref() != Some(encoded.as_str())
            || row.provider_context_observation_json != context_json
        {
            return Err(DbErr::Custom(
                "model usage receipt cannot be replaced".into(),
            ));
        }
        Ok(())
    }

    pub(crate) async fn mark_succeeded(
        &self,
        receipt_id: &str,
        output: &desk_agent_protocol::data_lineage::DataEnvelope,
    ) -> Result<(), ModelAdmissionError<DbErr>> {
        let acceptance_started = std::time::Instant::now();
        let txn =
            crate::db::begin_write(&self.db, crate::entity::model_egress_receipt::Entity).await?;
        let source_hint = model_egress_receipt::Entity::find_by_id(receipt_id)
            .select_only()
            .column(model_egress_receipt::Column::State)
            .column(model_egress_receipt::Column::AgentSourceSetJson)
            .into_tuple::<(String, Option<String>)>()
            .one(&txn)
            .await?
            .filter(|(state, _)| state == STATE_DISPATCH_INTENT)
            .and_then(|(_, sources)| sources);
        let source_fence = desk_diagnose_core::future::boxed(|| {
            model_gate::output::prepare_on(&txn, source_hint.as_deref())
        })
        .await
        .map_err(model_gate::admission_error)?;
        txn.mark_phase("source_fence");
        let row = model_egress_receipt::Entity::find_by_id(receipt_id)
            .one(&txn)
            .await?
            .ok_or_else(|| DbErr::Custom("model egress receipt missing".into()))?;
        let invalid = || DbErr::Custom("invalid model output lineage".into());
        let output_label_sha256 =
            desk_diagnose_core::model_egress::model_output_label_sha256(output)
                .map_err(|_| invalid())?;
        if row.state == STATE_SUCCEEDED {
            // An accepted output is immutable historical evidence. Replaying
            // it neither reopens current sources nor republishes an archive.
            if row.completed_at.is_none_or(|at| at < row.authorized_at)
                || row.model_output_envelope_id.as_deref() != Some(output.envelope_id.as_str())
                || row.model_output_digest_sha256.as_deref() != output.content_sha256()
                || row.model_output_label_sha256.as_deref() != Some(output_label_sha256.as_str())
            {
                return Err(ModelAdmissionError::AgentDataChanged);
            }
            return txn.commit().await.map_err(Into::into);
        }
        let decoded = Box::new(DecodedReceipt::decode(&row)?);
        desk_diagnose_core::model_egress::validate_model_output_lineage(
            &decoded.audit,
            &decoded.inputs,
            output,
        )
        .map_err(|_| invalid())?;
        let deadline = desk_diagnose_core::future::boxed(|| {
            model_gate::output::validate_on(&txn, source_fence.as_deref(), &row, Some(&decoded))
        })
        .await
        .map_err(model_gate::admission_error)?;
        txn.mark_phase("validated");
        let completed_at = desk_agent_data_store::datetime::utc_now();
        let pending_archive = desk_diagnose_core::future::boxed(|| {
            model_gate::output::archive_on(
                &txn,
                source_fence.as_deref(),
                &row,
                output,
                completed_at.timestamp_millis() as u64,
                Some(&decoded),
            )
        })
        .await
        .map_err(model_gate::admission_error)?;
        if deadline.is_some_and(|until| until <= jiff::Timestamp::now().as_millisecond() as u64) {
            log::warn!(
                "[agent-output] deadline elapsed: phase=archive, receipt_id={receipt_id}, elapsed_ms={}",
                acceptance_started.elapsed().as_millis()
            );
            return Err(ModelAdmissionError::AgentDataChanged);
        }
        txn.mark_phase("archive_prepared");
        let expected_sources = match &row.agent_source_set_json {
            Some(raw) => model_egress_receipt::Column::AgentSourceSetJson.eq(raw.clone()),
            None => model_egress_receipt::Column::AgentSourceSetJson.is_null(),
        };
        let expected_context = match &row.context_conversation_id {
            Some(id) => model_egress_receipt::Column::ContextConversationId.eq(id.clone()),
            None => model_egress_receipt::Column::ContextConversationId.is_null(),
        };
        // The archive written below becomes the only copy of these growing lists.
        let accepted_lists = |value: &str| {
            Expr::value(if row.agent_source_set_json.is_some() {
                String::new()
            } else {
                value.to_owned()
            })
        };
        let result = model_egress_receipt::Entity::update_many()
            .col_expr(
                model_egress_receipt::Column::EnvelopeIdsJson,
                accepted_lists(&row.envelope_ids_json),
            )
            .col_expr(
                model_egress_receipt::Column::InputLineageJson,
                accepted_lists(&row.input_lineage_json),
            )
            .col_expr(
                model_egress_receipt::Column::InputSnapshotJson,
                accepted_lists(&row.input_snapshot_json),
            )
            .col_expr(
                model_egress_receipt::Column::State,
                Expr::value(STATE_SUCCEEDED),
            )
            .col_expr(
                model_egress_receipt::Column::ModelOutputEnvelopeId,
                Expr::value(Some(output.envelope_id.clone())),
            )
            .col_expr(
                model_egress_receipt::Column::ModelOutputDigestSha256,
                Expr::value(output.content_sha256().map(str::to_owned)),
            )
            .col_expr(
                model_egress_receipt::Column::ModelOutputLabelSha256,
                Expr::value(Some(output_label_sha256)),
            )
            .col_expr(
                model_egress_receipt::Column::CompletedAt,
                Expr::value(Some(completed_at)),
            )
            .filter(model_egress_receipt::Column::ReceiptId.eq(receipt_id))
            .filter(model_egress_receipt::Column::State.eq(STATE_DISPATCH_INTENT))
            .filter(model_egress_receipt::Column::CompletedAt.is_null())
            .filter(model_egress_receipt::Column::ModelOutputEnvelopeId.is_null())
            .filter(model_egress_receipt::Column::ModelOutputDigestSha256.is_null())
            .filter(model_egress_receipt::Column::ModelOutputLabelSha256.is_null())
            .filter(
                model_egress_receipt::Column::ExportAuthorizationId.eq(row.export_authorization_id),
            )
            .filter(model_egress_receipt::Column::AuthorizedAt.eq(row.authorized_at))
            .filter(expected_sources)
            .filter(expected_context)
            .exec(&txn)
            .await?;
        ensure_single_update(result.rows_affected, "complete successful model egress")?;
        txn.mark_phase("receipt_updated");
        if deadline.is_some_and(|until| until <= jiff::Timestamp::now().as_millisecond() as u64) {
            log::warn!(
                "[agent-output] deadline elapsed: phase=native_write, receipt_id={receipt_id}, elapsed_ms={}",
                acceptance_started.elapsed().as_millis()
            );
            return Err(ModelAdmissionError::AgentDataChanged);
        }
        if let Some(pending) = pending_archive {
            desk_diagnose_core::future::boxed(|| pending.finalize_on())
                .await
                .map_err(model_gate::admission_error)?;
        }

        if deadline.is_some_and(|until| until <= jiff::Timestamp::now().as_millisecond() as u64) {
            log::warn!(
                "[agent-output] deadline elapsed: phase=archive_commit, receipt_id={receipt_id}, elapsed_ms={}",
                acceptance_started.elapsed().as_millis()
            );
            return Err(ModelAdmissionError::AgentDataChanged);
        }
        txn.mark_phase("archive_written");
        log::info!(
            "[turn-timing] accepted model output: receipt_id={receipt_id}, elapsed_ms={}",
            acceptance_started.elapsed().as_millis()
        );
        txn.commit().await.map_err(Into::into)
    }

    /// The caller authenticates its owner-bound native source context. This is
    /// historical evidence, never current source
    /// access, task authority or permission to repeat a model dispatch.
    pub(crate) async fn read_context_output_on<C: sea_orm::ConnectionTrait>(
        db: &C,
        conversation: &str,
        output: &desk_agent_protocol::data_lineage::DataEnvelope,
    ) -> Result<desk_diagnose_core::model_egress::NativeModelOutputSources, DbErr> {
        Self::read_context_output_reusing_on(db, conversation, output, None).await
    }

    pub(crate) async fn read_context_output_reusing_on<C: sea_orm::ConnectionTrait>(
        db: &C,
        conversation: &str,
        output: &desk_agent_protocol::data_lineage::DataEnvelope,
        known: Option<&crate::agent_data_store::StoredOutput>,
    ) -> Result<desk_diagnose_core::model_egress::NativeModelOutputSources, DbErr> {
        Self::read_context_output_with_archive_on(db, conversation, output, known)
            .await
            .map(|(sources, _)| sources)
    }

    pub(crate) async fn read_context_output_with_archive_on<C: sea_orm::ConnectionTrait>(
        db: &C,
        conversation: &str,
        output: &desk_agent_protocol::data_lineage::DataEnvelope,
        known: Option<&crate::agent_data_store::StoredOutput>,
    ) -> Result<
        (
            desk_diagnose_core::model_egress::NativeModelOutputSources,
            Option<crate::agent_data_store::StoredOutput>,
        ),
        DbErr,
    > {
        use sea_orm::QuerySelect;
        let invalid = || DbErr::Custom("original accepted model output is unavailable".into());
        let rows = model_egress_receipt::Entity::find()
            .filter(model_egress_receipt::Column::ContextConversationId.eq(conversation))
            .filter(model_egress_receipt::Column::ModelOutputEnvelopeId.eq(&output.envelope_id))
            .filter(
                model_egress_receipt::Column::ModelOutputDigestSha256
                    .eq(output.content_sha256().unwrap_or_default()),
            )
            .limit(2)
            .all(db)
            .await?;
        if rows.len() > 1 {
            return Err(invalid());
        }
        if let Some(row) = rows.first() {
            let archive = if row.agent_source_set_json.is_some() {
                let stored = crate::agent_data_store::find_output_reusing_on(
                    db,
                    conversation,
                    output,
                    known,
                )
                .await
                .map_err(|_| invalid())?
                .ok_or_else(invalid)?;
                let sources = context_sources_from_row(
                    row,
                    conversation,
                    output,
                    Some(&stored.proof.sources),
                )?;
                if stored.proof.sources != sources || row.agent_source_set_json.as_deref()
                    .map(desk_diagnose_core::ai_agent::native_export::AgentNativeSourceSet::decode).transpose().map_err(|_| invalid())?.as_ref()
                    != Some(&stored.proof.source_set) { return Err(invalid()); }
                return Ok((sources, Some(stored)));
            } else {
                None
            };
            return Ok((
                context_sources_from_row(row, conversation, output, None)?,
                archive,
            ));
        }
        let stored =
            crate::agent_data_store::find_output_reusing_on(db, conversation, output, known)
                .await
                .map_err(|_| invalid())?
                .ok_or_else(invalid)?;
        if let Some(row) =
            model_egress_receipt::Entity::find_by_id(&stored.proof.source_set.physical_call_id)
                .one(db)
                .await?
        {
            let sources =
                context_sources_from_row(&row, conversation, output, Some(&stored.proof.sources))?;
            if sources != stored.proof.sources
                || row
                    .agent_source_set_json
                    .as_deref()
                    .map(desk_diagnose_core::ai_agent::native_export::AgentNativeSourceSet::decode)
                    .transpose()
                    .map_err(|_| invalid())?
                    .as_ref()
                    != Some(&stored.proof.source_set)
            {
                return Err(invalid());
            }
        }
        Ok((stored.proof.sources.clone(), Some(stored)))
    }

    /// The caller authenticated this complete archive. A missing short-lived
    /// receipt grants no I/O; contradictory live data fails.
    pub(crate) async fn verify_retained_output_on<C: sea_orm::ConnectionTrait>(
        db: &C,
        set: &desk_diagnose_core::ai_agent::native_export::AgentNativeSourceSet,
        sources: &desk_diagnose_core::model_egress::NativeModelOutputSources,
        output: &desk_agent_protocol::data_lineage::DataEnvelope,
    ) -> Result<(), DbErr> {
        let invalid = || DbErr::Custom("retained native output provenance changed".into());
        sources.validate(output).map_err(|_| invalid())?;
        if let Some(row) =
            model_egress_receipt::Entity::find_by_id(&sources.evidence.physical_call_id)
                .one(db)
                .await?
            && (context_sources_from_row(
                &row,
                &sources.evidence.context_conversation_id,
                output,
                Some(sources),
            )? != *sources
                || row
                    .agent_source_set_json
                    .as_deref()
                    .map(desk_diagnose_core::ai_agent::native_export::AgentNativeSourceSet::decode)
                    .transpose()
                    .map_err(|_| invalid())?
                    .as_ref()
                    != Some(set))
        {
            return Err(invalid());
        }
        Ok(())
    }

    /// Batch check of accepted parent receipts in chunks of 256. Missing
    /// short-lived receipts are skipped; any contradictory live column fails.
    pub(crate) async fn verify_output_heads_on<C: sea_orm::ConnectionTrait>(
        db: &C,
        items: &[(
            &desk_agent_data_store::output_store::ArchiveHead,
            &desk_agent_protocol::data_lineage::DataEnvelope,
        )],
    ) -> Result<(), DbErr> {
        if items.is_empty() {
            return Ok(());
        }
        desk_diagnose_core::future::boxed(|| async move {
            use sea_orm::QuerySelect;
            #[derive(sea_orm::FromQueryResult)]
            struct ReceiptHead {
                receipt_id: String,
                state: String,
                context_conversation_id: Option<String>,
                model_output_envelope_id: Option<String>,
                model_output_digest_sha256: Option<String>,
                model_output_label_sha256: Option<String>,
                completed_at: Option<sea_orm::prelude::DateTimeUtc>,
            }
            let unique_ids: Vec<String> = items
                .iter()
                .map(|(head, _)| head.physical_call_id.as_str())
                .collect::<std::collections::BTreeSet<_>>()
                .into_iter()
                .map(str::to_owned)
                .collect();
            let mut by_id = std::collections::BTreeMap::new();
            for chunk in unique_ids.chunks(256) {
                let rows = model_egress_receipt::Entity::find()
                    .select_only()
                    .column(model_egress_receipt::Column::ReceiptId)
                    .column(model_egress_receipt::Column::State)
                    .column(model_egress_receipt::Column::ContextConversationId)
                    .column(model_egress_receipt::Column::ModelOutputEnvelopeId)
                    .column(model_egress_receipt::Column::ModelOutputDigestSha256)
                    .column(model_egress_receipt::Column::ModelOutputLabelSha256)
                    .column(model_egress_receipt::Column::CompletedAt)
                    .filter(model_egress_receipt::Column::ReceiptId.is_in(chunk.to_vec()))
                    .into_model::<ReceiptHead>()
                    .all(db)
                    .await?;
                for row in rows {
                    by_id.insert(row.receipt_id.clone(), row);
                }
            }
            for (head, _) in items {
                let Some(row) = by_id.get(&head.physical_call_id) else {
                    continue;
                };
                if row.state != STATE_SUCCEEDED
                    || row.context_conversation_id.as_ref() != Some(&head.conversation_id)
                    || row.model_output_envelope_id.as_ref() != Some(&head.output_envelope_id)
                    || row.model_output_digest_sha256.as_ref() != Some(&head.output_digest_sha256)
                    || row.model_output_label_sha256.as_ref() != Some(&head.output_label_sha256)
                    || row.completed_at.map(|at| at.timestamp_millis())
                        != Some(head.completed_at_ms)
                {
                    return Err(DbErr::Custom(
                        "retained native output provenance changed".into(),
                    ));
                }
            }
            Ok(())
        })
        .await
    }

    /// The export identity and ordinal must come from the owner-bound frozen
    /// session's model call, never from a client-provided output identifier.
    /// This returns historical source links, not permission to use or export data.
    pub async fn read_output_evidence_on<
        C: sea_orm::ConnectionTrait + crate::config::ConfigConnection,
    >(
        db: &C,
        receipt_id: &str,
        export_authorization_id: &str,
        ordinal: u64,
        message: &desk_diagnose_core::chat::ChatMessage,
    ) -> Result<Vec<desk_diagnose_core::model_egress::ModelInputLineage>, DbErr> {
        let invalid = || DbErr::Custom("invalid completed model output evidence".into());
        let row = model_egress_receipt::Entity::find_by_id(receipt_id)
            .one(db)
            .await?
            .ok_or_else(invalid)?;
        if export_authorization_id.trim().is_empty()
            || row.export_authorization_id != export_authorization_id
            || ordinal == 0
            || i32::try_from(ordinal).ok() != Some(row.model_call_ordinal)
            || row.state != STATE_SUCCEEDED
            || row.completed_at.is_none_or(|at| at < row.authorized_at)
        {
            return Err(invalid());
        }
        let output = desk_diagnose_core::model_egress::model_output_message_envelope(message)
            .map_err(|_| invalid())?;
        completed_inputs_on(db, &row, output).await
    }

    /// The export scope must be derived from the owner-bound original session.
    /// Compression stores the hash of its actual successful durable receipt ID.
    pub async fn read_compression_inputs_on<
        C: sea_orm::ConnectionTrait + crate::config::ConfigConnection,
    >(
        db: &C,
        export_authorization_id: &str,
        trace: &desk_diagnose_core::model_context::ContextSummaryDerivationV1,
    ) -> Result<Vec<desk_diagnose_core::model_egress::ModelInputLineage>, DbErr> {
        use sea_orm::QuerySelect;
        let invalid = || DbErr::Custom("invalid original compression model receipt".into());
        if export_authorization_id.trim().is_empty()
            || export_authorization_id != trace.export_authorization_id
        {
            return Err(invalid());
        }
        let output = &trace.model_output;
        let rows = model_egress_receipt::Entity::find()
            .filter(model_egress_receipt::Column::ExportAuthorizationId.eq(export_authorization_id))
            .filter(model_egress_receipt::Column::ModelOutputEnvelopeId.eq(&output.envelope_id))
            .filter(
                model_egress_receipt::Column::ModelOutputDigestSha256
                    .eq(output.content_sha256().unwrap_or_default()),
            )
            .limit(2)
            .all(db)
            .await?;
        if rows.len() != 1 {
            return Err(invalid());
        }
        let row = &rows[0];
        if trace.compressor.provider_call_key
            != format!("{:x}", Sha256::digest(row.receipt_id.as_bytes()))
        {
            return Err(invalid());
        }
        completed_inputs_on(db, row, output).await
    }

    pub async fn mark_failed(&self, receipt_id: &str) -> Result<(), DbErr> {
        let result = model_egress_receipt::Entity::update_many()
            .col_expr(
                model_egress_receipt::Column::State,
                Expr::value(STATE_FAILED),
            )
            .col_expr(
                model_egress_receipt::Column::CompletedAt,
                Expr::value(Some(desk_agent_data_store::datetime::utc_now())),
            )
            .filter(model_egress_receipt::Column::ReceiptId.eq(receipt_id))
            .filter(model_egress_receipt::Column::State.eq(STATE_DISPATCH_INTENT))
            .exec(&self.db)
            .await?;
        ensure_single_update(result.rows_affected, "complete failed model egress")
    }
}

fn context_sources_from_row(
    row: &model_egress_receipt::Model,
    conversation: &str,
    output: &desk_agent_protocol::data_lineage::DataEnvelope,
    archived: Option<&desk_diagnose_core::model_egress::NativeModelOutputSources>,
) -> Result<desk_diagnose_core::model_egress::NativeModelOutputSources, DbErr> {
    let invalid = || DbErr::Custom("invalid original accepted model output".into());
    if row.context_conversation_id.as_deref() != Some(conversation) {
        return Err(invalid());
    }
    let (audit, inputs, input_snapshot) = completed_output_parts(row, output, archived)?;
    let started = u64::try_from(row.authorized_at.timestamp_millis()).map_err(|_| invalid())?;
    let completed = u64::try_from(row.completed_at.ok_or_else(invalid)?.timestamp_millis())
        .map_err(|_| invalid())?;
    if let Some(archived) = archived {
        let evidence = &archived.evidence;
        if evidence.physical_call_id == row.receipt_id
            && evidence.context_conversation_id == conversation
            && evidence.model_export_authorization_id == row.export_authorization_id
            && evidence.destination == audit.destination
            && evidence.output_envelope_id == output.envelope_id
            && output.content_sha256() == Some(evidence.output_digest_sha256.as_str())
            && row.model_output_label_sha256.as_deref()
                == Some(evidence.output_label_sha256.as_str())
            && evidence.provider_started_at_unix_ms == started
            && evidence.completed_at_unix_ms == completed
        {
            return Ok(archived.clone());
        }
    }
    let evidence = desk_diagnose_core::model_egress::NativeModelOutputEvidence::from_receipt(
        &row.receipt_id,
        conversation,
        &row.export_authorization_id,
        started,
        completed,
        &audit,
        &inputs,
        &input_snapshot,
        output,
    )
    .map_err(|_| invalid())?;
    Ok(desk_diagnose_core::model_egress::NativeModelOutputSources {
        evidence,
        inputs,
        input_snapshot,
    })
}

/// An accepted agent call's lists live only in its archive.
async fn completed_inputs_on<C: sea_orm::ConnectionTrait>(
    db: &C,
    row: &model_egress_receipt::Model,
    output: &desk_agent_protocol::data_lineage::DataEnvelope,
) -> Result<Vec<desk_diagnose_core::model_egress::ModelInputLineage>, DbErr> {
    let invalid = || DbErr::Custom("invalid completed model output evidence".into());
    if row.agent_source_set_json.is_none() {
        return Ok(completed_output_parts(row, output, None)?.1);
    }
    let conversation = row.context_conversation_id.as_deref().ok_or_else(invalid)?;
    let (sources, _) =
        SignalModelEgressStore::read_context_output_with_archive_on(db, conversation, output, None)
            .await?;
    Ok(sources.inputs)
}

fn completed_output_parts(
    row: &model_egress_receipt::Model,
    output: &desk_agent_protocol::data_lineage::DataEnvelope,
    archived: Option<&desk_diagnose_core::model_egress::NativeModelOutputSources>,
) -> Result<
    (
        SinkProjectionAudit,
        Vec<desk_diagnose_core::model_egress::ModelInputLineage>,
        desk_diagnose_core::model_egress::NativeModelInputSnapshot,
    ),
    DbErr,
> {
    let invalid = || DbErr::Custom("invalid completed model output evidence".into());
    if row.state != STATE_SUCCEEDED
        || row.model_call_ordinal <= 0
        || row.completed_at.is_none_or(|at| at < row.authorized_at)
    {
        return Err(invalid());
    }
    if row.model_output_envelope_id.as_deref() != Some(output.envelope_id.as_str())
        || row.model_output_digest_sha256.as_deref() != output.content_sha256()
        || row.model_output_label_sha256.as_deref()
            != Some(
                desk_diagnose_core::model_egress::model_output_label_sha256(output)
                    .map_err(|_| invalid())?
                    .as_str(),
            )
    {
        return Err(invalid());
    }
    let (audit, inputs, input_snapshot) = receipt_inputs_reusing(row, archived)?;
    desk_diagnose_core::model_egress::validate_model_output_lineage(&audit, &inputs, output)
        .map_err(|_| invalid())?;
    Ok((audit, inputs, input_snapshot))
}

pub(crate) struct DecodedReceipt<'a> {
    pub(crate) row: &'a model_egress_receipt::Model,
    pub(crate) audit: SinkProjectionAudit,
    pub(crate) inputs: Vec<desk_diagnose_core::model_egress::ModelInputLineage>,
    pub(crate) input_snapshot: desk_diagnose_core::model_egress::NativeModelInputSnapshot,
}

impl<'a> DecodedReceipt<'a> {
    pub(crate) fn decode(row: &'a model_egress_receipt::Model) -> Result<Self, DbErr> {
        let (audit, inputs, input_snapshot) = receipt_inputs(row)?;
        Ok(Self {
            row,
            audit,
            inputs,
            input_snapshot,
        })
    }

    pub(crate) fn matches_raw(&self, fresh: &model_egress_receipt::Model) -> bool {
        fresh.receipt_id == self.row.receipt_id
            && fresh.export_authorization_id == self.row.export_authorization_id
            && fresh.authorized_at == self.row.authorized_at
            && fresh.destination_json == self.row.destination_json
            && fresh.envelope_ids_json == self.row.envelope_ids_json
            && fresh.input_lineage_json == self.row.input_lineage_json
            && fresh.input_snapshot_json == self.row.input_snapshot_json
            && fresh.total_bytes == self.row.total_bytes
    }
}

pub(crate) fn receipt_inputs(
    row: &model_egress_receipt::Model,
) -> Result<
    (
        SinkProjectionAudit,
        Vec<desk_diagnose_core::model_egress::ModelInputLineage>,
        desk_diagnose_core::model_egress::NativeModelInputSnapshot,
    ),
    DbErr,
> {
    receipt_inputs_reusing(row, None)
}

/// Accepted agent calls keep these lists only in their authenticated archive.
fn receipt_inputs_reusing(
    row: &model_egress_receipt::Model,
    archived: Option<&desk_diagnose_core::model_egress::NativeModelOutputSources>,
) -> Result<
    (
        SinkProjectionAudit,
        Vec<desk_diagnose_core::model_egress::ModelInputLineage>,
        desk_diagnose_core::model_egress::NativeModelInputSnapshot,
    ),
    DbErr,
> {
    let invalid = || DbErr::Custom("invalid model output lineage".into());
    if let Some(archived) = archived {
        let audit = archived.input_snapshot.audit().map_err(|_| invalid())?;
        if serde_json::to_string(&audit.destination).ok().as_deref()
            != Some(row.destination_json.as_str())
            || i64::try_from(audit.total_bytes).ok() != Some(row.total_bytes)
        {
            return Err(invalid());
        }
        return Ok((
            audit,
            archived.inputs.clone(),
            archived.input_snapshot.clone(),
        ));
    }
    let size = row
        .destination_json
        .len()
        .checked_add(row.envelope_ids_json.len())
        .and_then(|bytes| bytes.checked_add(row.input_lineage_json.len()))
        .and_then(|bytes| bytes.checked_add(row.input_snapshot_json.len()))
        .and_then(|bytes| bytes.checked_add(8));
    if size.is_none_or(|bytes| bytes > desk_agent_protocol::data_lineage::MAX_SOURCE_LINEAGE_BYTES)
    {
        return Err(invalid());
    }
    let audit = SinkProjectionAudit {
        destination: serde_json::from_str(&row.destination_json).map_err(|_| invalid())?,
        envelope_ids: serde_json::from_str(&row.envelope_ids_json).map_err(|_| invalid())?,
        total_bytes: usize::try_from(row.total_bytes).map_err(|_| invalid())?,
    };
    let inputs: Vec<desk_diagnose_core::model_egress::ModelInputLineage> =
        serde_json::from_str(&row.input_lineage_json).map_err(|_| invalid())?;
    let input_snapshot: desk_diagnose_core::model_egress::NativeModelInputSnapshot =
        serde_json::from_str(&row.input_snapshot_json).map_err(|_| invalid())?;
    desk_diagnose_core::model_egress::validate_model_input_lineage(&audit, &inputs)
        .map_err(|_| invalid())?;
    input_snapshot
        .validate(&audit, &inputs)
        .map_err(|_| invalid())?;
    input_snapshot
        .validate_export_authorization(&row.export_authorization_id)
        .map_err(|_| invalid())?;
    Ok((audit, inputs, input_snapshot))
}

fn ensure_single_update(rows_affected: u64, operation: &str) -> Result<(), DbErr> {
    if rows_affected == 1 {
        Ok(())
    } else {
        Err(DbErr::Custom(format!(
            "{operation} expected one dispatch-intent receipt, updated {rows_affected}"
        )))
    }
}

#[cfg(test)]
pub(crate) fn test_inputs(
    audit: &SinkProjectionAudit,
) -> Vec<desk_agent_protocol::data_lineage::DataEnvelope> {
    use desk_agent_protocol::data_lineage::{
        ContentRef, DataEnvelope, DataProvenance, RetentionBoundary, Sensitivity,
    };
    audit
        .envelope_ids
        .iter()
        .map(|id| DataEnvelope {
            schema_version: desk_agent_protocol::data_lineage::DATA_ENVELOPE_SCHEMA_VERSION,
            envelope_id: id.clone(),
            content: ContentRef::ImmutableBlob {
                blob_id: "test-input".into(),
                sha256: "0".repeat(64),
                size_bytes: audit.total_bytes as u64,
                media_type: "text/plain".into(),
            },
            provenance: DataProvenance {
                source_provider_id: "user".into(),
                source_tool_name: "user-input".into(),
                source_object_id: None,
                source_envelope_ids: vec![],
            },
            sensitivity: Sensitivity::UserContent,
            allowed_destinations: vec![audit.destination.clone()],
            retention: RetentionBoundary {
                expires_at_unix_ms: None,
                delete_with_run: true,
            },
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use desk_agent_protocol::data_lineage::DestinationIdentity;
    use sea_orm::EntityTrait;

    mod input_snapshot;

    fn audit() -> SinkProjectionAudit {
        SinkProjectionAudit {
            destination: DestinationIdentity::Model {
                connection_id: "oss-ai-gateway:1".into(),
                connection_revision: 2,
                model_id: "fake-model".into(),
                profile_revision: 3,
            },
            envelope_ids: vec!["user-1".into(), "tool-1".into()],
            total_bytes: 42,
        }
    }

    fn output(id: &str) -> desk_agent_protocol::data_lineage::DataEnvelope {
        let audit = audit();
        let mut value = test_inputs(&audit).remove(0);
        value.envelope_id = id.into();
        value.provenance.source_provider_id = "external-model".into();
        value.provenance.source_tool_name = "model-response".into();
        value.provenance.source_envelope_ids = audit.envelope_ids;
        value
    }

    #[tokio::test]
    async fn output_lineage_must_match_original_receipt_before_success() {
        let db = crate::config::test_support::Database::connect("sqlite::memory:")
            .await
            .unwrap();
        crate::db::initialize_schema(&db).await.unwrap();
        let store = SignalModelEgressStore::new(db.clone());
        let row = store
            .record_dispatch_intent(
                "output-binding".into(),
                "export".into(),
                1,
                &audit(),
                &test_inputs(&audit()),
            )
            .await
            .unwrap();
        for case in 0..3 {
            let mut wrong = output("output");
            match case {
                0 => {
                    wrong.provenance.source_envelope_ids.pop();
                }
                1 => wrong
                    .provenance
                    .source_envelope_ids
                    .push("different-call-input".into()),
                _ => wrong.allowed_destinations.clear(),
            }
            assert!(
                store
                    .mark_succeeded("output-binding", &wrong)
                    .await
                    .is_err()
            );
            assert_eq!(
                model_egress_receipt::Entity::find_by_id("output-binding")
                    .one(&db)
                    .await
                    .unwrap()
                    .unwrap(),
                row
            );
        }
        let mut valid = output("output");
        let text = "actual model answer";
        let hash = format!("{:x}", Sha256::digest(text.as_bytes()));
        valid.content = desk_agent_protocol::data_lineage::ContentRef::ImmutableBlob {
            blob_id: "result".into(),
            sha256: hash,
            size_bytes: text.len() as u64,
            media_type: "text/plain".into(),
        };

        store
            .link_context_dispatch("output-binding", "conversation")
            .await
            .unwrap();
        assert!(
            SignalModelEgressStore::read_context_output_on(&db, "conversation", &valid)
                .await
                .is_err()
        );
        store
            .mark_succeeded("output-binding", &valid)
            .await
            .unwrap();
        let finished = model_egress_receipt::Entity::find_by_id("output-binding")
            .one(&db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            finished.model_output_digest_sha256.as_deref(),
            valid.content_sha256()
        );
        assert_eq!(finished.state, STATE_SUCCEEDED);
        assert_eq!(
            finished.model_output_label_sha256.as_deref(),
            Some(
                desk_diagnose_core::model_egress::model_output_label_sha256(&valid)
                    .unwrap()
                    .as_str()
            )
        );
        let witnessed = SignalModelEgressStore::read_context_output_on(&db, "conversation", &valid)
            .await
            .unwrap();
        assert_eq!(witnessed.evidence.physical_call_id, "output-binding");
        witnessed.validate(&valid).unwrap();
        assert!(
            SignalModelEgressStore::read_context_output_on(&db, "another-conversation", &valid)
                .await
                .is_err()
        );
        for case in 0..3 {
            let mut changed = valid.clone();
            match case {
                0 => changed.sensitivity = desk_agent_protocol::data_lineage::Sensitivity::Public,
                1 => changed.retention.delete_with_run = false,
                _ => changed
                    .allowed_destinations
                    .push(DestinationIdentity::Model {
                        connection_id: "another-gateway".into(),
                        connection_revision: 1,
                        model_id: "model".into(),
                        profile_revision: 1,
                    }),
            }
            assert_eq!(changed.content, valid.content);
            assert!(
                SignalModelEgressStore::read_context_output_on(&db, "conversation", &changed)
                    .await
                    .is_err()
            );
        }
        assert!(
            store
                .mark_succeeded("output-binding", &output("another-output"))
                .await
                .is_err()
        );
        assert_eq!(
            model_egress_receipt::Entity::find_by_id("output-binding")
                .one(&db)
                .await
                .unwrap()
                .unwrap(),
            finished
        );
        let mut message = desk_diagnose_core::chat::ChatMessage::text(
            "answer",
            desk_diagnose_core::chat::ChatRole::Assistant,
            text,
        );
        message.data_envelope = Some(valid);
        assert_eq!(
            SignalModelEgressStore::read_output_evidence_on(
                &db,
                "output-binding",
                "export",
                1,
                &message
            )
            .await
            .unwrap()
            .len(),
            2
        );
        use sea_orm::IntoActiveModel;
        let mut other = finished.clone().into_active_model();
        other.receipt_id = Set("other-export-output".into());
        other.export_authorization_id = Set("another-export".into());
        other.model_call_ordinal = Set(2);
        other.insert(&db).await.unwrap();
        let mut duplicate = finished.into_active_model();
        duplicate.receipt_id = Set("duplicate-output".into());
        duplicate.model_call_ordinal = Set(2);
        duplicate.insert(&db).await.unwrap();
        let before = model_egress_receipt::Entity::find().all(&db).await.unwrap();
        assert!(
            SignalModelEgressStore::read_context_output_on(
                &db,
                "conversation",
                message.data_envelope.as_ref().unwrap()
            )
            .await
            .is_err()
        );
        assert_eq!(
            model_egress_receipt::Entity::find().all(&db).await.unwrap(),
            before
        );
    }

    #[tokio::test]
    async fn lineage_is_persisted_and_mismatched_inputs_create_no_receipt() {
        let db = crate::config::test_support::Database::connect("sqlite::memory:")
            .await
            .unwrap();
        crate::db::initialize_schema(&db).await.unwrap();
        let store = SignalModelEgressStore::new(db.clone());
        let audit = audit();
        let mut inputs = test_inputs(&audit);
        inputs[1].provenance.source_envelope_ids = vec!["original-tool-result".into()];
        let row = store
            .record_dispatch_intent("lineage".into(), "export".into(), 1, &audit, &inputs)
            .await
            .unwrap();
        let persisted = model_egress_receipt::Entity::find_by_id("lineage")
            .one(&db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(persisted, row);
        let entries: Vec<desk_diagnose_core::model_egress::ModelInputLineage> =
            serde_json::from_str(&row.input_lineage_json).unwrap();
        assert_eq!(entries[1].source_envelope_ids, ["original-tool-result"]);
        assert!(!row.input_lineage_json.contains("test-input"));
        let original_lineage = row.input_lineage_json.clone();
        inputs[1].provenance.source_envelope_ids = vec!["other-tool-result".into()];
        let changed = store
            .record_dispatch_intent("lineage-other".into(), "export".into(), 2, &audit, &inputs)
            .await
            .unwrap();
        assert_ne!(changed.input_lineage_json, original_lineage);
        inputs[1].envelope_id = "unmatched-input".into();
        assert!(
            store
                .record_dispatch_intent("invalid".into(), "export".into(), 3, &audit, &inputs)
                .await
                .is_err()
        );
        assert!(
            model_egress_receipt::Entity::find_by_id("invalid")
                .one(&db)
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn terminal_usage_is_immutable_and_missing_counters_stay_unknown() {
        let db = crate::config::test_support::Database::connect("sqlite::memory:")
            .await
            .unwrap();
        crate::db::initialize_schema(&db).await.unwrap();
        let store = SignalModelEgressStore::new(db.clone());
        let usage = desk_diagnose_core::chat::TokenUsage {
            input_tokens: Some(7),
            output_tokens: Some(3),
            ..Default::default()
        };
        assert!(
            store
                .record_terminal_usage("missing", &usage, None)
                .await
                .is_err()
        );
        for (id, original) in [("known", usage), ("unknown", Default::default())] {
            store
                .record_dispatch_intent(
                    id.into(),
                    format!("export-{id}"),
                    1,
                    &audit(),
                    &test_inputs(&audit()),
                )
                .await
                .unwrap();
            store
                .record_terminal_usage(id, &original, None)
                .await
                .unwrap();
            store
                .record_terminal_usage(id, &original, None)
                .await
                .unwrap();
            store.mark_failed(id).await.unwrap();
            let changed = desk_diagnose_core::chat::TokenUsage {
                output_tokens: Some(99),
                ..original
            };
            assert!(
                store
                    .record_terminal_usage(id, &changed, None)
                    .await
                    .is_err()
            );
            let row = model_egress_receipt::Entity::find_by_id(id)
                .one(&db)
                .await
                .unwrap()
                .unwrap();
            let recorded: desk_diagnose_core::chat::TokenUsage =
                serde_json::from_str(row.usage_json.as_deref().unwrap()).unwrap();
            assert_eq!(recorded, original);
            assert_eq!(
                desk_diagnose_core::schedule::model_usage::terminal_token_units(&recorded),
                if id == "known" { Some(10) } else { None }
            );
        }
    }

    #[tokio::test]
    async fn dispatch_receipt_follows_caller_commit_and_rollback() {
        let db = crate::config::test_support::Database::connect("sqlite::memory:")
            .await
            .unwrap();
        crate::db::initialize_schema(&db).await.unwrap();
        let txn = db.begin().await.unwrap();
        SignalModelEgressStore::record_dispatch_intent_on(
            &txn,
            "receipt-txn".into(),
            "export-txn".into(),
            1,
            &audit(),
            &test_inputs(&audit()),
        )
        .await
        .unwrap();
        assert_eq!(
            model_egress_receipt::Entity::find()
                .all(&txn)
                .await
                .unwrap()
                .len(),
            1
        );
        txn.rollback().await.unwrap();
        assert!(
            model_egress_receipt::Entity::find()
                .all(&db)
                .await
                .unwrap()
                .is_empty()
        );
        let txn = db.begin().await.unwrap();
        let expected = SignalModelEgressStore::record_dispatch_intent_on(
            &txn,
            "receipt-txn".into(),
            "export-txn".into(),
            1,
            &audit(),
            &test_inputs(&audit()),
        )
        .await
        .unwrap();
        txn.commit().await.unwrap();
        let txn = db.begin().await.unwrap();
        assert!(
            SignalModelEgressStore::record_dispatch_intent_on(
                &txn,
                "receipt-txn".into(),
                "export-txn".into(),
                1,
                &audit(),
                &test_inputs(&audit()),
            )
            .await
            .is_err()
        );
        txn.rollback().await.unwrap();
        assert_eq!(
            model_egress_receipt::Entity::find().all(&db).await.unwrap(),
            vec![expected]
        );
    }

    #[tokio::test]
    async fn audit_completion_waits_for_writer_without_read_lock_upgrade() {
        let dir = tempfile::tempdir().unwrap();
        let url = format!(
            "sqlite://{}?mode=rwc",
            dir.path().join("audit.db").display()
        );
        let mut options = sea_orm::ConnectOptions::new(url);
        options.max_connections(4).map_sqlx_sqlite_opts(|options| {
            options
                .journal_mode(sea_orm::sqlx::sqlite::SqliteJournalMode::Wal)
                .busy_timeout(std::time::Duration::from_secs(2))
        });
        let db = crate::config::test_support::Database::connect(options)
            .await
            .unwrap();
        crate::db::initialize_schema(&db).await.unwrap();
        let store = SignalModelEgressStore::new(db.clone());
        store
            .record_dispatch_intent(
                "contended".into(),
                "export".into(),
                1,
                &audit(),
                &test_inputs(&audit()),
            )
            .await
            .unwrap();
        let writer = db.begin().await.unwrap();
        model_egress_receipt::Entity::update_many()
            .col_expr(model_egress_receipt::Column::UsageJson, Expr::value("{}"))
            .filter(model_egress_receipt::Column::ReceiptId.eq("contended"))
            .exec(&writer)
            .await
            .unwrap();
        let completion =
            tokio::spawn(
                async move { store.mark_succeeded("contended", &output("complete")).await },
            );
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert!(
            !completion.is_finished(),
            "audit should wait for the writer instead of failing a read-to-write upgrade"
        );
        writer.commit().await.unwrap();
        completion.await.unwrap().unwrap();
        assert_eq!(
            model_egress_receipt::Entity::find_by_id("contended")
                .one(&db)
                .await
                .unwrap()
                .unwrap()
                .state,
            STATE_SUCCEEDED
        );
    }

    #[tokio::test]
    async fn receipt_is_durable_and_contains_metadata_only() {
        let db = crate::config::test_support::Database::connect("sqlite::memory:")
            .await
            .unwrap();
        crate::db::initialize_schema(&db).await.unwrap();
        let store = SignalModelEgressStore::new(db.clone());
        let row = store
            .record_dispatch_intent(
                "receipt-1".into(),
                "export-1".into(),
                1,
                &audit(),
                &test_inputs(&audit()),
            )
            .await
            .unwrap();
        assert_eq!(row.state, STATE_DISPATCH_INTENT);
        assert!(!row.destination_json.contains("credential"));
        assert!(!row.envelope_ids_json.contains("prompt"));

        store
            .mark_succeeded("receipt-1", &output("model-output-1"))
            .await
            .unwrap();
        let row = model_egress_receipt::Entity::find_by_id("receipt-1")
            .one(&db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.state, STATE_SUCCEEDED);
        assert_eq!(
            row.model_output_envelope_id.as_deref(),
            Some("model-output-1")
        );
        assert!(row.completed_at.is_some());

        let mut row = row;
        row.context_conversation_id = Some("conversation".into());
        let accepted = output("model-output-1");
        let sources = context_sources_from_row(&row, "conversation", &accepted, None).unwrap();
        assert_eq!(
            context_sources_from_row(&row, "conversation", &accepted, Some(&sources)).unwrap(),
            sources
        );
        // A receipt keeps its own completion time when an archive disagrees.
        let mut later = sources.clone();
        later.evidence.completed_at_unix_ms += 1;
        assert_eq!(
            context_sources_from_row(&row, "conversation", &accepted, Some(&later)).unwrap(),
            sources
        );
        // Accepted lists live only in the archive, and its projection digest binds them.
        row.envelope_ids_json.clear();
        row.input_lineage_json.clear();
        row.input_snapshot_json.clear();
        assert_eq!(
            context_sources_from_row(&row, "conversation", &accepted, Some(&sources)).unwrap(),
            sources
        );
        let mut other_input = sources.clone();
        other_input.input_snapshot.total_bytes += 1;
        assert!(
            context_sources_from_row(&row, "conversation", &accepted, Some(&other_input)).is_err()
        );
        assert!(context_sources_from_row(&row, "conversation", &accepted, None).is_err());
    }

    #[tokio::test]
    async fn failed_dispatch_cannot_be_reclassified() {
        let db = crate::config::test_support::Database::connect("sqlite::memory:")
            .await
            .unwrap();
        crate::db::initialize_schema(&db).await.unwrap();
        let store = SignalModelEgressStore::new(db.clone());
        store
            .record_dispatch_intent(
                "receipt-2".into(),
                "export-2".into(),
                1,
                &audit(),
                &test_inputs(&audit()),
            )
            .await
            .unwrap();
        store.mark_failed("receipt-2").await.unwrap();
        assert!(
            store
                .mark_succeeded("receipt-2", &output("model-output-2"))
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn terminal_context_is_atomic_idempotent_and_recovered_without_session_save() {
        let db = crate::config::test_support::Database::connect("sqlite::memory:")
            .await
            .unwrap();
        crate::db::initialize_schema(&db).await.unwrap();
        let store = SignalModelEgressStore::new(db);
        store
            .record_dispatch_intent(
                "context-call".into(),
                "export".into(),
                1,
                &audit(),
                &test_inputs(&audit()),
            )
            .await
            .unwrap();
        store
            .link_context_dispatch("context-call", "conversation")
            .await
            .unwrap();
        assert_eq!(
            store.latest_context("conversation").await.unwrap(),
            Some(None)
        );
        let usage = desk_diagnose_core::chat::TokenUsage {
            input_tokens: Some(10),
            output_tokens: Some(5),
            cache_read_tokens: Some(90),
            ..Default::default()
        };
        let observation = desk_diagnose_core::thinking_context::ProviderContextObservation {
            call_id: "context-call".into(),
            conversation_id: Some("conversation".into()),
            input_tokens: Some(100),
            cleared_input_tokens: Some(50),
            ..Default::default()
        };
        store
            .record_terminal_usage("context-call", &usage, Some(&observation))
            .await
            .unwrap();
        store
            .record_terminal_usage("context-call", &usage, Some(&observation))
            .await
            .unwrap();
        assert_eq!(
            store.latest_context("conversation").await.unwrap(),
            Some(Some(observation.clone()))
        );
        let changed = desk_diagnose_core::thinking_context::ProviderContextObservation {
            input_tokens: Some(999),
            ..observation
        };
        assert!(
            store
                .record_terminal_usage("context-call", &usage, Some(&changed))
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn verify_output_heads_batches_chunks_skips_missing_and_rejects_mismatch() {
        use desk_agent_data_store::output_store::ArchiveHead;
        use sea_orm::{ActiveModelTrait, Set};

        let db = crate::config::test_support::Database::connect("sqlite::memory:")
            .await
            .unwrap();
        crate::db::initialize_schema(&db).await.unwrap();
        SignalModelEgressStore::verify_output_heads_on(&db, &[])
            .await
            .unwrap();

        let now = desk_agent_data_store::datetime::utc_now();
        let now_ms = now.timestamp_millis();
        let mut heads = Vec::with_capacity(261);
        let mut envs = Vec::with_capacity(261);
        for i in 0..260 {
            let env = output(&format!("env-{i:03}"));
            let label = desk_diagnose_core::model_egress::model_output_label_sha256(&env).unwrap();
            let call_id = format!("call-{i:03}");
            model_egress_receipt::ActiveModel {
                receipt_id: Set(call_id.clone()),
                export_authorization_id: Set("exp".into()),
                model_call_ordinal: Set(i + 1),
                state: Set(STATE_SUCCEEDED.into()),
                destination_json: Set("{}".into()),
                envelope_ids_json: Set("[]".into()),
                input_lineage_json: Set("[]".into()),
                input_snapshot_json: Set("{}".into()),
                total_bytes: Set(0),
                context_conversation_id: Set(Some("conv".into())),
                model_output_envelope_id: Set(Some(env.envelope_id.clone())),
                model_output_digest_sha256: Set(env.content_sha256().map(str::to_owned)),
                model_output_label_sha256: Set(Some(label.clone())),
                authorized_at: Set(now),
                completed_at: Set(Some(now)),
                context_isolated: Set(false),
                ..Default::default()
            }
            .insert(&db)
            .await
            .unwrap();
            heads.push(ArchiveHead {
                actor_id: "1".into(),
                conversation_id: "conv".into(),
                device_ref: "dev".into(),
                physical_call_id: call_id,
                output_envelope_id: env.envelope_id.clone(),
                output_digest_sha256: env.content_sha256().unwrap_or_default().into(),
                output_label_sha256: label,
                actor_input_seq: 1,
                input_revision: 1,
                completed_at_ms: now_ms,
                parent_summary_json: "{}".into(),
            });
            envs.push(env);
        }
        // Missing short-lived receipt must be skipped cleanly.
        let missing_env = output("env-missing");
        heads.push(ArchiveHead {
            actor_id: "1".into(),
            conversation_id: "conv".into(),
            device_ref: "dev".into(),
            physical_call_id: "call-missing".into(),
            output_envelope_id: missing_env.envelope_id.clone(),
            output_digest_sha256: missing_env.content_sha256().unwrap_or_default().into(),
            output_label_sha256: "0".repeat(64),
            actor_input_seq: 1,
            input_revision: 1,
            completed_at_ms: now_ms,
            parent_summary_json: "{}".into(),
        });
        envs.push(missing_env);

        let refs: Vec<_> = heads.iter().zip(envs.iter()).collect();
        SignalModelEgressStore::verify_output_heads_on(&db, &refs)
            .await
            .unwrap();

        // Tampering label hash, state, or completed_at must fail closed.
        let mut bad_label = heads[259].clone();
        bad_label.output_label_sha256 = "f".repeat(64);
        assert!(
            SignalModelEgressStore::verify_output_heads_on(&db, &[(&bad_label, &envs[259])])
                .await
                .is_err()
        );
        let mut bad_time = heads[0].clone();
        bad_time.completed_at_ms += 1;
        assert!(
            SignalModelEgressStore::verify_output_heads_on(&db, &[(&bad_time, &envs[0])])
                .await
                .is_err()
        );
        model_egress_receipt::Entity::update_many()
            .col_expr(
                model_egress_receipt::Column::State,
                Expr::value(STATE_FAILED),
            )
            .filter(model_egress_receipt::Column::ReceiptId.eq("call-000"))
            .exec(&db)
            .await
            .unwrap();
        assert!(
            SignalModelEgressStore::verify_output_heads_on(&db, &[(&heads[0], &envs[0])])
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn decoded_receipt_matches_raw_rejects_any_changed_column() {
        let db = crate::config::test_support::Database::connect("sqlite::memory:")
            .await
            .unwrap();
        crate::db::initialize_schema(&db).await.unwrap();
        let store = SignalModelEgressStore::new(db.clone());
        let a = audit();
        let row = store
            .record_dispatch_intent("raw-match".into(), "export".into(), 1, &a, &test_inputs(&a))
            .await
            .unwrap();
        let decoded = DecodedReceipt::decode(&row).unwrap();
        assert!(decoded.matches_raw(&row));

        let mut changed = row.clone();
        changed.receipt_id = "other".into();
        assert!(!decoded.matches_raw(&changed));
        let mut changed = row.clone();
        changed.export_authorization_id = "other".into();
        assert!(!decoded.matches_raw(&changed));
        let mut changed = row.clone();
        changed.authorized_at += desk_agent_data_store::datetime::database_interval(
            jiff::SignedDuration::from_millis(1),
        );
        assert!(!decoded.matches_raw(&changed));
        let mut changed = row.clone();
        changed.destination_json = "{}".into();
        assert!(!decoded.matches_raw(&changed));
        let mut changed = row.clone();
        changed.envelope_ids_json = "[]".into();
        assert!(!decoded.matches_raw(&changed));
        let mut changed = row.clone();
        changed.input_lineage_json = "[]".into();
        assert!(!decoded.matches_raw(&changed));
        let mut changed = row.clone();
        changed.input_snapshot_json = "{}".into();
        assert!(!decoded.matches_raw(&changed));
        let mut changed = row.clone();
        changed.total_bytes += 1;
        assert!(!decoded.matches_raw(&changed));
    }
}
