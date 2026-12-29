//! Durable cancellation delivery is independent of any model turn or main lease.
use super::*;
use crate::entity::agent_exec_task as task;
use desk_signal_facade::model::{auth_context::AuthKind, signal::RemoteDeskTypeEnum};
use futures_util::{StreamExt, stream};
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter, QueryOrder, QuerySelect, TransactionTrait};

#[derive(Debug, Clone, PartialEq, Eq)]
struct Candidate {
    id: i64,
    generation: String,
    target_connection_id: String,
    actor_id: String,
    audience: String,
    origin: desk_diagnose_core::action_result::ActionResultOrigin,
    requested_at: sea_orm::prelude::DateTimeUtc,
    background: bool,
}

fn unavailable() -> AgentError {
    internal("original command stop unavailable")
}

/// Read only the original native task and dispatch facts. Current parent input,
/// grants, model binding and task terminal state cannot relabel this execution.
async fn candidate(db: &DatabaseConnection, id: i64) -> Result<Option<Candidate>, AgentError> {
    let txn = db.read().begin().await.map_err(|_| unavailable())?;
    let row = task::Entity::find_by_id(id)
        .one(&txn)
        .await
        .map_err(|_| unavailable())?;
    let Some(row) = row.filter(|row| {
        row.cancel_requested_at.is_some()
            && matches!(row.status.as_str(), "dispatching" | "running" | "unknown")
    }) else {
        let _ = txn.rollback().await;
        return Ok(None);
    };
    let computer_original = crate::capability_grant_store::computer_binding::original_on(
        &txn,
        &row.execution_generation,
    )
    .await
    .map_err(|_| unavailable())?;
    let (original, work, payload) = computer_original.as_ref();
    let origin = payload.command_origin.as_ref().ok_or_else(unavailable)?;
    origin.validate().map_err(|_| unavailable())?;
    if original.payload_schema_version != 2
        || payload.work_id != work.id
        || original.work_id != payload.work_id
        || original.call_id != payload.call_id
        || original.dispatch_id != payload.dispatch_id
        || payload.dispatch_id != row.execution_generation
        || work.action_request_id != payload.call_id
        || payload.call_id != row.exec_request_id
        || work.conversation_id != row.conversation_id
        || work.actor_id != origin.turn_fence.actor_id
        || work.target_device_id != origin.turn_fence.device_id
        || work.turn_id != origin.turn_fence.turn_id
        || origin.turn_fence.conversation_id != row.conversation_id
        || origin.tool_call_id != row.tool_call_id
        || origin.tool_name != desk_agent_protocol::tool_names::COMMAND_RUN
        || payload.tool_name != origin.tool_name
        || payload.provider_id != origin.provider_id
        || row.cancel_requested_by.as_deref() != Some(work.actor_id.as_str())
        || row.target_connection_id.is_empty()
        || work.target_device_id.is_empty()
    {
        return Err(unavailable());
    }
    let background = crate::agent_exec_store::run_mode(&row).is_background();
    let selected = Candidate {
        id: row.id,
        generation: row.execution_generation,
        target_connection_id: row.target_connection_id,
        actor_id: work.actor_id.clone(),
        audience: work.target_device_id.clone(),
        origin: origin.clone(),
        requested_at: row.cancel_requested_at.ok_or_else(unavailable)?,
        background,
    };
    let _ = txn.rollback().await;
    Ok(Some(selected))
}

pub struct SignalCommandCancelDispatcher {
    db: DatabaseConnection,
    connections: Arc<SharedConnectionMap>,
    pending: Arc<SignalAgentExecPending>,
}

impl SignalCommandCancelDispatcher {
    pub fn new(db: DatabaseConnection, connections: Arc<SharedConnectionMap>) -> Self {
        Self {
            db,
            connections,
            pending: global_agent_exec_pending(),
        }
    }

    pub async fn scan_once(&self, after: i64) -> Result<(Option<i64>, usize), AgentError> {
        let rows = task::Entity::find()
            .filter(task::Column::Id.gt(after))
            .filter(task::Column::CancelRequestedAt.is_not_null())
            .filter(task::Column::Status.is_in(["dispatching", "running", "unknown"]))
            .order_by_asc(task::Column::Id)
            .limit(33)
            .all(&self.db.read())
            .await
            .map_err(|_| unavailable())?;
        let next = (rows.len() > 32).then(|| rows[31].id);
        let results = stream::iter(
            rows.into_iter()
                .take(32)
                .map(|row| self.send_original(row.id)),
        )
        .buffer_unordered(4)
        .collect::<Vec<_>>()
        .await;
        let mut sent = 0;
        for result in results {
            match result {
                Ok(true) => sent += 1,
                Ok(false) => {}
                Err(_) => log::warn!(
                    "[agent-exec] original stop delivery unavailable; native outcome unchanged"
                ),
            }
        }
        Ok((next, sent))
    }

    /// The connection a stop goes to: the original dispatch connection, or
    /// the device's current connection once it reconnected.
    async fn stop_target(&self, selected: &Candidate) -> Option<ConnectionState> {
        let connections = self.connections.read().await;
        connections
            .get(&selected.target_connection_id)
            .filter(|target| !target.lifecycle.is_retired())
            .or_else(|| connections.current_oss_server(&selected.audience))
            .filter(|target| !target.lifecycle.is_retired())
            .cloned()
    }

    async fn send_original(&self, id: i64) -> Result<bool, AgentError> {
        let Some(selected) = candidate(&self.db, id).await? else {
            return Ok(false);
        };
        let Some(target) = self.stop_target(&selected).await else {
            return Ok(false);
        };
        if target.client_id.as_deref() != Some(selected.audience.as_str())
            || target.auth_context.auth_kind != AuthKind::TokenAuth
            || target.auth_context.remote_desk_type != RemoteDeskTypeEnum::Server
            || !desk_server_version::supports_edge_exec(
                crate::remote_tool_edge::target_api_version(&target),
            )
        {
            return Err(unavailable());
        }
        let connection_id = target.model.connection_id.clone();
        let (request_id, reply) = self
            .pending
            .register_state_query(&selected.generation, &connection_id);
        let sent = tokio::time::timeout(Duration::from_secs(5), async {
            if candidate(&self.db, id).await?.as_ref() != Some(&selected) {
                return Ok(false);
            }
            let frame = SignalingModel::new(
                &request_id,
                SignalingType::ControlExecution,
                None,
                Some(connection_id.clone()),
                Some(
                    serde_json::to_value(ExecControlPayload {
                        execution_generation: selected.generation.clone(),
                        action: ExecControlAction::Cancel {
                            requested_by: selected.actor_id.clone(),
                        },
                    })
                    .map_err(|_| unavailable())?,
                ),
                None,
            );
            let encoded = serde_json::to_string(&frame).map_err(|_| unavailable())?;
            let mut socket = target.session.write().await;
            target.ensure_active().map_err(|_| unavailable())?;
            socket.text(encoded).await.map_err(|_| unavailable())?;
            Ok(true)
        })
        .await
        .map_err(|_| unavailable())
        .and_then(|sent| sent);
        if !matches!(sent, Ok(true)) {
            self.pending.cancel_state_query(&request_id);
            return sent;
        }
        let reply = match tokio::time::timeout(Duration::from_secs(5), reply).await {
            Ok(Ok(reply)) => reply,
            _ => {
                self.pending.cancel_state_query(&request_id);
                return Ok(true);
            }
        };
        let store = crate::agent_exec_store::SignalAgentExecStore::new(self.db.clone());
        let changed = connection_id != selected.target_connection_id;
        let disposition = if selected.background {
            // A background command is settled only by a definitive answer;
            // an indeterminate one is left to the state reconcile and the
            // stop stays requested, and a finished one whose result is gone
            // ended without a retrievable result.
            match reply.state {
                ExecState::Indeterminate => None,
                _ => EdgeExecDisposition::settle_from_host_reply(&reply, false),
            }
        } else if reply.state.is_settled() {
            Some(EdgeExecDisposition::from_reconciled_state(&reply))
        } else {
            None
        };
        if let Some(mut disposition) = disposition {
            store
                .admit_file_changes(&selected.generation, &mut disposition)
                .await;
            if changed {
                store
                    .finalize_from_reconnected_host(
                        &selected.audience,
                        &connection_id,
                        &selected.generation,
                        &disposition,
                    )
                    .await?;
            } else {
                store
                    .finalize(&connection_id, &selected.generation, &disposition)
                    .await?;
            }
        }
        Ok(true)
    }

    pub async fn run(self) {
        let mut cursor = 0;
        loop {
            match self.scan_once(cursor).await {
                Ok((next, _)) => cursor = next.unwrap_or(0),
                Err(_) => {
                    cursor = 0;
                    log::warn!("[agent-exec] durable command stop scan unavailable");
                }
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    }
}

#[cfg(test)]
mod tests;
