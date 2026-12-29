//! Fresh-task admission on the audited model dispatch path.
use super::*;
use crate::agent_data_store::model_gate;
use crate::{
    ai_agent_gate::AiAgentGate,
    control_authorizer::SINGLE_ACCOUNT_USER_ID,
    entity::agent_session,
    schedule_store::{ScheduleStore, TaskBudgetKind, TaskBudgetRequest},
};
use desk_diagnose_core::schedule::model_admission::ModelAdmissionError;
use desk_diagnose_core::{model_egress::AuthorizedModelRequest, session::PersistedAgentSession};
use desk_signal_facade::model::{
    auth_context::AuthKind, connection::SharedConnectionMap, signal::RemoteDeskTypeEnum,
};
use sea_orm::{ColumnTrait, DbErr, EntityTrait, QueryFilter};
use std::sync::Arc;

pub(super) struct DispatchReceipt {
    pub receipt_id: String,
    pub agent_data_deadline: Option<u64>,
}

pub(crate) struct FreshTaskModelContext {
    pub run_id: String,
    pub device_id: String,
    pub node_id: String,
    pub run_epoch: i64,
    pub session_token: u64,
    pub target_connection_id: String,
    pub connections: actix_web::web::Data<SharedConnectionMap>,
    pub gate: Arc<AiAgentGate>,
}

fn denied() -> DbErr {
    DbErr::Custom("scheduled model dispatch is no longer authorized".into())
}

impl FreshTaskModelContext {
    async fn validate_target(&self) -> Result<(), DbErr> {
        let peers = self.connections.read().await;
        let mut matches = peers.values().filter(|peer| {
            peer.auth_context.auth_kind == AuthKind::TokenAuth
                && peer.auth_context.remote_desk_type == RemoteDeskTypeEnum::Server
                && peer.client_id.as_deref() == Some(self.device_id.as_str())
        });
        if matches
            .next()
            .is_none_or(|peer| peer.model.connection_id != self.target_connection_id)
            || matches.next().is_some()
        {
            return Err(denied());
        }
        Ok(())
    }
}

impl MeteredModel {
    pub(super) async fn record_dispatch(
        &self,
        authorized: &AuthorizedModelRequest,
        prepared_dispatch: &crate::model_dial::PreparedWireDispatch,
        ordinal: u64,
        ordinary_id: String,
        export_authorization_id: &str,
    ) -> Result<DispatchReceipt, ModelAdmissionError<DbErr>> {
        let timing = &authorized.request.timing;
        timing.step("snapshot");
        let input_snapshot = authorized.input_snapshot().map_err(|_| denied())?;
        if let Some(reservation) = authorized.request.delegation_call.as_ref() {
            let units = prepared_dispatch.rendered_token_units.ok_or_else(denied)?;
            if !reservation.permits_rendered_tokens(units) {
                return Err(ModelAdmissionError::BudgetExceeded);
            }
        }
        let Some(task) = &self.fresh_task else {
            let gate = crate::ai_agent_gate::global_ai_agent_gate();
            let settings = gate.snapshot();
            if self.inner.dispatch_cancelled() || !settings.enabled {
                return Err(denied().into());
            }
            timing.step("db_begin");
            let txn = desk_diagnose_core::future::boxed(|| async {
                crate::db::begin_write(&self.db, crate::entity::agent_session::Entity).await
            })
            .await?;
            timing.step_at("writer", txn.began_at());
            timing.step("source");
            let agent_data = desk_diagnose_core::future::boxed(|| {
                model_gate::prepare_on(&txn, &authorized.request)
            })
            .await
            .map_err(model_gate::admission_error)?;
            timing.step("dispatch_check");
            desk_diagnose_core::future::boxed(|| async {
                self.inner.validate_current_on(&txn).await
            })
            .await
            .map_err(|_| denied())?;
            if let Some(reservation) = authorized.request.delegation_call.as_ref() {
                desk_diagnose_core::future::boxed(|| async {
                    crate::agent_subagent_store::SubAgentStore::link_model_receipt_on(
                        &txn,
                        reservation,
                        &ordinary_id,
                        jiff::Timestamp::now().as_millisecond(),
                    )
                    .await
                })
                .await?;
            }
            desk_diagnose_core::future::boxed(|| async {
                crate::model_egress_store::SignalModelEgressStore::record_timed_snapshot_intent_on(
                    &txn,
                    ordinary_id.clone(),
                    export_authorization_id.to_owned(),
                    ordinal,
                    &input_snapshot,
                    timing,
                )
                .await
            })
            .await?;
            timing.step("link");
            desk_diagnose_core::future::boxed(|| {
                link_dispatch_context_on(&txn, &authorized.request, &ordinary_id)
            })
            .await?;
            timing.step("source_authorize");
            let agent_data_deadline = desk_diagnose_core::future::boxed(|| {
                model_gate::authorize_on(
                    &txn,
                    agent_data.as_deref(),
                    &authorized.request,
                    &ordinary_id,
                )
            })
            .await
            .map_err(model_gate::admission_error)?;
            if self.inner.dispatch_cancelled() || gate.snapshot() != settings {
                return Err(denied().into());
            }
            timing.step("commit");
            desk_diagnose_core::future::boxed(|| async { txn.commit().await }).await?;
            return Ok(DispatchReceipt {
                receipt_id: ordinary_id,
                agent_data_deadline,
            });
        };
        let settings = task.gate.snapshot();
        if !settings.enabled || task.run_epoch <= 0 || task.session_token == 0 {
            return Err(denied().into());
        }
        desk_diagnose_core::future::boxed(|| async { task.validate_target().await }).await?;
        let (digest, units) = self
            .inner
            .scheduled_budget_from_dispatch(prepared_dispatch)
            .map_err(|_| denied())?;
        timing.step("db_begin");
        let txn = desk_diagnose_core::future::boxed(|| async {
            crate::db::begin_write(&self.db, crate::entity::agent_session::Entity).await
        })
        .await?;
        timing.step_at("writer", txn.began_at());
        timing.step("source");
        let agent_data =
            desk_diagnose_core::future::boxed(|| model_gate::prepare_on(&txn, &authorized.request))
                .await
                .map_err(model_gate::admission_error)?;
        timing.step("dispatch_check");
        desk_diagnose_core::future::boxed(|| async {
            desk_agent_data_store::schedule::lock_run_authority(
                &txn,
                SINGLE_ACCOUNT_USER_ID,
                &task.device_id,
                &task.run_id,
                &task.node_id,
                task.run_epoch,
            )
            .await
        })
        .await
        .map_err(|_| denied())?;
        let row = desk_diagnose_core::future::boxed(|| async {
            agent_session::Entity::find()
                .filter(agent_session::Column::ConversationId.eq(&task.run_id))
                .filter(agent_session::Column::ActorId.eq(SINGLE_ACCOUNT_USER_ID.to_string()))
                .filter(agent_session::Column::DeviceId.eq(&task.device_id))
                .one(&txn)
                .await
        })
        .await?
        .ok_or_else(denied)?;
        let decoded_fresh;
        let held = match agent_data
            .as_deref()
            .and_then(|prepared| prepared.reuse_session(&row))
        {
            Some(reused) => reused,
            None => {
                decoded_fresh = PersistedAgentSession::decode_boxed_json(&row.state_json)
                    .map_err(|_| denied())?;
                decoded_fresh.as_ref()
            }
        };
        if held.lease_token != task.session_token
            || self.export_authorization_id
                != model_export_id(
                    &held.actor_id,
                    &held.device_id,
                    &held.conversation_id,
                    ModelExportSource::Turn(held.current_turn_id.as_deref().ok_or_else(denied)?),
                )
        {
            return Err(denied().into());
        }
        // The task write fence holds SQLite's writer lock, so local model edits
        // cannot commit between this configuration check and dispatch commit.
        desk_diagnose_core::future::boxed(|| async { self.inner.validate_current_on(&txn).await })
            .await
            .map_err(|_| denied())?;
        let receipt_id = if let Some(reservation) = authorized.request.delegation_call.as_ref() {
            // The group and original occurrence quotas were reserved together.
            desk_diagnose_core::future::boxed(|| async {
                crate::agent_subagent_store::SubAgentStore::link_model_receipt_on(
                    &txn,
                    reservation,
                    &ordinary_id,
                    jiff::Timestamp::now().as_millisecond(),
                )
                .await
            })
            .await?;
            desk_diagnose_core::future::boxed(|| async {
                crate::model_egress_store::SignalModelEgressStore::record_timed_snapshot_intent_on(
                    &txn,
                    ordinary_id.clone(),
                    export_authorization_id.to_owned(),
                    ordinal,
                    &input_snapshot,
                    timing,
                )
                .await
            })
            .await?;
            ordinary_id
        } else {
            desk_diagnose_core::future::boxed(|| async {
                timing.step("scheduled_receipt");
                ScheduleStore::reserve_fresh_model_dispatch_on(
                    &txn,
                    held,
                    &TaskBudgetRequest {
                        owner: SINGLE_ACCOUNT_USER_ID,
                        device: &task.device_id,
                        run_id: &task.run_id,
                        node: &task.node_id,
                        lease_epoch: task.run_epoch,
                        kind: TaskBudgetKind::ModelTokens,
                        logical_key: &ScheduleStore::model_dispatch_budget_key_for_turn(
                            ordinal,
                            authorized.request.compression_identity.as_deref(),
                            &task.run_id,
                            held.current_turn_id.as_deref(),
                        ),
                        input_sha256: &digest,
                        units,
                    },
                    export_authorization_id,
                    ordinal,
                    authorized.request.compression_identity.as_deref(),
                    &input_snapshot,
                )
                .await
            })
            .await
            .map_err(|error| match error {
                crate::schedule_store::ScheduleStoreError::BudgetExceeded => {
                    ModelAdmissionError::BudgetExceeded
                }
                _ => ModelAdmissionError::Backend(denied()),
            })?
            .receipt
            .receipt_id
        };
        timing.step("link");
        desk_diagnose_core::future::boxed(|| {
            link_dispatch_context_on(&txn, &authorized.request, &receipt_id)
        })
        .await?;
        timing.step("source_authorize");
        let agent_data_deadline = desk_diagnose_core::future::boxed(|| {
            model_gate::authorize_on(
                &txn,
                agent_data.as_deref(),
                &authorized.request,
                &receipt_id,
            )
        })
        .await
        .map_err(model_gate::admission_error)?;
        desk_diagnose_core::future::boxed(|| async { task.validate_target().await }).await?;
        if self.inner.dispatch_cancelled() || task.gate.snapshot() != settings {
            return Err(denied().into());
        }
        timing.step("commit");
        desk_diagnose_core::future::boxed(|| async { txn.commit().await }).await?;
        Ok(DispatchReceipt {
            receipt_id,
            agent_data_deadline,
        })
    }

    pub(super) async fn settle_task_dispatch(
        &self,
        ordinal: u64,
        compression: Option<&str>,
        usage: &desk_diagnose_core::chat::TokenUsage,
        delegated: bool,
    ) -> Result<(), AgentError> {
        if delegated {
            return Ok(());
        }
        let Some(task) = &self.fresh_task else {
            return Ok(());
        };
        // Missing primary usage is durable but not permission to refund quota.
        if desk_diagnose_core::schedule::model_usage::terminal_token_units(usage).is_none() {
            return Ok(());
        }
        let txn = crate::db::begin_write(&self.db, crate::entity::agent_session::Entity)
            .await
            .map_err(|_| transport_error("task accounting unavailable"))?;
        let reservation = ScheduleStore::settle_fresh_model_dispatch_on(
            &txn,
            SINGLE_ACCOUNT_USER_ID,
            &task.run_id,
            u32::try_from(ordinal).map_err(|_| transport_error("invalid task model ordinal"))?,
            compression,
        )
        .await
        .map_err(|_| transport_error("task accounting unavailable"))?;
        txn.commit()
            .await
            .map_err(|_| transport_error("task accounting unavailable"))?;
        if reservation.state == "overrun" {
            return Err(transport_error("task model budget exceeded"));
        }
        Ok(())
    }
}

async fn link_dispatch_context_on(
    txn: &crate::config::connection::DatabaseTransaction,
    request: &desk_diagnose_core::seam::ModelRequest,
    receipt_id: &str,
) -> Result<(), DbErr> {
    if request.use_case == desk_diagnose_core::model_profile::ModelUseCase::Agent {
        desk_diagnose_core::future::boxed(|| {
            desk_agent_data_store::main_request::steering::release_on(
                txn,
                request
                    .delegation_call
                    .as_ref()
                    .and_then(|call| call.planning_lease_token),
            )
        })
        .await
        .map_err(|_| denied())?;
    }
    desk_diagnose_core::future::boxed(|| crate::issue_replies::authorize_model_on(txn, request))
        .await?;
    if request.agent_data.is_some() && request.context_conversation_id.is_none() {
        return Err(denied());
    }
    if (request.use_case == desk_diagnose_core::model_profile::ModelUseCase::Agent
        || request.agent_data.is_some())
        && let Some(conversation) = &request.context_conversation_id
    {
        crate::model_egress_store::SignalModelEgressStore::link_context_dispatch_on(
            txn,
            receipt_id,
            conversation,
            request.issue_reply.is_some(),
        )
        .await?;
    }
    Ok(())
}
