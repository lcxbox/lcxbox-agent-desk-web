//! Coherent owner presentation; snapshot reads never invalidate execution CAS.

use super::*;
use crate::{
    agent_background_task_store,
    capability_grant_store::{SignalCapabilityGrantStore, computer_background},
    entity::agent_action_item,
};
use desk_agent_protocol::capability_grant::CapabilityGrant;
use desk_diagnose_core::dynamic_run::BackgroundTaskRecord;

struct DigestWriter<'a>(&'a mut Sha256);

impl std::io::Write for DigestWriter<'_> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.update(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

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

    /// Clients poll this, so an unchanged conversation must not take the SQLite
    /// writer. One WAL read transaction already sees a single consistent snapshot;
    /// the writer is only needed to persist a changed sequence and fingerprint.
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
            desk_diagnose_core::future::boxed(|| load_snapshot_on(&txn, run, actor, device, None))
                .await;
        // Nothing was written, so ending the read transaction cannot lose data.
        txn.rollback().await.ok();
        let loaded = loaded.map_err(|error| {
            log::warn!("[agent-snapshot] storage failed: phase=read, error={error}");
            internal("read Agent snapshot failed")
        })?;
        let reuse = match loaded {
            None => return Ok(None),
            Some(loaded) if loaded.is_current() => return Ok(Some(loaded.finish())),
            Some(loaded) => (
                loaded.row.version,
                loaded.row.lease_token,
                loaded.row.turn_state,
                loaded.session,
            ),
        };

        let txn = crate::db::begin_write(&self.db, crate::entity::agent_session::Entity)
            .await
            .map_err(|error| {
                log::warn!("[agent-snapshot] storage failed: phase=begin_write, error={error}");
                internal("begin Agent snapshot failed")
            })?;
        let result = desk_diagnose_core::future::boxed(|| async {
            let Some(loaded) = load_snapshot_on(
                &txn,
                run,
                actor,
                device,
                Some((reuse.0, reuse.1, reuse.2.as_str(), reuse.3)),
            )
            .await?
            else {
                return Ok(None);
            };
            if !loaded.is_current() {
                agent_session::Entity::update_many()
                    .filter(agent_session::Column::Id.eq(loaded.row.id))
                    .col_expr(agent_session::Column::SnapshotSeq, Expr::value(loaded.seq))
                    .col_expr(
                        agent_session::Column::SnapshotFingerprint,
                        Expr::value(loaded.fingerprint.clone()),
                    )
                    .exec(&txn)
                    .await?;
            }
            Ok::<_, sea_orm::DbErr>(Some(loaded.finish()))
        })
        .await;
        match result {
            Ok(snapshot) => {
                txn.commit()
                    .await
                    .map_err(|_| internal("commit Agent snapshot failed"))?;
                Ok(snapshot)
            }
            Err(error) => {
                log::warn!("[agent-snapshot] storage failed: phase=write, error={error}");
                txn.rollback()
                    .await
                    .map_err(|_| internal("rollback Agent snapshot failed"))?;
                Err(internal("read Agent snapshot failed"))
            }
        }
    }
}

/// One snapshot read inside a caller-owned transaction, before any write-back.
struct LoadedSnapshot {
    input_reports: Vec<desk_agent_protocol::exec::InputFileReport>,
    row: agent_session::Model,
    session: PersistedAgentSession,
    tasks: Vec<BackgroundTaskRecord>,
    grants: Vec<CapabilityGrant>,
    subagents: desk_agent_protocol::ai_agent::subagent::AiAgentDelegationSnapshot,
    goal: Option<desk_diagnose_core::goal::GoalRun>,
    pending_goal_open_request: Option<desk_diagnose_core::goal::GoalOpenRequest>,
    fingerprint: String,
    seq: i64,
}

impl LoadedSnapshot {
    fn is_current(&self) -> bool {
        self.row.snapshot_seq == Some(self.seq)
            && self.row.snapshot_fingerprint.as_deref() == Some(self.fingerprint.as_str())
    }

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
    reuse_session: Option<(i64, i64, &str, PersistedAgentSession)>,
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
    let session = match reuse_session {
        Some((version, lease_token, turn_state, session))
            if row.version == version
                && row.lease_token == lease_token
                && row.turn_state == turn_state =>
        {
            session
        }
        _ => PersistedAgentSession::decode_json(&row.state_json)
            .map_err(|_| sea_orm::DbErr::Custom("invalid Agent snapshot".into()))?,
    };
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
    // Every production write mutating `state_json` strictly advances `version`.
    let mut hasher = Sha256::new();
    hasher.update(row.version.to_le_bytes());
    hasher.update(row.lease_token.to_le_bytes());
    hasher.update((row.turn_state.len() as u64).to_le_bytes());
    hasher.update(row.turn_state.as_bytes());
    serde_json::to_writer(
        DigestWriter(&mut hasher),
        &(
            &tasks,
            &input_reports,
            &grants,
            &subagents,
            &goal,
            &pending_goal_open_request,
        ),
    )
    .map_err(|_| sea_orm::DbErr::Custom("encode Agent snapshot failed".into()))?;
    let fingerprint = format!("{:x}", hasher.finalize());
    let previous = row.snapshot_seq.unwrap_or(row.version).max(row.version);
    if previous < 0 {
        return Err(sea_orm::DbErr::Custom(
            "invalid Agent snapshot sequence".into(),
        ));
    }
    let seq = if row.snapshot_fingerprint.as_deref() == Some(&fingerprint) {
        previous
    } else {
        previous
            .checked_add(1)
            .ok_or_else(|| sea_orm::DbErr::Custom("Agent snapshot sequence exhausted".into()))?
    };
    Ok(Some(LoadedSnapshot {
        input_reports,
        row,
        session,
        tasks,
        grants,
        subagents,
        goal,
        pending_goal_open_request,
        fingerprint,
        seq,
    }))
}
