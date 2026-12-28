//! Coherent owner presentation; snapshot reads never take write locks or invalidate execution CAS.

use super::*;
use crate::{
    agent_background_task_store,
    capability_grant_store::{SignalCapabilityGrantStore, computer_background},
    entity::agent_action_item,
};
use desk_agent_protocol::capability_grant::CapabilityGrant;
use desk_diagnose_core::dynamic_run::BackgroundTaskRecord;

pub(crate) struct AgentSnapshot {
    pub session: SessionSnapshot,
    pub background_tasks: Vec<BackgroundTaskRecord>,
    pub capability_grants: Vec<CapabilityGrant>,
    pub goal: Option<desk_diagnose_core::goal::GoalRun>,
    pub pending_goal_open_request: Option<desk_diagnose_core::goal::GoalOpenRequest>,
    pub conversation_schema_version: Option<i32>,
    pub citation_source_device_ref: Option<String>,
}

impl SignalAgentSessionStore {
    /// Resolve an opaque recovery selector, not an execution authorization.
    /// The caller still reads/stops through the exact actor/device store path.
    pub(crate) async fn recovery_device(
        &self,
        run: &str,
        actor: &str,
    ) -> Result<Option<String>, AgentError> {
        let row = agent_session::Entity::find()
            .filter(agent_session::Column::ConversationId.eq(run))
            .filter(agent_session::Column::ActorId.eq(actor))
            .one(&self.db.read())
            .await
            .map_err(|_| internal("recovery lookup failed"))?;
        let Some(row) = row else { return Ok(None) };
        let session = PersistedAgentSession::decode_json(&row.state_json)
            .map_err(|_| internal("invalid recovery session"))?;
        if session.surface != AgentSessionSurface::AiAgent
            || session.actor_id != actor
            || session.device_id != row.device_id
            || session.conversation_id != run
            || session.version != row.version
            || session.lease_token as i64 != row.lease_token
        {
            return Ok(None);
        }
        Ok(Some(session.device_id))
    }

    /// Reads one coherent WAL snapshot without taking the SQLite writer.
    pub(crate) async fn read_agent_snapshot_for_subject(
        &self,
        run: &str,
        actor: &str,
        device: &str,
    ) -> Result<Option<AgentSnapshot>, AgentError> {
        let txn = self.db.read().begin().await.map_err(|error| {
            log::warn!("[agent-snapshot] storage failed: phase=begin_read, error={error}");
            internal("begin Agent snapshot failed")
        })?;
        let loaded =
            desk_diagnose_core::future::boxed(|| load_snapshot_on(&txn, run, actor, device)).await;
        // Nothing was written, so ending the read transaction cannot lose data.
        txn.rollback().await.ok();
        let loaded = loaded.map_err(|error| {
            log::warn!("[agent-snapshot] storage failed: phase=read, error={error}");
            internal("read Agent snapshot failed")
        })?;
        Ok(loaded.map(LoadedSnapshot::finish))
    }
}

/// One snapshot read inside a caller-owned read-only transaction.
struct LoadedSnapshot {
    input_reports: Vec<desk_agent_protocol::exec::InputFileReport>,
    row: agent_session::Model,
    session: PersistedAgentSession,
    tasks: Vec<BackgroundTaskRecord>,
    grants: Vec<CapabilityGrant>,
    subagents: desk_agent_protocol::ai_agent::subagent::AiAgentDelegationSnapshot,
    goal: Option<desk_diagnose_core::goal::GoalRun>,
    pending_goal_open_request: Option<desk_diagnose_core::goal::GoalOpenRequest>,
    seq: i64,
    session_generation: i64,
}

impl LoadedSnapshot {
    fn finish(self) -> AgentSnapshot {
        let conversation_schema_version = self.row.conversation_schema_version;
        let citation_source_device_ref = self
            .session
            .agent_data
            .as_ref()
            .filter(|data| !data.temporary)
            .map(|data| data.source_device_ref.clone());
        let mut snapshot = snapshot_from_session(self.row, self.session);
        snapshot.seq = self.seq;
        snapshot.session_generation = self.session_generation;
        snapshot.subagents = self.subagents;
        snapshot.input_reports = self.input_reports;
        AgentSnapshot {
            session: snapshot,
            background_tasks: self.tasks,
            capability_grants: self.grants,
            goal: self.goal,
            pending_goal_open_request: self.pending_goal_open_request,
            conversation_schema_version,
            citation_source_device_ref,
        }
    }
}

async fn load_snapshot_on(
    txn: &crate::config::connection::DatabaseTransaction,
    run: &str,
    actor: &str,
    device: &str,
) -> Result<Option<LoadedSnapshot>, sea_orm::DbErr> {
    let Some(row) = agent_session::Entity::find()
        .filter(agent_session::Column::ConversationId.eq(run))
        .filter(agent_session::Column::ActorId.eq(actor))
        .filter(agent_session::Column::DeviceId.eq(device))
        .one(txn)
        .await?
    else {
        return Ok(None);
    };
    let session = PersistedAgentSession::decode_json(&row.state_json)
        .map_err(|_| sea_orm::DbErr::Custom("invalid Agent snapshot".into()))?;
    if session.surface != AgentSessionSurface::AiAgent
        || session.actor_id != actor
        || session.device_id != device
        || session.conversation_id != run
        || (device.is_empty()
            && !session.has_admitted_personal_input()
            && session.context_attachments.is_empty()
            && session.file_scope.revision() == 0)
    {
        return Ok(None);
    }
    let now = u64::try_from(jiff::Timestamp::now().as_millisecond())
        .map_err(|_| sea_orm::DbErr::Custom("invalid snapshot clock".into()))?;
    let mut tasks = computer_background::list_on(txn, run, actor, device, now).await?;
    let mut query = agent_action_item::Entity::find()
        .filter(
            agent_action_item::Column::Kind.eq(agent_background_task_store::BACKGROUND_ACTION_KIND),
        )
        .filter(agent_action_item::Column::ConversationId.eq(run))
        .filter(agent_action_item::Column::ActorId.eq(actor))
        .order_by_asc(agent_action_item::Column::Id);
    if !device.is_empty() {
        query = query.filter(agent_action_item::Column::TargetDeviceId.eq(device));
    }
    let legacy = query.all(txn).await?;
    for task in legacy {
        tasks.push(agent_background_task_store::decode_record(&task)?);
    }
    let tasks = desk_diagnose_core::dynamic_run::bounded_background_task_projection(
        tasks,
        session.input_revision,
    );
    let grants = SignalCapabilityGrantStore::list_for_subject_on(txn, run, actor, device).await?;
    let subagents = crate::agent_subagent_store::snapshot_on(txn, &session).await?;
    let goal = crate::agent_goal_store::load_latest_for_subject(txn, run, actor, device).await?;
    let pending_goal_open_request =
        crate::agent_goal_open_store::pending_for_subject(txn, run, actor, device).await?;
    let input_reports =
        desk_agent_data_store::snapshot_input::reports::visible(txn, &session, now).await?;
    let clock = desk_agent_data_store::agent_view_clock::read_on(txn, run).await?;
    let seq = desk_agent_data_store::agent_view_clock::compose_seq(row.version, clock.seq)?;
    Ok(Some(LoadedSnapshot {
        input_reports,
        row,
        session,
        tasks,
        grants,
        subagents,
        goal,
        pending_goal_open_request,
        seq,
        session_generation: clock.generation,
    }))
}
