//! OSS SQLite CapabilityGrant issuance and atomic Prepare/DispatchIntent transactions.

use crate::config::connection::DatabaseConnection;
#[cfg(test)]
use desk_agent_data_store::entity_table::EntityTableExt;
use sea_orm::QuerySelect;
mod concrete_review;
use desk_diagnose_core::file_model_input::CallAuthority;
pub(crate) mod exemption_grant;
mod task_authority;
pub(crate) mod task_grant;
mod turn_status;

#[cfg(test)]
use desk_agent_protocol::capability_grant::CAPABILITY_GRANT_SCHEMA_VERSION;
use desk_agent_protocol::capability_grant::CapabilityGrant;
use desk_diagnose_core::{capability_grant::CapabilityGrantCall, session::PersistedAgentSession};
use sea_orm::sea_query::Expr;
use sea_orm::{
    ActiveModelTrait, ColumnTrait, DbErr, EntityTrait, QueryFilter, RuntimeErr, Set,
    TransactionTrait,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::entity::{
    agent_action_item, agent_capability_dispatch_outbox, agent_capability_grant,
    agent_grant_reservation, agent_session,
};

pub(crate) mod computer_background;
pub(crate) mod computer_binding;
pub(crate) mod computer_cancel;
pub(crate) mod computer_completion;
pub(crate) mod computer_delivery;
pub(crate) mod computer_export;
pub(crate) mod fresh_recovery;
pub(crate) mod scheduled_recovery;

pub const GRANT_STATUS_ACTIVE: &str = "active";
pub const GRANT_STATUS_REVOKED: &str = "revoked";
pub const RESERVATION_STATUS_RESERVED: &str = "reserved";
pub const RESERVATION_STATUS_COMMITTED: &str = "committed";
pub const RESERVATION_STATUS_RELEASED: &str = "released";
pub const CAPABILITY_WORK_KIND: &str = "capability_provider";
pub const CAPABILITY_WORK_PREPARED: &str = "capability_prepared";
pub const CAPABILITY_WORK_INTENT_RECORDED: &str = "capability_intent_recorded";
pub const CAPABILITY_WORK_DISPATCHING: &str = "capability_dispatching";
pub const CAPABILITY_WORK_SUCCEEDED: &str = "capability_succeeded";
pub const CAPABILITY_WORK_FAILED: &str = "capability_failed";
pub const CAPABILITY_WORK_OUTCOME_UNKNOWN: &str = "capability_outcome_unknown";
pub const CAPABILITY_WORK_SUPERSEDED: &str = "capability_superseded_before_intent";
pub const CAPABILITY_WORK_REVOKED: &str = "capability_revoked_before_intent";
pub const CAPABILITY_WORK_REVIEW_CLOSED: &str = "capability_review_closed_before_intent";
pub const DISPATCH_OUTBOX_PENDING: &str = "pending";
pub const DISPATCH_OUTBOX_SENDING: &str = "sending";
pub const DISPATCH_OUTBOX_COMPLETED: &str = "completed";
pub const DISPATCH_OUTBOX_OUTCOME_UNKNOWN: &str = "outcome_unknown";

const SQLITE_COMPLETION_BUSY_INITIAL_DELAY_MS: u64 = 5;
const SQLITE_COMPLETION_BUSY_MAX_DELAY_MS: u64 = 250;
const SQLITE_COMPLETION_BUSY_BUDGET_MS: u64 = 5_000;

fn retryable_sqlite_write_contention(error: &DbErr) -> bool {
    let runtime = match error {
        DbErr::Exec(runtime) | DbErr::Query(runtime) => runtime,
        _ => return false,
    };
    let RuntimeErr::SqlxError(error) = runtime else {
        return false;
    };
    let sea_orm::sqlx::Error::Database(database_error) = error.as_ref() else {
        return false;
    };
    database_error
        .code()
        .and_then(|code| code.parse::<i32>().ok())
        .is_some_and(|code| matches!(code & 0xff, 5 | 6))
}

#[cfg(test)]
fn pause_crash_fixture_before_commit(phase: &str) {
    const PHASE_ENV: &str = "DESK_SIGNAL_CAPABILITY_CRASH_PHASE";
    const MARKER_ENV: &str = "DESK_SIGNAL_CAPABILITY_CRASH_MARKER";
    if std::env::var(PHASE_ENV).ok().as_deref() != Some(phase) {
        return;
    }
    let marker = std::env::var(MARKER_ENV).expect("crash marker is configured");
    std::fs::write(marker, b"transaction-open").expect("write pre-commit crash marker");
    loop {
        std::thread::sleep(std::time::Duration::from_secs(60));
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreparedCapabilityPayload {
    pub proposal: Option<desk_diagnose_core::resolved_call::ActionProposal>,
    pub observed_authority: desk_diagnose_core::provider_preflight::ObservedCapabilityAuthority,
    pub source: CallAuthority,
    pub window_digest: Option<String>,
    pub reservation_id: String,
    pub call_id: String,
    pub generation: u64,
    pub input_revision: u64,
    pub input_watermark: u64,
    pub canonical_input_json: String,
    pub canonical_input_digest_sha256: String,
    pub provider_id: String,
    pub capability_id: String,
    pub tool_name: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreparedCapabilityCall {
    pub work_id: i64,
    pub reservation_id: String,
    pub call_id: String,
    pub generation: u64,
    pub idempotent_replay: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapabilityDispatchPayload {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub authorization: Option<desk_agent_protocol::agent_event::ToolAuthorization>,
    pub observed_authority: desk_diagnose_core::provider_preflight::ObservedCapabilityAuthority,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command_origin: Option<desk_diagnose_core::action_result::ActionResultOrigin>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command_receipt: Option<desk_diagnose_core::action_result::ActionResultReceipt>,
    /// Snapshot roots of the approved command plan; a device change report is
    /// admitted only against them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub command_snapshot_roots: Vec<desk_agent_protocol::exec::ExecSnapshotRoot>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) command_export: Option<computer_export::ComputerExportContext>,
    pub dispatch_id: String,
    pub source: CallAuthority,
    pub window_digest: Option<String>,
    pub reservation_id: String,
    pub work_id: i64,
    pub call_id: String,
    pub generation: u64,
    pub input_revision: u64,
    pub input_watermark: u64,
    pub canonical_input_json: String,
    pub canonical_input_digest_sha256: String,
    pub provider_id: String,
    pub capability_id: String,
    pub tool_name: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DispatchIntentResult {
    Recorded {
        dispatch_id: String,
        outbox_id: i64,
        idempotent_replay: bool,
    },
    SupersededBeforeIntent {
        work_id: i64,
        idempotent_replay: bool,
    },
    RevokedBeforeIntent {
        work_id: i64,
        idempotent_replay: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(clippy::large_enum_variant)]
pub enum DispatchClaimResult {
    Claimed(CapabilityDispatchPayload),
    OutcomeUnknown { dispatch_id: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CapabilityDispatchOutcome {
    Succeeded,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapabilityDispatchCompletion {
    pub dispatch_id: String,
    pub call_id: String,
    pub generation: u64,
    pub outcome: CapabilityDispatchOutcome,
    pub result_digest_sha256: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DispatchCompletionResult {
    pub work_id: i64,
    pub idempotent_replay: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DispatchUnknownResult {
    pub work_id: i64,
    pub idempotent_replay: bool,
}

#[derive(Debug, Clone)]
pub struct PrepareCapabilityCall<'a> {
    pub proposal: Option<desk_diagnose_core::resolved_call::ActionProposal>,
    pub source: CallAuthority,
    pub call_id: &'a str,
    pub turn_id: &'a str,
    pub input_revision: u64,
    pub input_watermark: u64,
    pub generation: u64,
    pub canonical_input_json: &'a str,
    pub call: CapabilityGrantCall<'a>,
    /// Set for a command call that needs no approval: the preparation issues
    /// the call's own one-shot grant (`grant_id`) before reserving it.
    pub exemption: Option<desk_agent_protocol::exec::ApprovalExemption>,
    pub window_digest: Option<String>,
}

impl PrepareCapabilityCall<'_> {
    fn require_grant(&self) -> Result<&str, DbErr> {
        self.source.grant_id().ok_or_else(missing_grant)
    }
}
impl PreparedCapabilityPayload {
    fn require_grant(&self) -> Result<&str, DbErr> {
        self.source.grant_id().ok_or_else(missing_grant)
    }
}
impl CapabilityDispatchPayload {
    pub(crate) fn require_grant(&self) -> Result<&str, DbErr> {
        self.source.grant_id().ok_or_else(missing_grant)
    }
}
fn missing_grant() -> DbErr {
    DbErr::Custom("operation requires a capability grant".into())
}

async fn validate_directory_on(
    txn: &crate::config::connection::DatabaseTransaction,
    session: &PersistedAgentSession,
    scope: &desk_diagnose_core::file_model_input::DirectoryReadAuthority,
    call: &CapabilityGrantCall<'_>,
) -> Result<(), DbErr> {
    scope
        .validate(session, call)
        .map_err(|_| DbErr::Custom("directory consent is unavailable".into()))?;
    check_child_on(txn, session).await
}
async fn check_child_on(
    txn: &crate::config::connection::DatabaseTransaction,
    session: &PersistedAgentSession,
) -> Result<(), DbErr> {
    if !session.agent_role.is_main() {
        crate::agent_subagent_store::lock_child_source_on(txn, session).await?;
        if !crate::agent_subagent_store::check_child_action_on(txn, session).await? {
            return Err(DbErr::Custom("child source unavailable".into()));
        }
    }
    Ok(())
}

pub enum CapabilityPreparation {
    Ready(PreparedCapabilityCall),
    PermissionRequired(desk_diagnose_core::dynamic_run::PermissionRequest),
}

#[derive(Clone)]
pub struct SignalCapabilityGrantStore {
    db: DatabaseConnection,
}

impl SignalCapabilityGrantStore {
    pub fn new(db: DatabaseConnection) -> Self {
        Self { db }
    }

    pub async fn issue(
        &self,
        grant: &CapabilityGrant,
    ) -> Result<agent_capability_grant::Model, DbErr> {
        Self::issue_on(&self.db, grant).await
    }

    /// Participate in the caller's authority/budget/work transaction. This primitive
    /// persists a validated grant; current actor policy and dispatch remain caller checks.
    pub async fn issue_on<C: sea_orm::ConnectionTrait + crate::config::ConfigConnection>(
        db: &C,
        grant: &CapabilityGrant,
    ) -> Result<agent_capability_grant::Model, DbErr> {
        grant
            .validate()
            .map_err(|error| DbErr::Custom(format!("invalid capability grant: {error}")))?;
        if let Some(existing) = agent_capability_grant::Entity::find()
            .filter(agent_capability_grant::Column::GrantId.eq(&grant.grant_id))
            .one(db)
            .await?
        {
            decode_grant(&existing)?;
            let issued: CapabilityGrant =
                serde_json::from_str(&existing.issued_payload_json).map_err(json_error)?;
            if &issued == grant {
                return Ok(existing);
            }
            return Err(DbErr::Custom(
                "grant id is already bound to different authority".into(),
            ));
        }
        agent_capability_grant::ActiveModel {
            grant_id: Set(grant.grant_id.clone()),
            actor_id: Set(grant.actor_id.clone()),
            run_id: Set(grant.run_id.clone()),
            provider_id: Set(grant.provider_id.clone()),
            tool_name: Set(grant.tool_name.clone()),
            status: Set(GRANT_STATUS_ACTIVE.into()),
            remaining_uses: Set(i32::try_from(grant.remaining_uses)
                .map_err(|_| DbErr::Custom("grant uses exceed SQLite range".into()))?),
            issued_payload_json: Set(serde_json::to_string(grant).map_err(json_error)?),
            payload_json: Set(serde_json::to_string(grant).map_err(json_error)?),
            payload_schema_version: Set(i32::from(grant.schema_version)),
            version: Set(1),
            created_at: Set(timestamp(grant.issued_at_unix_ms)?),
            updated_at: Set(timestamp(grant.issued_at_unix_ms)?),
            ..Default::default()
        }
        .insert(db)
        .await
    }

    pub async fn list_for_subject(
        &self,
        run_id: &str,
        actor_id: &str,
        target_device_id: &str,
    ) -> Result<Vec<CapabilityGrant>, DbErr> {
        Self::list_for_subject_on(&self.db, run_id, actor_id, target_device_id).await
    }

    /// List grants belonging to a session for display/snapshot projection.
    /// Personal and workbench sessions (`session_device_id == ""`) return all
    /// grants for `(run_id, actor_id)` regardless of target device.
    pub(crate) async fn list_for_session_on<
        C: sea_orm::ConnectionTrait + crate::config::ConfigConnection,
    >(
        db: &C,
        run_id: &str,
        actor_id: &str,
        session_device_id: &str,
    ) -> Result<Vec<CapabilityGrant>, DbErr> {
        let rows = agent_capability_grant::Entity::find()
            .filter(agent_capability_grant::Column::RunId.eq(run_id))
            .filter(agent_capability_grant::Column::ActorId.eq(actor_id))
            .all(db)
            .await?;
        let mut grants = Vec::with_capacity(rows.len());
        for row in rows {
            let grant = decode_grant(&row)?;
            if session_device_id.is_empty() || grant.target_device_id == session_device_id {
                grants.push(grant);
            }
        }
        grants.sort_by(|left, right| left.grant_id.cmp(&right.grant_id));
        Ok(grants)
    }

    pub(crate) async fn list_for_subject_on<
        C: sea_orm::ConnectionTrait + crate::config::ConfigConnection,
    >(
        db: &C,
        run_id: &str,
        actor_id: &str,
        target_device_id: &str,
    ) -> Result<Vec<CapabilityGrant>, DbErr> {
        let rows = agent_capability_grant::Entity::find()
            .filter(agent_capability_grant::Column::RunId.eq(run_id))
            .filter(agent_capability_grant::Column::ActorId.eq(actor_id))
            .all(db)
            .await?;
        let mut grants = Vec::with_capacity(rows.len());
        for row in rows {
            let grant = decode_grant(&row)?;
            if grant.target_device_id == target_device_id {
                grants.push(grant);
            }
        }
        grants.sort_by(|left, right| left.grant_id.cmp(&right.grant_id));
        Ok(grants)
    }

    /// The first of `grants` that admits this call. A text read repeating an
    /// previous use of a grant takes no use, so that grant stays a
    /// candidate after its uses are spent; Prepare decides again under its
    /// write transaction.
    pub async fn find_candidate<'a>(
        &self,
        grants: &'a [CapabilityGrant],
        call: &CapabilityGrantCall<'_>,
    ) -> Result<Option<&'a CapabilityGrant>, DbErr> {
        for grant in grants {
            let consumes_use = grant.use_policy.consumes_uses()
                && reusable_origin_on(&self.db, grant, call).await?.is_none();
            if !desk_diagnose_core::capability_grant::is_capability_grant_candidate_for_use(
                grant,
                call,
                consumes_use,
            ) {
                continue;
            }
            let needs_parent_check = grant.issued_by.ai_approval().is_some()
                || matches!(
                    grant.issued_by,
                    desk_agent_protocol::capability_grant::CapabilityGrantIssuer::OwnerNoReview(_)
                );
            if needs_parent_check {
                let txn = self.db.begin_named().await?;
                let session_row = agent_session::Entity::find()
                    .filter(agent_session::Column::ConversationId.eq(call.run_id))
                    .one(&txn)
                    .await?;
                let valid = if let Some(row) = session_row {
                    let session = PersistedAgentSession::decode_json(&row.state_json)
                        .map_err(|e| DbErr::Custom(format!("invalid session: {e}")))?;
                    let check = if grant.issued_by.ai_approval().is_some() {
                        crate::agent_approval_store::current_grant_parent_with_deadline_on(
                            &txn,
                            &session,
                            grant,
                            call.now_unix_ms,
                        )
                        .await
                        .map(|_| ())
                    } else {
                        crate::agent_approval_store::current_no_review_parent_on(
                            &txn, &session, grant,
                        )
                        .await
                        .map(|_| ())
                    };
                    match check {
                        Ok(()) => true,
                        Err(DbErr::Custom(_)) => false,
                        Err(err) => {
                            txn.rollback().await.ok();
                            return Err(err);
                        }
                    }
                } else {
                    false
                };
                txn.rollback().await.ok();
                if !valid {
                    continue;
                }
            }
            return Ok(Some(grant));
        }
        Ok(None)
    }

    pub async fn reusable_read_grant_ids(
        &self,
        run_id: &str,
        grants: &[CapabilityGrant],
    ) -> Result<std::collections::BTreeSet<String>, DbErr> {
        use agent_grant_reservation as uses;
        use sea_orm::QuerySelect;
        let ids: Vec<_> = grants
            .iter()
            .filter(|g| desk_diagnose_core::capability_grant::shares_read_use(g))
            .map(|g| g.grant_id.as_str())
            .collect();
        if ids.is_empty() {
            return Ok(Default::default());
        }
        let rows = uses::Entity::find()
            .select_only()
            .column(uses::Column::GrantId)
            .distinct()
            .filter(uses::Column::RunId.eq(run_id))
            .filter(uses::Column::GrantId.is_in(ids))
            .filter(uses::Column::State.ne(RESERVATION_STATUS_RELEASED))
            .into_tuple::<String>()
            .all(&self.db)
            .await?;
        Ok(rows.into_iter().collect())
    }

    pub async fn filter_live_ai_parents(
        &self,
        run_id: &str,
        grants: Vec<CapabilityGrant>,
        now_unix_ms: u64,
    ) -> Result<Vec<CapabilityGrant>, DbErr> {
        let needs_check = |g: &CapabilityGrant| {
            g.issued_by.ai_approval().is_some()
                || matches!(
                    g.issued_by,
                    desk_agent_protocol::capability_grant::CapabilityGrantIssuer::OwnerNoReview(_)
                )
        };
        if !grants.iter().any(needs_check) {
            return Ok(grants);
        }
        let txn = self.db.begin_named().await?;
        let session_row = agent_session::Entity::find()
            .filter(agent_session::Column::ConversationId.eq(run_id))
            .one(&txn)
            .await?;
        let session = session_row
            .as_ref()
            .map(|row| PersistedAgentSession::decode_json(&row.state_json))
            .transpose()
            .map_err(|e| DbErr::Custom(format!("invalid session: {e}")))?;
        let mut live = Vec::with_capacity(grants.len());
        for grant in grants {
            if needs_check(&grant) {
                let Some(session) = session.as_ref() else {
                    continue;
                };
                let check = if grant.issued_by.ai_approval().is_some() {
                    crate::agent_approval_store::current_grant_parent_with_deadline_on(
                        &txn,
                        session,
                        &grant,
                        now_unix_ms,
                    )
                    .await
                    .map(|_| ())
                } else {
                    crate::agent_approval_store::current_no_review_parent_on(&txn, session, &grant)
                        .await
                        .map(|_| ())
                };
                match check {
                    Ok(()) => live.push(grant),
                    Err(DbErr::Custom(_)) => continue,
                    Err(err) => {
                        txn.rollback().await.ok();
                        return Err(err);
                    }
                }
            } else {
                live.push(grant);
            }
        }
        txn.rollback().await.ok();
        Ok(live)
    }

    /// Return the grant already frozen into a Prepared-or-later call. This lets
    /// a safe pre-intent replay reuse the original reservation authority instead
    /// of minting a second policy-auto grant for the same stable call id.
    pub async fn prepared_grant_id(&self, call_id: &str) -> Result<Option<String>, DbErr> {
        self.prepared_authority(call_id)
            .await?
            .map(|source| match source {
                CallAuthority::Grant(id) => Ok(id),
                CallAuthority::Directory(_) => {
                    Err(DbErr::Custom("expected grant-backed work".into()))
                }
            })
            .transpose()
    }

    pub async fn prepared_authority(&self, call_id: &str) -> Result<Option<CallAuthority>, DbErr> {
        let Some(work) = agent_action_item::Entity::find()
            .filter(agent_action_item::Column::Kind.eq(CAPABILITY_WORK_KIND))
            .filter(agent_action_item::Column::ActionRequestId.eq(call_id))
            .one(&self.db)
            .await?
        else {
            return Ok(None);
        };
        Ok(Some(decode_prepared_payload(&work)?.source))
    }

    pub(crate) async fn prepared_has_dispatch_intent(
        &self,
        call_id: &str,
        work_id: i64,
    ) -> Result<bool, DbErr> {
        Ok(agent_capability_dispatch_outbox::Entity::find()
            .filter(agent_capability_dispatch_outbox::Column::CallId.eq(call_id))
            .filter(agent_capability_dispatch_outbox::Column::WorkId.eq(work_id))
            .one(&self.db)
            .await?
            .is_some())
    }

    /// A reviewer denial or human handoff has no dispatch intent. Release its
    /// reserved grant use and close the stable call so another call must carry
    /// a new identity and receive its own review.
    pub(crate) async fn close_prepared_after_review(
        &self,
        call_id: &str,
        work_id: i64,
        now_unix_ms: u64,
        resolution: &str,
    ) -> Result<(), DbErr> {
        if !matches!(
            resolution,
            "ai_review_denied" | "ai_review_unavailable" | "ai_review_limited"
        ) {
            return Err(DbErr::Custom("invalid concrete review closure".into()));
        }
        let txn = crate::db::begin_write(&self.db, agent_action_item::Entity).await?;
        let (reservation, work) = load_prepared(&txn, call_id)
            .await?
            .ok_or_else(|| DbErr::Custom("prepared capability call is missing".into()))?;
        if work.id != work_id
            || work.kind != CAPABILITY_WORK_KIND
            || work.action_request_id != call_id
            || reservation.state != RESERVATION_STATUS_RESERVED
            || work.status != CAPABILITY_WORK_PREPARED
            || agent_capability_dispatch_outbox::Entity::find()
                .filter(agent_capability_dispatch_outbox::Column::CallId.eq(call_id))
                .one(&txn)
                .await?
                .is_some()
        {
            return Err(DbErr::Custom(
                "capability call is no longer unstarted".into(),
            ));
        }
        release_before_intent(
            &txn,
            &reservation,
            &work,
            now_unix_ms,
            CAPABILITY_WORK_REVIEW_CLOSED,
            resolution,
        )
        .await?;
        desk_agent_data_store::agent_view_clock::bump_on(&txn, &work.conversation_id).await?;
        txn.commit().await?;
        Ok(())
    }

    #[cfg(test)]
    pub async fn revoke(
        &self,
        grant_id: &str,
        actor_id: &str,
        target_device_id: &str,
        now_unix_ms: u64,
        reason: &str,
    ) -> Result<CapabilityGrant, DbErr> {
        self.revoke_inner(
            grant_id,
            actor_id,
            target_device_id,
            None,
            now_unix_ms,
            reason,
        )
        .await
    }

    pub async fn revoke_for_run(
        &self,
        grant_id: &str,
        actor_id: &str,
        target_device_id: &str,
        run_id: &str,
        now_unix_ms: u64,
        reason: &str,
    ) -> Result<CapabilityGrant, DbErr> {
        self.revoke_inner(
            grant_id,
            actor_id,
            target_device_id,
            Some(run_id),
            now_unix_ms,
            reason,
        )
        .await
    }

    async fn revoke_inner(
        &self,
        grant_id: &str,
        actor_id: &str,
        target_device_id: &str,
        run_id: Option<&str>,
        now_unix_ms: u64,
        reason: &str,
    ) -> Result<CapabilityGrant, DbErr> {
        if reason.trim().is_empty() || reason.len() > 512 || reason.chars().any(char::is_control) {
            return Err(DbErr::Custom(
                "invalid capability grant revocation reason".into(),
            ));
        }
        let txn = crate::db::begin_write(&self.db, crate::entity::agent_session::Entity).await?;
        let row = agent_capability_grant::Entity::find()
            .filter(agent_capability_grant::Column::GrantId.eq(grant_id))
            .one(&txn)
            .await?
            .ok_or_else(|| DbErr::Custom("capability grant was not found".into()))?;
        let mut grant = decode_grant(&row)?;
        let device_matches = if target_device_id.is_empty() && run_id.is_some() {
            true
        } else {
            grant.target_device_id == target_device_id
        };
        if grant.actor_id != actor_id
            || !device_matches
            || run_id.is_some_and(|run_id| grant.run_id != run_id)
        {
            txn.rollback().await.ok();
            return Err(DbErr::Custom("capability grant subject mismatch".into()));
        }
        if grant.revoked_at_unix_ms.is_some() {
            txn.rollback().await.ok();
            return Ok(grant);
        }
        if now_unix_ms < grant.issued_at_unix_ms {
            txn.rollback().await.ok();
            return Err(DbErr::Custom("revocation predates grant issuance".into()));
        }
        grant.revoked_at_unix_ms = Some(now_unix_ms);
        grant.revoked_reason = Some(reason.trim().to_string());
        grant
            .validate()
            .map_err(|error| DbErr::Custom(format!("invalid revoked grant: {error}")))?;
        let now = timestamp(now_unix_ms)?;
        let updated = agent_capability_grant::Entity::update_many()
            .col_expr(
                agent_capability_grant::Column::Status,
                Expr::value(GRANT_STATUS_REVOKED),
            )
            .col_expr(
                agent_capability_grant::Column::PayloadJson,
                Expr::value(serde_json::to_string(&grant).map_err(json_error)?),
            )
            .col_expr(
                agent_capability_grant::Column::Version,
                Expr::value(row.version + 1),
            )
            .col_expr(agent_capability_grant::Column::UpdatedAt, Expr::value(now))
            .filter(agent_capability_grant::Column::Id.eq(row.id))
            .filter(agent_capability_grant::Column::Version.eq(row.version))
            .filter(agent_capability_grant::Column::Status.eq(GRANT_STATUS_ACTIVE))
            .exec(&txn)
            .await?;
        if updated.rows_affected != 1 {
            txn.rollback().await.ok();
            return Err(DbErr::Custom(
                "capability grant revocation conflicted".into(),
            ));
        }
        if grant.tool_name == desk_agent_protocol::tool_names::DIRECTORY_CREATE
            && let Some(row) = agent_session::Entity::find()
                .filter(agent_session::Column::ConversationId.eq(&grant.run_id))
                .one(&txn)
                .await?
        {
            let mut state = PersistedAgentSession::decode_json(&row.state_json)
                .map_err(|_| DbErr::Custom("invalid directory session".into()))?;
            if desk_diagnose_core::work_directory::revoke(&mut state, grant_id) {
                state.version = row.version + 1;
                let projection =
                    crate::agent_session_store::AgentSessionProjection::from_session(&state);
                let json = state
                    .encode_json_for_storage()
                    .map_err(|_| DbErr::Custom("encode directory revocation".into()))?;
                crate::agent_session_store::apply_projection_to_update(
                    agent_session::Entity::update_many()
                        .col_expr(agent_session::Column::StateJson, Expr::value(json))
                        .col_expr(agent_session::Column::Version, Expr::value(state.version))
                        .filter(agent_session::Column::ConversationId.eq(&grant.run_id)),
                    &projection,
                )
                .exec(&txn)
                .await?;
            }
        }
        desk_agent_data_store::agent_view_clock::bump_on(&txn, &grant.run_id).await?;
        txn.commit().await?;
        Ok(grant)
    }

    /// Atomically reserve one use and create the ToolCall/work/generation facts.
    /// No outbox or dispatch intent exists after this method returns.
    pub async fn prepare(
        &self,
        request: PrepareCapabilityCall<'_>,
    ) -> Result<PreparedCapabilityCall, DbErr> {
        let registry = desk_diagnose_core::ai_agent::ai_agent_provider_registry();
        match self.prepare_outcome(request, &registry).await? {
            CapabilityPreparation::Ready(work) => Ok(work),
            CapabilityPreparation::PermissionRequired(_) => {
                Err(DbErr::Custom("task permission decision required".into()))
            }
        }
    }

    // Keep child execution state on the heap instead of embedding it in each caller.
    #[inline(never)]
    pub fn prepare_outcome<'a>(
        &'a self,
        request: PrepareCapabilityCall<'a>,
        registry: &'a desk_diagnose_core::provider_registry::ProviderRegistry,
    ) -> std::pin::Pin<
        Box<impl std::future::Future<Output = Result<CapabilityPreparation, DbErr>> + 'a>,
    > {
        Box::pin(self.prepare_outcome_inner(request, registry))
    }

    async fn prepare_outcome_inner(
        &self,
        request: PrepareCapabilityCall<'_>,
        registry: &desk_diagnose_core::provider_registry::ProviderRegistry,
    ) -> Result<CapabilityPreparation, DbErr> {
        validate_prepare(&request)?;
        let txn = desk_diagnose_core::future::boxed(|| async {
            crate::db::begin_write(&self.db, crate::entity::agent_session::Entity).await
        })
        .await?;
        if let Some(existing) = desk_diagnose_core::future::boxed(|| async {
            load_prepared(&txn, request.call_id).await
        })
        .await?
        {
            let prepared = validate_replay(&existing, &request)?;
            desk_diagnose_core::future::boxed(|| async { txn.rollback().await })
                .await
                .ok();
            return Ok(CapabilityPreparation::Ready(prepared));
        }
        let mut directory_scope_ready = request.source.grant_id().is_some();
        if let Some(row) = desk_diagnose_core::future::boxed(|| async {
            crate::schedule_store::lock_action_session(&txn, request.call.run_id).await
        })
        .await?
        {
            let session = PersistedAgentSession::decode_json(&row.state_json)
                .map_err(|error| DbErr::Custom(format!("invalid Provider session: {error:?}")))?;
            if let Some(exemption) = request.exemption {
                desk_diagnose_core::future::boxed(|| async {
                    exemption_grant::issue_on(&txn, &session, &request, exemption).await
                })
                .await?;
            } else if let CallAuthority::Directory(scope) = &request.source {
                validate_directory_on(&txn, &session, scope, &request.call).await?;
                directory_scope_ready = true;
            } else if session.trigger_origin
                == desk_diagnose_core::session::TriggerOrigin::ScheduledTask
                && let Some(candidate) = desk_diagnose_core::future::boxed(|| async {
                    task_grant::issue_on(&txn, &session, &request, registry).await
                })
                .await?
            {
                desk_diagnose_core::future::boxed(|| async { txn.rollback().await }).await?;
                return Ok(CapabilityPreparation::PermissionRequired(candidate));
            }
        }
        if !directory_scope_ready {
            desk_diagnose_core::future::boxed(|| async { txn.rollback().await })
                .await
                .ok();
            return Err(DbErr::Custom("directory scope session missing".into()));
        }
        let reservation_id = match &request.source {
            CallAuthority::Directory(_) => stable_id("directory-read", request.call_id),
            CallAuthority::Grant(id) => {
                stable_id("reservation", &format!("{}:{}", id, request.call_id))
            }
        };
        let origin_reservation_id = if let CallAuthority::Grant(grant_id) = &request.source {
            let grant_row = desk_diagnose_core::future::boxed(|| async {
                agent_capability_grant::Entity::find()
                    .filter(agent_capability_grant::Column::GrantId.eq(grant_id))
                    .one(&txn)
                    .await
            })
            .await?
            .ok_or_else(|| DbErr::Custom("capability grant was not found".into()))?;
            if grant_row.status != GRANT_STATUS_ACTIVE {
                desk_diagnose_core::future::boxed(|| async { txn.rollback().await })
                    .await
                    .ok();
                return Err(DbErr::Custom("capability grant is not active".into()));
            }
            let mut grant = decode_grant(&grant_row)?;
            let matched_origin = reusable_origin_on(&txn, &grant, &request.call).await?;
            let consumes_use = grant.use_policy.consumes_uses() && matched_origin.is_none();
            desk_diagnose_core::future::boxed(|| async {
                task_authority::match_current_on(&txn, &grant, &request.call, !consumes_use).await
            })
            .await
            .map_err(|reason| {
                DbErr::Custom(format!("capability grant does not match call: {reason:?}"))
            })?;
            if consumes_use && (grant.remaining_uses == 0 || grant_row.remaining_uses <= 0) {
                desk_diagnose_core::future::boxed(|| async { txn.rollback().await })
                    .await
                    .ok();
                return Err(DbErr::Custom("capability grant is exhausted".into()));
            }
            let now = timestamp(request.call.now_unix_ms)?;
            if consumes_use {
                grant.remaining_uses -= 1;
            }
            let remaining = i32::try_from(grant.remaining_uses)
                .map_err(|_| DbErr::Custom("grant uses exceed SQLite range".into()))?;
            let updated = desk_diagnose_core::future::boxed(|| async {
                agent_capability_grant::Entity::update_many()
                    .col_expr(
                        agent_capability_grant::Column::RemainingUses,
                        Expr::value(remaining),
                    )
                    .col_expr(
                        agent_capability_grant::Column::PayloadJson,
                        Expr::value(serde_json::to_string(&grant).map_err(json_error)?),
                    )
                    .col_expr(
                        agent_capability_grant::Column::Version,
                        Expr::value(grant_row.version + 1),
                    )
                    .col_expr(agent_capability_grant::Column::UpdatedAt, Expr::value(now))
                    .filter(agent_capability_grant::Column::Id.eq(grant_row.id))
                    .filter(agent_capability_grant::Column::Version.eq(grant_row.version))
                    .filter(
                        agent_capability_grant::Column::RemainingUses.eq(grant_row.remaining_uses),
                    )
                    .exec(&txn)
                    .await
            })
            .await?;
            if updated.rows_affected != 1 {
                desk_diagnose_core::future::boxed(|| async { txn.rollback().await })
                    .await
                    .ok();
                return Err(DbErr::Custom(
                    "capability grant reservation conflicted".into(),
                ));
            }
            Some(matched_origin.unwrap_or_else(|| reservation_id.clone()))
        } else {
            None
        };
        let payload = PreparedCapabilityPayload {
            proposal: request.proposal.clone(),
            observed_authority:
                desk_diagnose_core::provider_preflight::ObservedCapabilityAuthority::from_call(
                    &request.call,
                ),
            source: request.source.clone(),
            window_digest: request.window_digest.clone(),
            reservation_id: reservation_id.clone(),
            call_id: request.call_id.to_string(),
            generation: request.generation,
            input_revision: request.input_revision,
            input_watermark: request.input_watermark,
            canonical_input_json: request.canonical_input_json.to_string(),
            canonical_input_digest_sha256: request.call.canonical_input_digest_sha256.to_string(),
            provider_id: request.call.provider_id.to_string(),
            capability_id: request.call.capability_id.to_string(),
            tool_name: request.call.tool_name.to_string(),
        };
        let now = timestamp(request.call.now_unix_ms)?;
        let work = desk_diagnose_core::future::boxed(|| async {
            agent_action_item::ActiveModel {
                kind: Set(CAPABILITY_WORK_KIND.into()),
                action_request_id: Set(request.call_id.to_string()),
                exec_request_id: Set(None),
                conversation_id: Set(request.call.run_id.to_string()),
                turn_id: Set(request.turn_id.to_string()),
                tool_call_id: Set(request.call_id.to_string()),
                actor_id: Set(request.call.actor_id.to_string()),
                target_device_id: Set(request.call.target_device_id.to_string()),
                status: Set(CAPABILITY_WORK_PREPARED.into()),
                attempt: Set(0),
                execution_id: Set(Some(format!(
                    "capability:{}:{}",
                    request.call_id, request.generation
                ))),
                draft_hash: Set(request.call.canonical_input_digest_sha256.to_string()),
                policy_revision: Set(request.call.policy_revision),
                is_side_effecting: Set(request.call.effect.is_side_effecting()),
                payload_json: Set(serde_json::to_string(&payload).map_err(json_error)?),
                payload_schema_version: Set(3),
                completion_event_id: Set(desk_diagnose_core::native_ids::capability_completion(
                    request.call_id,
                )),
                completion_delivery_state: Set("pending".into()),
                created_at: Set(now),
                updated_at: Set(now),
                ..Default::default()
            }
            .insert(&txn)
            .await
        })
        .await?;
        desk_diagnose_core::future::boxed(|| async {
            agent_grant_reservation::ActiveModel {
                reservation_id: Set(reservation_id.clone()),
                origin_reservation_id: Set(origin_reservation_id),
                grant_id: Set(request.source.grant_id().map(str::to_owned)),
                run_id: Set(request.call.run_id.to_string()),
                call_id: Set(request.call_id.to_string()),
                work_id: Set(work.id),
                canonical_input_digest_sha256: Set(request
                    .call
                    .canonical_input_digest_sha256
                    .to_string()),
                state: Set(RESERVATION_STATUS_RESERVED.into()),
                generation: Set(i64::try_from(request.generation)
                    .map_err(|_| DbErr::Custom("generation exceeds SQLite range".into()))?),
                created_at: Set(now),
                updated_at: Set(now),
                ..Default::default()
            }
            .insert(&txn)
            .await
        })
        .await?;
        #[cfg(test)]
        pause_crash_fixture_before_commit("prepare_before_commit");
        desk_agent_data_store::agent_view_clock::bump_on(&txn, request.call.run_id).await?;
        desk_diagnose_core::future::boxed(|| async { txn.commit().await }).await?;
        Ok(CapabilityPreparation::Ready(PreparedCapabilityCall {
            work_id: work.id,
            reservation_id,
            call_id: request.call_id.to_string(),
            generation: request.generation,
            idempotent_replay: false,
        }))
    }

    /// Atomically freeze a provider dispatch intent with its exact input bytes.
    ///
    /// A newer durably accepted user input wins before this transaction: the
    /// reservation is released and the use is restored. After the outbox row is
    /// committed the use is never restored automatically, including after a
    /// crash, because external execution may already have happened.
    pub async fn record_dispatch_intent(
        &self,
        request: PrepareCapabilityCall<'_>,
    ) -> Result<DispatchIntentResult, DbErr> {
        desk_diagnose_core::future::boxed(|| self.record_dispatch_intent_for_target(request, None))
            .await
    }

    pub(crate) async fn record_dispatch_intent_for_target(
        &self,
        request: PrepareCapabilityCall<'_>,
        selected: Option<&desk_diagnose_core::action_turn_fence::AgentTurnFence>,
    ) -> Result<DispatchIntentResult, DbErr> {
        validate_prepare(&request)?;
        let txn = desk_diagnose_core::future::boxed(|| async {
            crate::db::begin_write(&self.db, crate::entity::agent_session::Entity).await
        })
        .await?;
        let existing = desk_diagnose_core::future::boxed(|| async {
            load_prepared(&txn, request.call_id).await
        })
        .await?
        .ok_or_else(|| DbErr::Custom("capability call was not prepared".into()))?;
        validate_replay(&existing, &request)?;
        let (reservation, work) = existing;

        if reservation.state == RESERVATION_STATUS_RELEASED
            && work.status == CAPABILITY_WORK_SUPERSEDED
        {
            desk_diagnose_core::future::boxed(|| async { txn.rollback().await })
                .await
                .ok();
            return Ok(DispatchIntentResult::SupersededBeforeIntent {
                work_id: work.id,
                idempotent_replay: true,
            });
        }
        if reservation.state == RESERVATION_STATUS_RELEASED
            && work.status == CAPABILITY_WORK_REVOKED
        {
            desk_diagnose_core::future::boxed(|| async { txn.rollback().await })
                .await
                .ok();
            return Ok(DispatchIntentResult::RevokedBeforeIntent {
                work_id: work.id,
                idempotent_replay: true,
            });
        }
        if let Some(outbox) = desk_diagnose_core::future::boxed(|| async {
            agent_capability_dispatch_outbox::Entity::find()
                .filter(agent_capability_dispatch_outbox::Column::CallId.eq(request.call_id))
                .one(&txn)
                .await
        })
        .await?
        {
            validate_outbox_replay(&outbox, &reservation, &work, &request)?;
            desk_diagnose_core::future::boxed(|| async { txn.rollback().await })
                .await
                .ok();
            return Ok(DispatchIntentResult::Recorded {
                dispatch_id: outbox.dispatch_id,
                outbox_id: outbox.id,
                idempotent_replay: true,
            });
        }
        if reservation.state != RESERVATION_STATUS_RESERVED
            || work.status != CAPABILITY_WORK_PREPARED
        {
            desk_diagnose_core::future::boxed(|| async { txn.rollback().await })
                .await
                .ok();
            return Err(DbErr::Custom(
                "prepared capability call has an invalid pre-intent state".into(),
            ));
        }

        let session_row = desk_diagnose_core::future::boxed(|| async {
            crate::schedule_store::lock_action_session(&txn, request.call.run_id).await
        })
        .await?
        .ok_or_else(|| DbErr::Custom("authoritative agent session was not found".into()))?;
        let session =
            PersistedAgentSession::decode_json(&session_row.state_json).map_err(|error| {
                DbErr::Custom(format!("invalid authoritative agent session: {error}"))
            })?;
        let session_device_id = if selected.is_some() {
            session.device_id.as_str()
        } else {
            request.call.target_device_id
        };
        if session.actor_id != request.call.actor_id
            || session.device_id != session_device_id
            || session_row.actor_id != request.call.actor_id
            || session_row.device_id != session_device_id
        {
            desk_diagnose_core::future::boxed(|| async { txn.rollback().await })
                .await
                .ok();
            return Err(DbErr::Custom(
                "capability call no longer belongs to the authoritative session subject".into(),
            ));
        }
        if let Some(held) = selected {
            desk_diagnose_core::future::boxed(|| {
                validate_selected_dispatch(&txn, &request, &session_row, &session, held)
            })
            .await?;
        }
        let prepared_payload = decode_prepared_payload(&work)?;
        if session.input_revision != prepared_payload.input_revision
            || session.latest_input_seq != prepared_payload.input_watermark
        {
            desk_diagnose_core::future::boxed(|| async {
                release_before_intent(
                    &txn,
                    &reservation,
                    &work,
                    request.call.now_unix_ms,
                    CAPABILITY_WORK_SUPERSEDED,
                    "newer_user_input_before_dispatch_intent",
                )
                .await
            })
            .await?;
            desk_agent_data_store::agent_view_clock::bump_on(&txn, &work.conversation_id).await?;
            desk_diagnose_core::future::boxed(|| async { txn.commit().await }).await?;
            return Ok(DispatchIntentResult::SupersededBeforeIntent {
                work_id: work.id,
                idempotent_replay: false,
            });
        }

        let authorization = if let CallAuthority::Directory(scope) = &request.source {
            if let Err(err) = validate_directory_on(&txn, &session, scope, &request.call).await {
                release_before_intent(
                    &txn,
                    &reservation,
                    &work,
                    request.call.now_unix_ms,
                    CAPABILITY_WORK_REVOKED,
                    "directory_revoked_before_intent",
                )
                .await?;
                desk_agent_data_store::agent_view_clock::bump_on(&txn, &work.conversation_id)
                    .await?;
                txn.commit().await?;
                return Err(err);
            }
            Some(scope.authorization())
        } else {
            let grant_id = request.require_grant()?;
            let grant_row = desk_diagnose_core::future::boxed(|| async {
                agent_capability_grant::Entity::find()
                    .filter(agent_capability_grant::Column::GrantId.eq(grant_id))
                    .one(&txn)
                    .await
            })
            .await?
            .ok_or_else(|| DbErr::Custom("capability grant was not found".into()))?;
            if grant_row.status != GRANT_STATUS_ACTIVE {
                desk_diagnose_core::future::boxed(|| async {
                    release_before_intent(
                        &txn,
                        &reservation,
                        &work,
                        request.call.now_unix_ms,
                        CAPABILITY_WORK_REVOKED,
                        "grant_revoked_before_dispatch_intent",
                    )
                    .await
                })
                .await?;
                desk_agent_data_store::agent_view_clock::bump_on(&txn, &work.conversation_id)
                    .await?;
                desk_diagnose_core::future::boxed(|| async { txn.commit().await }).await?;
                return Ok(DispatchIntentResult::RevokedBeforeIntent {
                    work_id: work.id,
                    idempotent_replay: false,
                });
            }
            let grant = decode_grant(&grant_row)?;
            desk_diagnose_core::future::boxed(|| async {
                task_authority::match_current_on(&txn, &grant, &request.call, true).await
            })
            .await
            .map_err(|reason| {
                DbErr::Custom(format!(
                    "reserved capability grant no longer matches call: {reason:?}"
                ))
            })?;
            let concrete_call_reviewed = desk_diagnose_core::future::boxed(|| async {
                concrete_review::require_approved_on(
                    &txn,
                    &grant,
                    request.call_id,
                    &prepared_payload.canonical_input_json,
                    request.call.now_unix_ms,
                )
                .await
            })
            .await?;
            desk_diagnose_core::file_scope::validate_device_artifact_scope(
                &session,
                request.call.target_device_id,
                &grant.tool_name,
                &grant.resource_scope,
                request.call.now_unix_ms,
            )
            .map_err(|_| DbErr::Custom("conversation directory is no longer approved".into()))?;

            desk_diagnose_core::permission_grant::tool_authorization(
                &session,
                &grant,
                concrete_call_reviewed,
            )
        };
        let dispatch_id = stable_id(
            "capability-dispatch",
            &format!("{}:{}", request.call_id, request.generation),
        );
        let dispatch_payload = CapabilityDispatchPayload {
            authorization,
            observed_authority: prepared_payload.observed_authority,
            command_origin: None,
            command_receipt: None,
            command_export: None,
            command_snapshot_roots: Vec::new(),
            dispatch_id: dispatch_id.clone(),
            source: request.source.clone(),
            window_digest: request.window_digest.clone(),
            reservation_id: reservation.reservation_id.clone(),
            work_id: work.id,
            call_id: request.call_id.to_string(),
            generation: request.generation,
            input_revision: prepared_payload.input_revision,
            input_watermark: prepared_payload.input_watermark,
            canonical_input_json: prepared_payload.canonical_input_json,
            canonical_input_digest_sha256: prepared_payload.canonical_input_digest_sha256,
            provider_id: prepared_payload.provider_id,
            capability_id: prepared_payload.capability_id,
            tool_name: prepared_payload.tool_name,
        };
        let now = timestamp(request.call.now_unix_ms)?;
        let outbox = desk_diagnose_core::future::boxed(|| async {
            agent_capability_dispatch_outbox::ActiveModel {
                dispatch_id: Set(dispatch_id.clone()),
                call_id: Set(request.call_id.to_string()),
                work_id: Set(work.id),
                reservation_id: Set(reservation.reservation_id.clone()),
                generation: Set(i64::try_from(request.generation)
                    .map_err(|_| DbErr::Custom("generation exceeds SQLite range".into()))?),
                state: Set(DISPATCH_OUTBOX_PENDING.into()),
                payload_json: Set(serde_json::to_string(&dispatch_payload).map_err(json_error)?),
                payload_schema_version: Set(2),
                created_at: Set(now),
                updated_at: Set(now),
                ..Default::default()
            }
            .insert(&txn)
            .await
        })
        .await?;
        let reserved = desk_diagnose_core::future::boxed(|| async {
            agent_grant_reservation::Entity::update_many()
                .col_expr(
                    agent_grant_reservation::Column::State,
                    Expr::value(RESERVATION_STATUS_COMMITTED),
                )
                .col_expr(agent_grant_reservation::Column::UpdatedAt, Expr::value(now))
                .filter(agent_grant_reservation::Column::Id.eq(reservation.id))
                .filter(agent_grant_reservation::Column::State.eq(RESERVATION_STATUS_RESERVED))
                .exec(&txn)
                .await
        })
        .await?;
        let intended = desk_diagnose_core::future::boxed(|| async {
            agent_action_item::Entity::update_many()
                .col_expr(
                    agent_action_item::Column::Status,
                    Expr::value(CAPABILITY_WORK_INTENT_RECORDED),
                )
                .col_expr(agent_action_item::Column::DispatchedAttempt, Expr::value(1))
                .col_expr(
                    agent_action_item::Column::DispatchIntentAt,
                    Expr::value(now),
                )
                .col_expr(agent_action_item::Column::UpdatedAt, Expr::value(now))
                .filter(agent_action_item::Column::Id.eq(work.id))
                .filter(agent_action_item::Column::Status.eq(CAPABILITY_WORK_PREPARED))
                .exec(&txn)
                .await
        })
        .await?;
        if reserved.rows_affected != 1 || intended.rows_affected != 1 {
            desk_diagnose_core::future::boxed(|| async { txn.rollback().await })
                .await
                .ok();
            return Err(DbErr::Custom(
                "capability dispatch intent conflicted".into(),
            ));
        }
        #[cfg(test)]
        pause_crash_fixture_before_commit("intent_before_commit");
        desk_diagnose_core::future::boxed(|| async { txn.commit().await }).await?;
        Ok(DispatchIntentResult::Recorded {
            dispatch_id,
            outbox_id: outbox.id,
            idempotent_replay: false,
        })
    }

    /// Claim an intent created by this live process for one external handoff.
    /// The `sending` state is durable before bytes leave the process. Callers
    /// must never call this twice for the same dispatch in one process.
    pub async fn claim_dispatch(
        &self,
        dispatch_id: &str,
        now_unix_ms: u64,
    ) -> Result<DispatchClaimResult, DbErr> {
        self.claim_dispatch_inner(dispatch_id, now_unix_ms, None)
            .await
    }

    /// The original exec task and the irreversible send claim commit together.
    /// A crash cannot leave a claimed command with a fabricated recovery id.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn claim_command_dispatch(
        &self,
        dispatch_id: &str,
        now_unix_ms: u64,
        target_connection_id: &str,
        conversation_id: &str,
        tool_call_id: &str,
        (timeout_ms, run_mode): (u32, desk_agent_protocol::exec::ExecRunMode),
        snapshot_roots: &[desk_agent_protocol::exec::ExecSnapshotRoot],
        origin: &desk_diagnose_core::action_result::ActionResultOrigin,
        model_export: Option<&computer_export::ComputerExportContext>,
    ) -> Result<DispatchClaimResult, DbErr> {
        self.claim_dispatch_inner(
            dispatch_id,
            now_unix_ms,
            Some((
                target_connection_id,
                conversation_id,
                tool_call_id,
                (timeout_ms, run_mode),
                snapshot_roots,
                origin,
                model_export,
            )),
        )
        .await
    }

    #[allow(clippy::type_complexity)]
    async fn claim_dispatch_inner(
        &self,
        dispatch_id: &str,
        now_unix_ms: u64,
        command: Option<(
            &str,
            &str,
            &str,
            (u32, desk_agent_protocol::exec::ExecRunMode),
            &[desk_agent_protocol::exec::ExecSnapshotRoot],
            &desk_diagnose_core::action_result::ActionResultOrigin,
            Option<&computer_export::ComputerExportContext>,
        )>,
    ) -> Result<DispatchClaimResult, DbErr> {
        let txn = desk_diagnose_core::future::boxed(|| async {
            crate::db::begin_write(&self.db, crate::entity::agent_session::Entity).await
        })
        .await?;
        let outbox = desk_diagnose_core::future::boxed(|| async {
            agent_capability_dispatch_outbox::Entity::find()
                .filter(agent_capability_dispatch_outbox::Column::DispatchId.eq(dispatch_id))
                .one(&txn)
                .await
        })
        .await?
        .ok_or_else(|| DbErr::Custom("capability dispatch was not found".into()))?;
        if outbox.state == DISPATCH_OUTBOX_OUTCOME_UNKNOWN {
            desk_diagnose_core::future::boxed(|| async { txn.rollback().await })
                .await
                .ok();
            return Ok(DispatchClaimResult::OutcomeUnknown {
                dispatch_id: dispatch_id.to_string(),
            });
        }
        if outbox.state != DISPATCH_OUTBOX_PENDING {
            desk_diagnose_core::future::boxed(|| async { txn.rollback().await })
                .await
                .ok();
            return Err(DbErr::Custom(
                "capability dispatch is already claimed; automatic retry is forbidden".into(),
            ));
        }
        let mut payload: CapabilityDispatchPayload =
            serde_json::from_str(&outbox.payload_json).map_err(json_error)?;
        if payload.dispatch_id != dispatch_id || payload.work_id != outbox.work_id {
            desk_diagnose_core::future::boxed(|| async { txn.rollback().await })
                .await
                .ok();
            return Err(DbErr::Custom(
                "capability dispatch outbox payload disagrees with its authority row".into(),
            ));
        }
        let work = desk_diagnose_core::future::boxed(|| async {
            agent_action_item::Entity::find_by_id(outbox.work_id)
                .one(&txn)
                .await
        })
        .await?
        .ok_or_else(|| DbErr::Custom("capability dispatch work missing".into()))?;
        let locked = desk_diagnose_core::future::boxed(|| async {
            crate::schedule_store::lock_action_session(&txn, &work.conversation_id).await
        })
        .await?
        .ok_or_else(|| DbErr::Custom("capability dispatch session missing".into()))?;
        if let CallAuthority::Directory(scope) = &payload.source {
            let session = PersistedAgentSession::decode_json(&locked.state_json)
                .map_err(|_| DbErr::Custom("invalid directory session".into()))?;
            if !desk_diagnose_core::file_model_input::is_directory_tree_read(&payload.tool_name)
                || session.trigger_origin
                    == desk_diagnose_core::session::TriggerOrigin::ScheduledTask
                || session.input_revision != payload.input_revision
                || session.latest_input_seq != payload.input_watermark
                || session.policy_revision != work.policy_revision
                || scope
                    .check_session(
                        &session,
                        &work.actor_id,
                        &work.conversation_id,
                        &work.target_device_id,
                        now_unix_ms,
                    )
                    .is_err()
            {
                return Err(DbErr::Custom(
                    "directory authority changed before claim".into(),
                ));
            }
            check_child_on(&txn, &session).await?;
        } else if desk_diagnose_core::file_scope::requires_directory_scope(&payload.tool_name)
            || desk_diagnose_core::file_model_input::is_directory_tree_read(&payload.tool_name)
        {
            let grant_row = desk_diagnose_core::future::boxed(|| async {
                agent_capability_grant::Entity::find()
                    .filter(agent_capability_grant::Column::GrantId.eq(payload.require_grant()?))
                    .one(&txn)
                    .await
            })
            .await?
            .ok_or_else(|| DbErr::Custom("file dispatch grant missing".into()))?;
            let grant = decode_grant(&grant_row)?;
            let row = desk_diagnose_core::future::boxed(|| async {
                agent_session::Entity::find()
                    .filter(agent_session::Column::ConversationId.eq(&grant.run_id))
                    .filter(agent_session::Column::ActorId.eq(&grant.actor_id))
                    .filter(
                        agent_session::Column::DeviceId
                            .is_in([String::new(), grant.target_device_id.clone()]),
                    )
                    .one(&txn)
                    .await
            })
            .await?
            .ok_or_else(|| DbErr::Custom("file dispatch session missing".into()))?;
            let session = PersistedAgentSession::decode_json(&row.state_json)
                .map_err(|_| DbErr::Custom("invalid file dispatch session".into()))?;
            if grant_row.status != GRANT_STATUS_ACTIVE
                || session.actor_id != grant.actor_id
                || (if session.device_id.is_empty() {
                    !session.admits_agent_device(&grant.target_device_id)
                } else {
                    session.device_id != grant.target_device_id
                })
                || session.conversation_id != grant.run_id
                || grant.tool_name != payload.tool_name
                || (payload.tool_name == desk_agent_protocol::tool_names::DIRECTORY_CREATE
                    && !desk_diagnose_core::work_directory::approved_background(
                        &session,
                        &work.turn_id,
                        &payload.call_id,
                        &grant.target_device_id,
                        now_unix_ms,
                    ))
            {
                return Err(DbErr::Custom("file dispatch authority changed".into()));
            }
            if desk_diagnose_core::file_scope::requires_directory_scope(&payload.tool_name) {
                desk_diagnose_core::file_scope::validate_device_artifact_scope(
                    &session,
                    &grant.target_device_id,
                    &grant.tool_name,
                    &grant.resource_scope,
                    now_unix_ms,
                )
                .map_err(|_| {
                    DbErr::Custom("conversation directory is no longer approved".into())
                })?;
            }
        }
        let now = timestamp(now_unix_ms)?;
        let claimed = desk_diagnose_core::future::boxed(|| async {
            agent_capability_dispatch_outbox::Entity::update_many()
                .col_expr(
                    agent_capability_dispatch_outbox::Column::State,
                    Expr::value(DISPATCH_OUTBOX_SENDING),
                )
                .col_expr(
                    agent_capability_dispatch_outbox::Column::UpdatedAt,
                    Expr::value(now),
                )
                .filter(agent_capability_dispatch_outbox::Column::Id.eq(outbox.id))
                .filter(agent_capability_dispatch_outbox::Column::State.eq(DISPATCH_OUTBOX_PENDING))
                .exec(&txn)
                .await
        })
        .await?;
        let dispatching = desk_diagnose_core::future::boxed(|| async {
            agent_action_item::Entity::update_many()
                .col_expr(
                    agent_action_item::Column::Status,
                    Expr::value(CAPABILITY_WORK_DISPATCHING),
                )
                .col_expr(agent_action_item::Column::UpdatedAt, Expr::value(now))
                .filter(agent_action_item::Column::Id.eq(outbox.work_id))
                .filter(agent_action_item::Column::Status.eq(CAPABILITY_WORK_INTENT_RECORDED))
                .exec(&txn)
                .await
        })
        .await?;
        if claimed.rows_affected != 1 || dispatching.rows_affected != 1 {
            desk_diagnose_core::future::boxed(|| async { txn.rollback().await })
                .await
                .ok();
            return Err(DbErr::Custom("capability dispatch claim conflicted".into()));
        }
        let mut command_task_id = None;
        if let Some((
            target,
            conversation,
            call,
            (timeout, run_mode),
            snapshot_roots,
            origin,
            model_export,
        )) = command
        {
            if payload.tool_name != desk_agent_protocol::tool_names::COMMAND_RUN {
                return Err(DbErr::Custom(
                    "command claim requires a command capability".into(),
                ));
            }
            let work = desk_diagnose_core::future::boxed(|| async {
                agent_action_item::Entity::find_by_id(outbox.work_id)
                    .one(&txn)
                    .await
            })
            .await?
            .ok_or_else(|| DbErr::Custom("command authority work missing".into()))?;
            if work.conversation_id != conversation
                || target.is_empty()
                || call.is_empty()
                || origin.validate().is_err()
                || origin.tool_call_id != call
                || origin.tool_name != payload.tool_name
                || origin.provider_id != payload.provider_id
                || origin.turn_fence.conversation_id != conversation
                || origin.turn_fence.actor_id != work.actor_id
                || origin.turn_fence.device_id != work.target_device_id
                || origin.turn_fence.turn_id != work.turn_id
                || origin.turn_fence.input_revision != payload.input_revision
            {
                return Err(DbErr::Custom("command claim subject mismatch".into()));
            }
            use crate::entity::agent_exec_task;
            let task = desk_diagnose_core::future::boxed(|| async {
                agent_exec_task::ActiveModel {
                    exec_request_id: Set(payload.call_id.clone()),
                    execution_generation: Set(dispatch_id.into()),
                    conversation_id: Set(conversation.into()),
                    tool_call_id: Set(call.into()),
                    target_connection_id: Set(target.into()),
                    target_device_id: Set(work.target_device_id.clone()),
                    status: Set(crate::agent_exec_store::STATUS_DISPATCHING.into()),
                    event_id: Set(format!("signal-exec:{}:done", payload.call_id)),
                    delivery_state: Set(crate::agent_exec_store::DELIVERY_PENDING.into()),
                    run_mode: Set(crate::agent_exec_store::run_mode_value(run_mode).into()),
                    // A background command has no time limit; until the device
                    // reports running it, its dispatch has the deadline of a
                    // command with the default limit.
                    deadline: Set(Some(
                        now + desk_agent_data_store::datetime::database_interval(
                            jiff::SignedDuration::from_millis(
                                crate::agent_exec::result_wait_ms(if run_mode.is_background() {
                                    desk_agent_protocol::exec_policy::DEFAULT_TIMEOUT_MS
                                } else {
                                    timeout
                                }) + 60000,
                            ),
                        ),
                    )),
                    created_at: Set(now),
                    updated_at: Set(now),
                    ..Default::default()
                }
                .insert(&txn)
                .await
            })
            .await?;
            // The work names the execution it started, so the work and its
            // execution carry one identity like any linked exec work.
            let linked = desk_diagnose_core::future::boxed(|| async {
                agent_action_item::Entity::update_many()
                    .col_expr(
                        agent_action_item::Column::ExecRequestId,
                        Expr::value(Some(payload.call_id.clone())),
                    )
                    .filter(agent_action_item::Column::Id.eq(outbox.work_id))
                    .filter(agent_action_item::Column::ActionRequestId.eq(&payload.call_id))
                    .filter(agent_action_item::Column::ExecRequestId.is_null())
                    .exec(&txn)
                    .await
            })
            .await?;
            if linked.rows_affected != 1 {
                return Err(DbErr::Custom(
                    "command authority work cannot link its execution".into(),
                ));
            }
            command_task_id = Some(task.id);
            payload.command_origin = Some(origin.clone());
            payload.command_export = model_export.cloned();
            payload.command_snapshot_roots = snapshot_roots.to_vec();
            desk_diagnose_core::future::boxed(|| async {
                agent_capability_dispatch_outbox::Entity::update_many()
                    .col_expr(
                        agent_capability_dispatch_outbox::Column::PayloadJson,
                        Expr::value(serde_json::to_string(&payload).map_err(json_error)?),
                    )
                    .filter(agent_capability_dispatch_outbox::Column::Id.eq(outbox.id))
                    .exec(&txn)
                    .await
            })
            .await?;
        }
        desk_diagnose_core::future::boxed(|| async { txn.commit().await }).await?;
        if let Some(task_id) = command_task_id
            && let Some(source) =
                desk_diagnose_core::model_observability::ObservationAlias::provider_work(
                    &work.id.to_string(),
                )
            && let Some(target) =
                desk_diagnose_core::model_observability::ObservationAlias::command_work(
                    &task_id.to_string(),
                )
        {
            crate::model_metrics::runtime::submit(
                desk_diagnose_core::model_observability::ObservationEvent::link_alias(
                    source,
                    target,
                    now.timestamp_millis(),
                ),
            );
        }
        Ok(DispatchClaimResult::Claimed(payload))
    }

    /// Reload the immutable grant behind one already-claimed dispatch. This is
    /// a current send/result fence, not a second claim or a retry permit.
    pub async fn validate_claimed_dispatch(
        &self,
        dispatch_id: &str,
        request: PrepareCapabilityCall<'_>,
    ) -> Result<CapabilityGrant, DbErr> {
        desk_diagnose_core::future::boxed(|| {
            self.validate_claimed_dispatch_for_target(dispatch_id, request, None)
        })
        .await
    }

    pub(crate) async fn validate_claimed_dispatch_for_target(
        &self,
        dispatch_id: &str,
        request: PrepareCapabilityCall<'_>,
        selected: Option<&desk_diagnose_core::action_turn_fence::AgentTurnFence>,
    ) -> Result<CapabilityGrant, DbErr> {
        self.validate_claimed_dispatch_for_target_with_deadline(dispatch_id, request, selected)
            .await
            .map(|(grant, _)| grant)
    }

    pub(crate) async fn validate_claimed_dispatch_for_target_with_deadline(
        &self,
        dispatch_id: &str,
        request: PrepareCapabilityCall<'_>,
        selected: Option<&desk_diagnose_core::action_turn_fence::AgentTurnFence>,
    ) -> Result<(CapabilityGrant, Option<u64>), DbErr> {
        let (grant, expiry) = self
            .validate_claimed_authority(dispatch_id, request, selected)
            .await?;
        Ok((
            grant.ok_or_else(|| DbErr::Custom("expected grant-backed dispatch".into()))?,
            expiry,
        ))
    }

    pub(crate) async fn validate_claimed_authority(
        &self,
        dispatch_id: &str,
        request: PrepareCapabilityCall<'_>,
        selected: Option<&desk_diagnose_core::action_turn_fence::AgentTurnFence>,
    ) -> Result<(Option<CapabilityGrant>, Option<u64>), DbErr> {
        validate_prepare(&request)?;
        // The scheduled-session fence below writes even though this check
        // ultimately rolls back. Reserve the WAL writer before reading the
        // outbox, so concurrent scheduler writes cannot stale this snapshot.
        let txn = crate::db::begin_write(&self.db, crate::entity::agent_session::Entity).await?;
        let result = async {
            let existing = load_prepared(&txn, request.call_id)
                .await?
                .ok_or_else(|| DbErr::Custom("claimed capability call is missing".into()))?;
            validate_replay(&existing, &request)?;
            let (reservation, work) = existing;
            if reservation.state != RESERVATION_STATUS_COMMITTED
                || work.status != CAPABILITY_WORK_DISPATCHING
                || work.turn_id != request.turn_id
                || work.actor_id != request.call.actor_id
                || work.target_device_id != request.call.target_device_id
            {
                return Err(DbErr::Custom(
                    "claimed capability call is no longer dispatchable".into(),
                ));
            }
            let outbox = agent_capability_dispatch_outbox::Entity::find()
                .filter(agent_capability_dispatch_outbox::Column::DispatchId.eq(dispatch_id))
                .one(&txn)
                .await?
                .ok_or_else(|| DbErr::Custom("claimed dispatch is missing".into()))?;
            if outbox.state != DISPATCH_OUTBOX_SENDING {
                return Err(DbErr::Custom(
                    "claimed dispatch is no longer sending".into(),
                ));
            }
            validate_outbox_replay(&outbox, &reservation, &work, &request)?;
            let payload: CapabilityDispatchPayload =
                serde_json::from_str(&outbox.payload_json).map_err(json_error)?;
            if payload.dispatch_id != dispatch_id
                || payload.source != request.source
                || payload.call_id != request.call_id
                || payload.generation != request.generation
                || payload.input_revision != request.input_revision
                || payload.input_watermark != request.input_watermark
                || payload.provider_id != request.call.provider_id
                || payload.capability_id != request.call.capability_id
                || payload.tool_name != request.call.tool_name
            {
                return Err(DbErr::Custom("claimed dispatch authority changed".into()));
            }
            let session_row = crate::schedule_store::lock_action_session(&txn, request.call.run_id)
                .await?
                .ok_or_else(|| DbErr::Custom("claimed dispatch session is missing".into()))?;
            let session = PersistedAgentSession::decode_json(&session_row.state_json)
                .map_err(|error| DbErr::Custom(format!("invalid claimed session: {error}")))?;
            let session_device_id = if selected.is_some() {
                session.device_id.as_str()
            } else {
                request.call.target_device_id
            };
            if session.actor_id != request.call.actor_id
                || session.device_id != session_device_id
                || session.input_revision != request.input_revision
                || session.latest_input_seq != request.input_watermark
            {
                return Err(DbErr::Custom(
                    "claimed dispatch input or subject changed".into(),
                ));
            }
            if let Some(held) = selected {
                desk_diagnose_core::future::boxed(|| {
                    validate_selected_dispatch(&txn, &request, &session_row, &session, held)
                })
                .await?;
            }
            if request.call.target_device_id.is_empty()
                && (!session.has_admitted_personal_input()
                    || session.current_turn_id.as_deref() != Some(request.turn_id)
                    || !session.turn_state.is_active()
                    || session_row.lease_token != session.lease_token as i64
                    || session_row
                        .lease_deadline
                        .is_none_or(|expiry| expiry <= desk_agent_data_store::datetime::utc_now()))
            {
                return Err(DbErr::Custom(
                    "targetless dispatch lease is unavailable".into(),
                ));
            }
            if let CallAuthority::Directory(scope) = &request.source {
                validate_directory_on(&txn, &session, scope, &request.call).await?;
                return Ok((None, None));
            }
            let row = agent_capability_grant::Entity::find()
                .filter(agent_capability_grant::Column::GrantId.eq(request.require_grant()?))
                .one(&txn)
                .await?
                .ok_or_else(|| DbErr::Custom("claimed dispatch grant is missing".into()))?;
            if row.status != GRANT_STATUS_ACTIVE {
                return Err(DbErr::Custom("claimed dispatch grant is revoked".into()));
            }
            let grant = decode_grant(&row)?;
            let authority_valid_until =
                task_authority::match_current_on(&txn, &grant, &request.call, true)
                    .await
                    .map_err(|reason| {
                        DbErr::Custom(format!("claimed dispatch grant changed: {reason:?}"))
                    })?;
            Ok((Some(grant), authority_valid_until))
        }
        .await;
        txn.rollback().await.ok();
        result
    }

    /// Converge a claimed dispatch whose terminal result cannot be proven.
    /// The committed reservation is deliberately retained and no retry is
    /// scheduled: once the handoff boundary was crossed, absence of a result is
    /// not evidence that the Provider did not run.
    pub async fn mark_dispatch_outcome_unknown(
        &self,
        dispatch_id: &str,
        call_id: &str,
        generation: u64,
        now_unix_ms: u64,
    ) -> Result<DispatchUnknownResult, DbErr> {
        let deadline = tokio::time::Instant::now()
            + std::time::Duration::from_millis(SQLITE_COMPLETION_BUSY_BUDGET_MS);
        let mut delay = SQLITE_COMPLETION_BUSY_INITIAL_DELAY_MS;
        loop {
            match self
                .mark_dispatch_outcome_unknown_once(dispatch_id, call_id, generation, now_unix_ms)
                .await
            {
                Err(error)
                    if retryable_sqlite_write_contention(&error)
                        && tokio::time::Instant::now() < deadline =>
                {
                    tokio::time::sleep(
                        std::time::Duration::from_millis(delay)
                            .min(deadline.saturating_duration_since(tokio::time::Instant::now())),
                    )
                    .await;
                    delay = delay
                        .saturating_mul(2)
                        .min(SQLITE_COMPLETION_BUSY_MAX_DELAY_MS);
                }
                result => return result,
            }
        }
    }

    async fn mark_dispatch_outcome_unknown_once(
        &self,
        dispatch_id: &str,
        call_id: &str,
        generation: u64,
        now_unix_ms: u64,
    ) -> Result<DispatchUnknownResult, DbErr> {
        let txn = crate::db::begin_write(&self.db, crate::entity::agent_session::Entity).await?;
        let outbox = agent_capability_dispatch_outbox::Entity::find()
            .filter(agent_capability_dispatch_outbox::Column::DispatchId.eq(dispatch_id))
            .one(&txn)
            .await?
            .ok_or_else(|| DbErr::Custom("capability dispatch was not found".into()))?;
        let payload: CapabilityDispatchPayload =
            serde_json::from_str(&outbox.payload_json).map_err(json_error)?;
        if payload.dispatch_id != dispatch_id
            || payload.call_id != call_id
            || payload.generation != generation
            || outbox.call_id != call_id
            || u64::try_from(outbox.generation).ok() != Some(generation)
        {
            txn.rollback().await.ok();
            return Err(DbErr::Custom(
                "capability unknown outcome disagrees with dispatch authority".into(),
            ));
        }
        let work = agent_action_item::Entity::find_by_id(outbox.work_id)
            .one(&txn)
            .await?
            .ok_or_else(|| DbErr::Custom("capability dispatch work was not found".into()))?;
        if outbox.state == DISPATCH_OUTBOX_OUTCOME_UNKNOWN
            && work.status == CAPABILITY_WORK_OUTCOME_UNKNOWN
        {
            txn.rollback().await.ok();
            return Ok(DispatchUnknownResult {
                work_id: work.id,
                idempotent_replay: true,
            });
        }
        if outbox.state == DISPATCH_OUTBOX_COMPLETED && work.result_schema_version == Some(2) {
            // A genuine completion may win the foreground timeout race. Keep
            // that terminal receipt; the caller reads it after this transition.
            let original = computer_completion::terminal_result(&outbox, work, &payload)?
                .ok_or_else(|| DbErr::Custom("missing original terminal receipt".into()))?;
            txn.rollback().await?;
            return Ok(DispatchUnknownResult {
                work_id: original.work.id,
                idempotent_replay: true,
            });
        }
        if outbox.state != DISPATCH_OUTBOX_SENDING || work.status != CAPABILITY_WORK_DISPATCHING {
            txn.rollback().await.ok();
            return Err(DbErr::Custom(
                "only a claimed capability dispatch may become outcome unknown".into(),
            ));
        }
        let now = timestamp(now_unix_ms)?;
        let unknown_outbox = agent_capability_dispatch_outbox::Entity::update_many()
            .col_expr(
                agent_capability_dispatch_outbox::Column::State,
                Expr::value(DISPATCH_OUTBOX_OUTCOME_UNKNOWN),
            )
            .col_expr(
                agent_capability_dispatch_outbox::Column::UpdatedAt,
                Expr::value(now),
            )
            .filter(agent_capability_dispatch_outbox::Column::Id.eq(outbox.id))
            .filter(agent_capability_dispatch_outbox::Column::State.eq(DISPATCH_OUTBOX_SENDING))
            .exec(&txn)
            .await?;
        let unknown_work = agent_action_item::Entity::update_many()
            .col_expr(
                agent_action_item::Column::Status,
                Expr::value(CAPABILITY_WORK_OUTCOME_UNKNOWN),
            )
            .col_expr(
                agent_action_item::Column::Resolution,
                Expr::value("provider_result_not_proven"),
            )
            .col_expr(agent_action_item::Column::UpdatedAt, Expr::value(now))
            .filter(agent_action_item::Column::Id.eq(work.id))
            .filter(agent_action_item::Column::Status.eq(CAPABILITY_WORK_DISPATCHING))
            .exec(&txn)
            .await?;
        if unknown_outbox.rows_affected != 1 || unknown_work.rows_affected != 1 {
            txn.rollback().await.ok();
            return Err(DbErr::Custom(
                "capability unknown outcome transition conflicted".into(),
            ));
        }
        desk_agent_data_store::agent_view_clock::bump_on(&txn, &work.conversation_id).await?;
        txn.commit().await?;
        Ok(DispatchUnknownResult {
            work_id: work.id,
            idempotent_replay: false,
        })
    }

    /// Persist a bounded terminal Provider fact. A completion may arrive after
    /// startup recovery marked the dispatch unknown; that late fact may refine
    /// the outcome, but it never restores the consumed grant or causes retry.
    pub async fn record_dispatch_completion(
        &self,
        completion: &CapabilityDispatchCompletion,
        now_unix_ms: u64,
    ) -> Result<DispatchCompletionResult, DbErr> {
        validate_completion(completion)?;
        let mut delay_ms = SQLITE_COMPLETION_BUSY_INITIAL_DELAY_MS;
        let deadline = tokio::time::Instant::now()
            + std::time::Duration::from_millis(SQLITE_COMPLETION_BUSY_BUDGET_MS);
        loop {
            match self
                .record_dispatch_completion_once(completion, now_unix_ms)
                .await
            {
                Ok(result) => return Ok(result),
                Err(error) if retryable_sqlite_write_contention(&error) => {
                    // This retries only the idempotent database fact keyed by
                    // dispatch_id/call_id/generation. The Provider action is
                    // never called again. SQLite can reject a deferred
                    // read-to-write transaction upgrade immediately when a
                    // concurrent completion owns the WAL writer; beginning a
                    // fresh transaction after a bounded delay is the safe
                    // recovery path.
                    let now = tokio::time::Instant::now();
                    if now >= deadline {
                        return Err(error);
                    }
                    let remaining = deadline.saturating_duration_since(now);
                    let delay = std::time::Duration::from_millis(delay_ms).min(remaining);
                    tokio::time::sleep(delay).await;
                    if tokio::time::Instant::now() >= deadline {
                        return Err(error);
                    }
                    delay_ms = delay_ms
                        .saturating_mul(2)
                        .min(SQLITE_COMPLETION_BUSY_MAX_DELAY_MS);
                }
                Err(error) => return Err(error),
            }
        }
    }

    async fn record_dispatch_completion_once(
        &self,
        completion: &CapabilityDispatchCompletion,
        now_unix_ms: u64,
    ) -> Result<DispatchCompletionResult, DbErr> {
        let txn = crate::db::begin_write(&self.db, crate::entity::agent_session::Entity).await?;
        let result = Self::record_dispatch_completion_on(&txn, completion, now_unix_ms).await;
        match result {
            Ok(result) => {
                if !result.idempotent_replay
                    && let Some(conv) = agent_action_item::Entity::find_by_id(result.work_id)
                        .select_only()
                        .column(agent_action_item::Column::ConversationId)
                        .into_tuple::<String>()
                        .one(&txn)
                        .await?
                {
                    desk_agent_data_store::agent_view_clock::bump_on(&txn, &conv).await?;
                }
                txn.commit().await?;
                Ok(result)
            }
            Err(error) => {
                // Do not rely on the asynchronous transaction Drop path here:
                // the next bounded retry must start only after this attempt has
                // definitely released every SQLite read/write lock.
                txn.rollback().await.ok();
                Err(error)
            }
        }
    }

    /// Join the caller's transaction; retrying or committing it belongs to the caller.
    pub(crate) async fn record_dispatch_completion_on(
        txn: &crate::config::connection::DatabaseTransaction,
        completion: &CapabilityDispatchCompletion,
        now_unix_ms: u64,
    ) -> Result<DispatchCompletionResult, DbErr> {
        validate_completion(completion)?;
        let outbox = agent_capability_dispatch_outbox::Entity::find()
            .filter(
                agent_capability_dispatch_outbox::Column::DispatchId.eq(&completion.dispatch_id),
            )
            .one(txn)
            .await?
            .ok_or_else(|| DbErr::Custom("capability dispatch was not found".into()))?;
        let payload: CapabilityDispatchPayload =
            serde_json::from_str(&outbox.payload_json).map_err(json_error)?;
        if payload.dispatch_id != completion.dispatch_id
            || payload.call_id != completion.call_id
            || payload.generation != completion.generation
            || outbox.call_id != completion.call_id
            || u64::try_from(outbox.generation).ok() != Some(completion.generation)
        {
            return Err(DbErr::Custom(
                "capability completion disagrees with dispatch authority".into(),
            ));
        }
        let work = agent_action_item::Entity::find_by_id(outbox.work_id)
            .one(txn)
            .await?
            .ok_or_else(|| DbErr::Custom("capability dispatch work was not found".into()))?;
        let expected_work_status = match completion.outcome {
            CapabilityDispatchOutcome::Succeeded => CAPABILITY_WORK_SUCCEEDED,
            CapabilityDispatchOutcome::Failed => CAPABILITY_WORK_FAILED,
        };
        let result_json = serde_json::to_string(completion).map_err(json_error)?;
        if outbox.state == DISPATCH_OUTBOX_COMPLETED {
            if work.status == expected_work_status
                && work.result_json.as_deref() == Some(result_json.as_str())
                && work.result_schema_version == Some(1)
            {
                return Ok(DispatchCompletionResult {
                    work_id: work.id,
                    idempotent_replay: true,
                });
            }
            return Err(DbErr::Custom(
                "capability dispatch completion conflicts with the terminal fact".into(),
            ));
        }
        if !matches!(
            outbox.state.as_str(),
            DISPATCH_OUTBOX_SENDING | DISPATCH_OUTBOX_OUTCOME_UNKNOWN
        ) || !matches!(
            work.status.as_str(),
            CAPABILITY_WORK_DISPATCHING | CAPABILITY_WORK_OUTCOME_UNKNOWN
        ) {
            return Err(DbErr::Custom(
                "capability dispatch was not handed off; completion is not admissible".into(),
            ));
        }
        let now = timestamp(now_unix_ms)?;
        let completed_outbox = agent_capability_dispatch_outbox::Entity::update_many()
            .col_expr(
                agent_capability_dispatch_outbox::Column::State,
                Expr::value(DISPATCH_OUTBOX_COMPLETED),
            )
            .col_expr(
                agent_capability_dispatch_outbox::Column::UpdatedAt,
                Expr::value(now),
            )
            .filter(agent_capability_dispatch_outbox::Column::Id.eq(outbox.id))
            .filter(
                agent_capability_dispatch_outbox::Column::State
                    .is_in([DISPATCH_OUTBOX_SENDING, DISPATCH_OUTBOX_OUTCOME_UNKNOWN]),
            )
            .exec(txn)
            .await?;
        let completed_work = agent_action_item::Entity::update_many()
            .col_expr(
                agent_action_item::Column::Status,
                Expr::value(expected_work_status),
            )
            .col_expr(
                agent_action_item::Column::ResultJson,
                Expr::value(result_json),
            )
            .col_expr(
                agent_action_item::Column::ResultSchemaVersion,
                Expr::value(1),
            )
            .col_expr(
                agent_action_item::Column::Resolution,
                Expr::value(match completion.outcome {
                    CapabilityDispatchOutcome::Succeeded => "provider_succeeded",
                    CapabilityDispatchOutcome::Failed => "provider_failed",
                }),
            )
            .col_expr(agent_action_item::Column::UpdatedAt, Expr::value(now))
            .filter(agent_action_item::Column::Id.eq(work.id))
            .filter(
                agent_action_item::Column::Status
                    .is_in([CAPABILITY_WORK_DISPATCHING, CAPABILITY_WORK_OUTCOME_UNKNOWN]),
            )
            .exec(txn)
            .await?;
        if completed_outbox.rows_affected != 1 || completed_work.rows_affected != 1 {
            return Err(DbErr::Custom(
                "capability dispatch completion conflicted".into(),
            ));
        }
        Ok(DispatchCompletionResult {
            work_id: work.id,
            idempotent_replay: false,
        })
    }

    /// Startup fence. It must run before a dispatcher starts claiming new work.
    /// Every intent left pending/sending by the previous process is uncertain:
    /// preserve the consumed grant and require explicit reconciliation.
    pub async fn recover_unfinished_dispatches_after_restart(
        &self,
        now_unix_ms: u64,
    ) -> Result<u64, DbErr> {
        let txn = crate::db::begin_write(&self.db, crate::entity::agent_session::Entity).await?;
        let rows = agent_capability_dispatch_outbox::Entity::find()
            .filter(
                agent_capability_dispatch_outbox::Column::State
                    .is_in([DISPATCH_OUTBOX_PENDING, DISPATCH_OUTBOX_SENDING]),
            )
            .all(&txn)
            .await?;
        let now = timestamp(now_unix_ms)?;
        let mut recovered = 0_u64;
        let mut bumps = desk_agent_data_store::agent_view_clock::ClockBumps::new();
        for outbox in rows {
            let outbox_update = agent_capability_dispatch_outbox::Entity::update_many()
                .col_expr(
                    agent_capability_dispatch_outbox::Column::State,
                    Expr::value(DISPATCH_OUTBOX_OUTCOME_UNKNOWN),
                )
                .col_expr(
                    agent_capability_dispatch_outbox::Column::UpdatedAt,
                    Expr::value(now),
                )
                .filter(agent_capability_dispatch_outbox::Column::Id.eq(outbox.id))
                .filter(
                    agent_capability_dispatch_outbox::Column::State
                        .is_in([DISPATCH_OUTBOX_PENDING, DISPATCH_OUTBOX_SENDING]),
                )
                .exec(&txn)
                .await?;
            let work_update = agent_action_item::Entity::update_many()
                .col_expr(
                    agent_action_item::Column::Status,
                    Expr::value(CAPABILITY_WORK_OUTCOME_UNKNOWN),
                )
                .col_expr(
                    agent_action_item::Column::Resolution,
                    Expr::value("restart_after_dispatch_intent"),
                )
                .col_expr(agent_action_item::Column::UpdatedAt, Expr::value(now))
                .filter(agent_action_item::Column::Id.eq(outbox.work_id))
                .filter(
                    agent_action_item::Column::Status
                        .is_in([CAPABILITY_WORK_INTENT_RECORDED, CAPABILITY_WORK_DISPATCHING]),
                )
                .exec(&txn)
                .await?;
            if outbox_update.rows_affected != 1 || work_update.rows_affected != 1 {
                txn.rollback().await.ok();
                return Err(DbErr::Custom(
                    "capability restart recovery conflicted".into(),
                ));
            }
            if let Some(conv) = agent_action_item::Entity::find_by_id(outbox.work_id)
                .select_only()
                .column(agent_action_item::Column::ConversationId)
                .into_tuple::<String>()
                .one(&txn)
                .await?
            {
                bumps.record(conv);
            }
            recovered += 1;
        }
        bumps.flush_on(&txn).await?;
        txn.commit().await?;
        Ok(recovered)
    }
}

async fn validate_selected_dispatch(
    txn: &crate::config::connection::DatabaseTransaction,
    request: &PrepareCapabilityCall<'_>,
    row: &agent_session::Model,
    session: &PersistedAgentSession,
    held: &desk_diagnose_core::action_turn_fence::AgentTurnFence,
) -> Result<(), DbErr> {
    use desk_agent_protocol::capability_grant::CapabilityRiskTier;
    use desk_diagnose_core::action_turn_fence::AgentTurnFence;

    let unavailable = || DbErr::Custom("selected device authority changed".into());
    let supported = match request.call.tool_name {
        name if desk_diagnose_core::ai_agent::ai_agent_provider_registry_ref()
            .capability_for_tool(name)
            .is_some_and(desk_diagnose_core::request_devices::selected_action_descriptor) =>
        {
            desk_diagnose_core::ai_agent::ai_agent_provider_registry_ref()
                .capability_for_tool(name)
                .is_some_and(|descriptor| {
                    descriptor.wire.effect == request.call.effect
                        && desk_diagnose_core::request_devices::permits_selected_action(
                            session, descriptor,
                        )
                })
        }
        name if desk_diagnose_core::ai_agent::ai_agent_provider_registry_ref()
            .capability_for_tool(name)
            .is_some_and(desk_diagnose_core::request_devices::selected_read_descriptor) =>
        {
            matches!(
                request.call.risk_tier,
                CapabilityRiskTier::R0 | CapabilityRiskTier::R1
            )
        }
        desk_agent_protocol::tool_names::COMMAND_RUN => {
            request.call.risk_tier == CapabilityRiskTier::R3
                && session.allows_new_mutation()
                && command_authority_current_on(txn, request, session).await?
        }
        _ => false,
    };
    if !session.has_admitted_agent_input()
        || !supported
        || request.turn_id != held.turn_id
        || request.input_revision != held.input_revision
        || row.actor_id != held.actor_id
        || row.device_id != session.device_id
        || row.lease_token != held.lease_token as i64
        || row
            .lease_deadline
            .is_none_or(|expiry| expiry <= desk_agent_data_store::datetime::utc_now())
        || AgentTurnFence::for_device(session, request.call.target_device_id)
            .map_err(|_| unavailable())?
            .as_ref()
            != Some(held)
    {
        return Err(unavailable());
    }
    crate::issue_connections::check_work_on(
        txn,
        session,
        true,
        jiff::Timestamp::now().as_millisecond(),
    )
    .await
    .map_err(|_| unavailable())?;
    let references = std::slice::from_ref(&held.device_id);
    if !desk_agent_data_store::device_roster::permits_current_target(txn, session, &held.device_id)
        .await
        .map_err(|_| unavailable())?
        || crate::agent_run_event_store::eligible_request_device_ids(txn, references)
            .await
            .map_err(|_| unavailable())?
            .is_empty()
    {
        return Err(unavailable());
    }
    Ok(())
}

/// The reserved command grant still authorizes this call: an exemption grant
/// only as the call's own deterministic grant, any other grant only with a
/// current approved request for the exact input.
async fn command_authority_current_on(
    txn: &crate::config::connection::DatabaseTransaction,
    request: &PrepareCapabilityCall<'_>,
    session: &PersistedAgentSession,
) -> Result<bool, DbErr> {
    let grant_id = request.require_grant()?;
    let grant = agent_capability_grant::Entity::find()
        .filter(agent_capability_grant::Column::GrantId.eq(grant_id))
        .one(txn)
        .await?
        .map(|row| decode_grant(&row))
        .transpose()?;
    Ok(match grant.map(|grant| grant.issued_by) {
        Some(desk_agent_protocol::capability_grant::CapabilityGrantIssuer::ApprovalExemption(_)) => {
            grant_id == exemption_grant::identity(request.call.run_id, request.call_id)
        }
        Some(_) => {
            desk_diagnose_core::command_confirmation::CommandConfirmation::approved_request_for_call(
                session,
                request.call.target_device_id,
                request.canonical_input_json,
            )
            .is_ok()
        }
        None => false,
    })
}

pub(crate) async fn release_before_intent<
    C: sea_orm::ConnectionTrait + crate::config::ConfigConnection,
>(
    db: &C,
    reservation: &agent_grant_reservation::Model,
    work: &agent_action_item::Model,
    now_unix_ms: u64,
    work_status: &str,
    resolution: &str,
) -> Result<(), DbErr> {
    let now = timestamp(now_unix_ms)?;
    let released = agent_grant_reservation::Entity::update_many()
        .col_expr(
            agent_grant_reservation::Column::State,
            Expr::value(RESERVATION_STATUS_RELEASED),
        )
        .col_expr(agent_grant_reservation::Column::UpdatedAt, Expr::value(now))
        .filter(agent_grant_reservation::Column::Id.eq(reservation.id))
        .filter(agent_grant_reservation::Column::State.eq(RESERVATION_STATUS_RESERVED))
        .exec(db)
        .await?;
    let superseded = agent_action_item::Entity::update_many()
        .col_expr(agent_action_item::Column::Status, Expr::value(work_status))
        .col_expr(
            agent_action_item::Column::Resolution,
            Expr::value(resolution),
        )
        .col_expr(agent_action_item::Column::UpdatedAt, Expr::value(now))
        .filter(agent_action_item::Column::Id.eq(work.id))
        .filter(agent_action_item::Column::Status.eq(CAPABILITY_WORK_PREPARED))
        .exec(db)
        .await?;
    if let (Some(grant_id), Some(origin)) =
        (&reservation.grant_id, &reservation.origin_reservation_id)
    {
        let grant_row = agent_capability_grant::Entity::find()
            .filter(agent_capability_grant::Column::GrantId.eq(grant_id))
            .one(db)
            .await?
            .ok_or_else(|| DbErr::Custom("reserved capability grant was not found".into()))?;
        let mut grant = decode_grant(&grant_row)?;
        // UntilRevoked never consumes or restores uses. For counted grants, refund only
        // when the last unreleased reservation in this exact consumption group is
        // released.
        if grant.use_policy.consumes_uses() {
            let others = live_reservations_for_refund_on(db, origin, reservation.id).await?;
            if others.is_empty() {
                if grant.remaining_uses >= grant.limits.max_calls {
                    return Err(DbErr::Custom(
                        "released grant use would exceed its issued limit".into(),
                    ));
                }
                grant.remaining_uses += 1;
            }
        }
        let restored = agent_capability_grant::Entity::update_many()
            .col_expr(
                agent_capability_grant::Column::RemainingUses,
                Expr::value(
                    i32::try_from(grant.remaining_uses)
                        .map_err(|_| DbErr::Custom("grant uses exceed SQLite range".into()))?,
                ),
            )
            .col_expr(
                agent_capability_grant::Column::PayloadJson,
                Expr::value(serde_json::to_string(&grant).map_err(json_error)?),
            )
            .col_expr(
                agent_capability_grant::Column::Version,
                Expr::value(grant_row.version + 1),
            )
            .col_expr(agent_capability_grant::Column::UpdatedAt, Expr::value(now))
            .filter(agent_capability_grant::Column::Id.eq(grant_row.id))
            .filter(agent_capability_grant::Column::Version.eq(grant_row.version))
            .exec(db)
            .await?;
        if restored.rows_affected != 1 {
            return Err(DbErr::Custom("grant refund conflicted".into()));
        }
    }
    if released.rows_affected != 1 || superseded.rows_affected != 1 {
        return Err(DbErr::Custom(
            "capability pre-intent release conflicted".into(),
        ));
    }
    Ok(())
}

async fn reusable_origin_on<C: sea_orm::ConnectionTrait + crate::config::ConfigConnection>(
    db: &C,
    grant: &CapabilityGrant,
    call: &CapabilityGrantCall<'_>,
) -> Result<Option<String>, DbErr> {
    use agent_grant_reservation as r;
    use sea_orm::QuerySelect;
    if !desk_diagnose_core::capability_grant::shares_read_use(grant)
        || grant.tool_name != call.tool_name
    {
        return Ok(None);
    }
    r::Entity::find()
        .select_only()
        .column(r::Column::OriginReservationId)
        .filter(r::Column::RunId.eq(call.run_id))
        .filter(r::Column::GrantId.eq(&grant.grant_id))
        .filter(r::Column::CanonicalInputDigestSha256.eq(call.canonical_input_digest_sha256))
        .filter(r::Column::State.ne(RESERVATION_STATUS_RELEASED))
        .into_tuple::<String>()
        .one(db)
        .await
}

async fn live_reservations_for_refund_on<
    C: sea_orm::ConnectionTrait + crate::config::ConfigConnection,
>(
    db: &C,
    origin_reservation_id: &str,
    excluding: i64,
) -> Result<Vec<agent_grant_reservation::Model>, DbErr> {
    agent_grant_reservation::Entity::find()
        .filter(agent_grant_reservation::Column::OriginReservationId.eq(origin_reservation_id))
        .filter(agent_grant_reservation::Column::State.ne(RESERVATION_STATUS_RELEASED))
        .filter(agent_grant_reservation::Column::Id.ne(excluding))
        .all(db)
        .await
}

pub(crate) fn decode_prepared_payload(
    work: &agent_action_item::Model,
) -> Result<PreparedCapabilityPayload, DbErr> {
    if work.payload_schema_version != 3 {
        return Err(DbErr::Custom("Unsupported prepared capability work".into()));
    }
    let payload: PreparedCapabilityPayload =
        serde_json::from_str(&work.payload_json).map_err(json_error)?;
    validate_proposal(&payload.tool_name, payload.proposal.as_ref())?;
    Ok(payload)
}

fn validate_proposal(
    name: &str,
    proposal: Option<&desk_diagnose_core::resolved_call::ActionProposal>,
) -> Result<(), DbErr> {
    if desk_diagnose_core::resolved_call::requires_proposal(name) != proposal.is_some() {
        return Err(DbErr::Custom(
            "Missing or unexpected action proposal".into(),
        ));
    }
    Ok(())
}

fn validate_outbox_replay(
    outbox: &agent_capability_dispatch_outbox::Model,
    reservation: &agent_grant_reservation::Model,
    work: &agent_action_item::Model,
    request: &PrepareCapabilityCall<'_>,
) -> Result<(), DbErr> {
    let payload: CapabilityDispatchPayload =
        serde_json::from_str(&outbox.payload_json).map_err(json_error)?;
    let expected_dispatch_id = stable_id(
        "capability-dispatch",
        &format!("{}:{}", request.call_id, request.generation),
    );
    if payload.observed_authority
        != desk_diagnose_core::provider_preflight::ObservedCapabilityAuthority::from_call(
            &request.call,
        )
        || outbox.dispatch_id != expected_dispatch_id
        || outbox.work_id != work.id
        || outbox.reservation_id != reservation.reservation_id
        || payload.dispatch_id != expected_dispatch_id
        || payload.window_digest != request.window_digest
        || payload.canonical_input_json != request.canonical_input_json
        || payload.canonical_input_digest_sha256 != request.call.canonical_input_digest_sha256
    {
        return Err(DbErr::Custom(
            "stable dispatch id was replayed with different authority or input".into(),
        ));
    }
    Ok(())
}

async fn load_prepared<C: sea_orm::ConnectionTrait + crate::config::ConfigConnection>(
    db: &C,
    call_id: &str,
) -> Result<Option<(agent_grant_reservation::Model, agent_action_item::Model)>, DbErr> {
    let Some(reservation) = agent_grant_reservation::Entity::find()
        .filter(agent_grant_reservation::Column::CallId.eq(call_id))
        .one(db)
        .await?
    else {
        return Ok(None);
    };
    let work = agent_action_item::Entity::find_by_id(reservation.work_id)
        .one(db)
        .await?
        .ok_or_else(|| DbErr::Custom("grant reservation has no prepared work".into()))?;
    Ok(Some((reservation, work)))
}

fn validate_replay(
    existing: &(agent_grant_reservation::Model, agent_action_item::Model),
    request: &PrepareCapabilityCall<'_>,
) -> Result<PreparedCapabilityCall, DbErr> {
    let (reservation, work) = existing;
    let payload = decode_prepared_payload(work)?;
    if payload.proposal != request.proposal
        || payload.observed_authority
            != desk_diagnose_core::provider_preflight::ObservedCapabilityAuthority::from_call(
                &request.call,
            )
        || reservation.grant_id.as_deref() != request.source.grant_id()
        || payload.source != request.source
        || reservation.run_id != request.call.run_id
        || reservation.canonical_input_digest_sha256 != request.call.canonical_input_digest_sha256
        || reservation.generation
            != i64::try_from(request.generation)
                .map_err(|_| DbErr::Custom("generation exceeds SQLite range".into()))?
        || payload.input_revision != request.input_revision
        || payload.input_watermark != request.input_watermark
        || payload.window_digest != request.window_digest
        || payload.canonical_input_json != request.canonical_input_json
        || payload.provider_id != request.call.provider_id
        || payload.capability_id != request.call.capability_id
        || payload.tool_name != request.call.tool_name
    {
        return Err(DbErr::Custom(
            "stable call id was replayed with different authority or input".into(),
        ));
    }
    Ok(PreparedCapabilityCall {
        work_id: work.id,
        reservation_id: reservation.reservation_id.clone(),
        call_id: reservation.call_id.clone(),
        generation: request.generation,
        idempotent_replay: true,
    })
}

fn validate_prepare(request: &PrepareCapabilityCall<'_>) -> Result<(), DbErr> {
    validate_proposal(request.call.tool_name, request.proposal.as_ref())?;
    for (field, value) in [("call_id", request.call_id), ("turn_id", request.turn_id)]
        .into_iter()
        .chain(request.source.grant_id().map(|id| ("grant_id", id)))
    {
        if value.trim().is_empty() || value.len() > 256 || value.chars().any(char::is_control) {
            return Err(DbErr::Custom(format!("invalid {field}")));
        }
    }
    if request.input_revision == 0
        || request.input_watermark == 0
        || request.generation == 0
        || request.call.run_id.is_empty()
    {
        return Err(DbErr::Custom(
            "invalid prepare revision or generation".into(),
        ));
    }
    if request.exemption.is_some() && request.source.grant_id().is_none() {
        return Err(DbErr::Custom(
            "capability prepare cannot carry both exemption and directory scope".into(),
        ));
    }
    Ok(())
}

pub(crate) fn decode_grant(row: &agent_capability_grant::Model) -> Result<CapabilityGrant, DbErr> {
    let issued: CapabilityGrant =
        serde_json::from_str(&row.issued_payload_json).map_err(json_error)?;
    issued
        .validate()
        .map_err(|error| DbErr::Custom(format!("invalid original capability grant: {error}")))?;
    let grant: CapabilityGrant = serde_json::from_str(&row.payload_json).map_err(json_error)?;
    grant
        .validate()
        .map_err(|error| DbErr::Custom(format!("invalid stored capability grant: {error}")))?;
    let mut immutable = grant.clone();
    immutable.remaining_uses = issued.remaining_uses;
    immutable.revoked_at_unix_ms = issued.revoked_at_unix_ms;
    immutable.revoked_reason = issued.revoked_reason.clone();
    if immutable != issued
        || grant.remaining_uses > issued.remaining_uses
        || row.payload_schema_version != i32::from(grant.schema_version)
        || row.grant_id != grant.grant_id
        || row.run_id != grant.run_id
        || row.actor_id != grant.actor_id
        || row.provider_id != grant.provider_id
        || row.tool_name != grant.tool_name
        || i32::try_from(grant.remaining_uses).ok() != Some(row.remaining_uses)
    {
        return Err(DbErr::Custom(
            "capability grant use projection disagrees with payload".into(),
        ));
    }
    Ok(grant)
}

fn stable_id(prefix: &str, value: &str) -> String {
    format!("{prefix}-{:x}", Sha256::digest(value.as_bytes()))
}

fn timestamp(unix_ms: u64) -> Result<sea_orm::prelude::DateTimeUtc, DbErr> {
    let unix_ms = i64::try_from(unix_ms)
        .map_err(|_| DbErr::Custom("timestamp exceeds SQLite range".into()))?;
    sea_orm::prelude::DateTimeUtc::from_timestamp_millis(unix_ms)
        .ok_or_else(|| DbErr::Custom("invalid timestamp".into()))
}

fn json_error(error: serde_json::Error) -> DbErr {
    DbErr::Custom(format!("capability grant JSON: {error}"))
}

pub(crate) fn validate_completion(completion: &CapabilityDispatchCompletion) -> Result<(), DbErr> {
    if completion.dispatch_id.trim().is_empty()
        || completion.call_id.trim().is_empty()
        || completion.generation == 0
        || completion.result_digest_sha256.len() != 64
        || !completion
            .result_digest_sha256
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
    {
        return Err(DbErr::Custom(
            "invalid capability dispatch completion".into(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    mod computer_binding;
    mod exemption;
    mod observed;
    mod office_directory;
    mod scheduled_admission;

    use std::path::Path;

    use super::*;
    use desk_agent_protocol::{
        AgentScope,
        capability_grant::{
            AiApprovalGrantProvenance, CapabilityGrantIssuer, CapabilityGrantLimits,
            CapabilityGrantUsePolicy, CapabilityRiskTier,
        },
        capability_provider::{CapabilityEffect, ProductSurface},
    };
    use sea_orm::{ConnectionTrait, PaginatorTrait, Schema, Statement};

    const CRASH_DB_ENV: &str = "DESK_SIGNAL_CAPABILITY_CRASH_DB";
    const CRASH_MARKER_ENV: &str = "DESK_SIGNAL_CAPABILITY_CRASH_MARKER";
    const CRASH_PHASE_ENV: &str = "DESK_SIGNAL_CAPABILITY_CRASH_PHASE";

    fn grant(max_uses: u32) -> CapabilityGrant {
        CapabilityGrant {
            schema_version: CAPABILITY_GRANT_SCHEMA_VERSION,
            grant_id: "grant-1".into(),
            actor_id: "actor-1".into(),
            run_id: "run-1".into(),
            input_revision: 1,
            surface: ProductSurface::OssPersonalOwner,
            target_device_id: "device-1".into(),
            target_session_id: Some("session-1".into()),
            provider_id: "file.workspace".into(),
            capability_id: "file.create.text".into(),
            tool_name: "create_artifact".into(),
            tool_schema_version: 1,
            effect: CapabilityEffect::WriteArtifact,
            risk_tier: CapabilityRiskTier::R2,
            resource_scope: vec!["root:selected".into()],
            operation_scope: vec!["create_new".into()],
            export_destinations: Vec::new(),
            allowed_envelope_ids: Vec::new(),
            use_policy: CapabilityGrantUsePolicy::Reusable,
            canonical_input_digest_sha256: None,
            issued_by: CapabilityGrantIssuer::UserDecision,
            issued_at_unix_ms: 100,
            remaining_uses: max_uses,
            limits: CapabilityGrantLimits {
                max_bytes_per_call: 1024,
                max_items_per_call: 1,
                max_calls: max_uses,
            },
            policy_revision: 7,
            readiness_revision: 9,
            revoked_at_unix_ms: None,
            revoked_reason: None,
        }
    }

    async fn file_db(path: &std::path::Path) -> DatabaseConnection {
        let db = crate::config::test_support::Database::connect(format!(
            "sqlite://{}?mode=rwc",
            path.to_string_lossy().replace('\\', "/")
        ))
        .await
        .unwrap();
        db.execute_unprepared(
            "PRAGMA journal_mode = WAL; PRAGMA synchronous = FULL; PRAGMA foreign_keys = ON;",
        )
        .await
        .unwrap();
        crate::db::initialize_schema(&db).await.unwrap();
        db
    }

    async fn insert_session(db: &DatabaseConnection, input_revision: u64, input_seq: u64) {
        let mut session = PersistedAgentSession::new(
            "run-1",
            "actor-1",
            "device-1",
            7,
            AgentScope {
                granted: Vec::new(),
                expires_at: None,
                policy_name: None,
            },
            "1970-01-01T00:00:00.100Z",
        );
        session.input_revision = input_revision;
        session.latest_input_seq = input_seq;
        agent_session::ActiveModel {
            conversation_id: Set("run-1".into()),
            actor_id: Set("actor-1".into()),
            device_id: Set("device-1".into()),
            state_json: Set(session.encode_json_for_storage().unwrap()),
            version: Set(1),
            lease_token: Set(0),
            lease_deadline: Set(None),
            created_at: Set(timestamp(100).unwrap()),
            updated_at: Set(timestamp(100).unwrap()),
            ..Default::default()
        }
        .insert(db)
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn ai_ui_scope_requires_matching_approved_concrete_review_at_intent() {
        use crate::entity::agent_approval_review as review_row;
        use desk_diagnose_core::approval_review::{
            ApprovalReviewDecision, ApprovalVerdict, concrete_call_review_identity,
        };
        let directory = tempfile::tempdir().unwrap();
        let db = file_db(&directory.path().join("concrete-review.db")).await;
        let mut issued = grant(1);
        issued.tool_name = "desktop_run_ui_actions".into();
        issued.issued_by = CapabilityGrantIssuer::AiApproval(AiApprovalGrantProvenance {
            delegation_id: "delegation-1".into(),
            delegation_revision: 1,
            model_config_revision: 1,
            candidate_id: "scope-candidate".into(),
            decision_event_id: "scope-decision".into(),
            goal_id: None,
            goal_revision: None,
        });
        let action = r#"{"steps":[{"action":"invoke"}]}"#;
        let txn = db.begin().await.unwrap();
        assert!(
            concrete_review::require_approved_on(&txn, &issued, "call-1", action, 500,)
                .await
                .is_err()
        );
        let identity = concrete_call_review_identity(&issued, "call-1", action)
            .unwrap()
            .unwrap();
        let decision = ApprovalReviewDecision {
            feedback: None,
            candidate_id: identity.candidate_id.clone(),
            verdict: ApprovalVerdict::Approve,
            reason_code: "safe_action".into(),
            reason: "The exact action is within the owner request.".into(),
            evidence_event_ids: vec!["owner-message".into()],
        };
        review_row::ActiveModel {
            candidate_id: Set(identity.candidate_id.clone()),
            conversation_id: Set(issued.run_id.clone()),
            actor_id: Set(issued.actor_id.clone()),
            device_id: Set(issued.target_device_id.clone()),
            delegation_id: Set("delegation-1".into()),
            model_config_revision: Set(1),
            source_kind: Set("concrete_call".into()),
            source_id: Set("call-1".into()),
            action_sha256: Set(identity.action_sha256.clone()),
            candidate_sha256: Set("binding".into()),
            decision_json: Set(Some(serde_json::to_string(&decision).unwrap())),
            status: Set("approved".into()),
            lease_epoch: Set(1),
            lease_owner: Set(None),
            lease_deadline: Set(None),
            reserved_tokens: Set(1),
            expires_at: Set(1_000),
            created_at: Set(400),
            updated_at: Set(450),
            ..Default::default()
        }
        .insert(&txn)
        .await
        .unwrap();
        assert!(
            concrete_review::require_approved_on(&txn, &issued, "call-1", action, 500,)
                .await
                .is_ok()
        );
        assert!(
            concrete_review::require_approved_on(&txn, &issued, "call-2", action, 500,)
                .await
                .is_err()
        );
        assert!(
            concrete_review::require_approved_on(
                &txn,
                &issued,
                "call-1",
                r#"{"steps":[{"action":"toggle"}]}"#,
                500,
            )
            .await
            .is_err()
        );
        assert!(
            concrete_review::require_approved_on(&txn, &issued, "call-1", action, 1_000,)
                .await
                .is_err()
        );
        issued.issued_by = CapabilityGrantIssuer::UserDecision;
        assert!(
            concrete_review::require_approved_on(&txn, &issued, "call-1", action, 500,)
                .await
                .is_ok()
        );
    }

    async fn advance_session_input(db: &DatabaseConnection, input_revision: u64, input_seq: u64) {
        let row = agent_session::Entity::find()
            .filter(agent_session::Column::ConversationId.eq("run-1"))
            .one(db)
            .await
            .unwrap()
            .unwrap();
        let mut session = PersistedAgentSession::decode_json(&row.state_json).unwrap();
        session.input_revision = input_revision;
        session.latest_input_seq = input_seq;
        let mut active: agent_session::ActiveModel = row.into();
        active.state_json = Set(session.encode_json_for_storage().unwrap());
        active.version = Set(2);
        active.update(db).await.unwrap();
    }

    #[allow(clippy::too_many_arguments)]
    fn request<'a>(
        call_id: &'a str,
        canonical_json: &'a str,
        canonical_digest: &'a str,
        resources: &'a [String],
        operations: &'a [String],
        generation: u64,
    ) -> PrepareCapabilityCall<'a> {
        PrepareCapabilityCall {
            proposal: None,
            source: CallAuthority::Grant("grant-1".into()),
            call_id,
            turn_id: "turn-1",
            input_revision: 1,
            input_watermark: 1,
            generation,
            canonical_input_json: canonical_json,
            call: CapabilityGrantCall {
                actor_id: "actor-1",
                run_id: "run-1",
                input_revision: 1,
                surface: ProductSurface::OssPersonalOwner,
                target_device_id: "device-1",
                target_session_id: Some("session-1"),
                provider_id: "file.workspace",
                capability_id: "file.create.text",
                tool_name: "create_artifact",
                tool_schema_version: 1,
                effect: CapabilityEffect::WriteArtifact,
                risk_tier: CapabilityRiskTier::R2,
                resource_scope: resources,
                operation_scope: operations,
                export_destinations: &[],
                envelope_ids: &[],
                canonical_input_digest_sha256: canonical_digest,
                byte_count: 10,
                item_count: 1,
                policy_revision: 7,
                readiness_revision: 9,
                now_unix_ms: 500,
            },
            exemption: None,
            window_digest: None,
        }
    }

    #[test]
    fn capability_crash_child() {
        let Ok(path) = std::env::var(CRASH_DB_ENV) else {
            return;
        };
        let marker = std::env::var(CRASH_MARKER_ENV).unwrap();
        let phase = std::env::var(CRASH_PHASE_ENV).unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let db = file_db(Path::new(&path)).await;
            insert_session(&db, 1, 1).await;
            let store = SignalCapabilityGrantStore::new(db);
            store.issue(&grant(1)).await.unwrap();
            let resources = vec!["root:selected".into()];
            let operations = vec!["create_new".into()];
            let canonical_json = r#"{"path":"crash.txt"}"#;
            let canonical = format!("{:x}", Sha256::digest(canonical_json.as_bytes()));
            store
                .prepare(request(
                    "call-crash",
                    canonical_json,
                    &canonical,
                    &resources,
                    &operations,
                    1,
                ))
                .await
                .unwrap();
            if matches!(
                phase.as_str(),
                "intent_before_commit" | "after_intent" | "after_claim"
            ) {
                store
                    .record_dispatch_intent(request(
                        "call-crash",
                        canonical_json,
                        &canonical,
                        &resources,
                        &operations,
                        1,
                    ))
                    .await
                    .unwrap();
            }
            if phase == "after_claim" {
                let dispatch_id = stable_id("capability-dispatch", "call-crash:1");
                let claimed = store.claim_dispatch(&dispatch_id, 600).await.unwrap();
                assert!(matches!(claimed, DispatchClaimResult::Claimed(_)));
            }
            assert!(matches!(
                phase.as_str(),
                "after_prepare" | "after_intent" | "after_claim"
            ));
            std::fs::write(marker, b"committed").unwrap();
            loop {
                tokio::time::sleep(std::time::Duration::from_secs(60)).await;
            }
        });
    }

    #[tokio::test]
    async fn command_send_claim_creates_original_exec_task_atomically_and_never_replays() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("command-claim.db");
        let db = file_db(&path).await;
        db.execute(
            Schema::new(db.get_database_backend())
                .entity_table(crate::entity::agent_exec_task::Entity)
                .if_not_exists(),
        )
        .await
        .unwrap();
        insert_session(&db, 1, 1).await;
        let mut grant = grant(1);
        grant.tool_name = desk_agent_protocol::tool_names::COMMAND_RUN.into();
        let row = agent_session::Entity::find()
            .one(&db)
            .await
            .unwrap()
            .unwrap();
        let mut session = PersistedAgentSession::decode_json(&row.state_json).unwrap();
        let policy = desk_diagnose_core::model_egress::ModelEgressPolicy {
            destination: desk_agent_protocol::data_lineage::DestinationIdentity::Model {
                connection_id: "fixture-model".into(),
                connection_revision: 1,
                model_id: "fixture".into(),
                profile_revision: 1,
            },
            selected_source_tools: [grant.tool_name.clone()].into_iter().collect(),
            export_authorization_id: "original-owner-selection".into(),
            now_unix_ms: jiff::Timestamp::now().as_millisecond() as u64,
            byte_cap: desk_diagnose_core::sink_authorizer::MAX_SINK_BYTES,
            permission_resume: false,
        };
        // Dispatch occurred 5m20s ago; the approved runtime is ten minutes.
        let completion = desk_diagnose_core::command_completion::CommandCompletionContext::capture(
            &session,
            policy.destination.clone(),
            policy.now_unix_ms - 320_000,
            600_000,
        )
        .unwrap();
        let export =
            computer_export::ComputerExportContext::capture_command(&policy, &session, &completion)
                .unwrap();
        let store = SignalCapabilityGrantStore::new(db.clone());
        store.issue(&grant).await.unwrap();
        let resources = vec!["root:selected".into()];
        let operations = vec!["create_new".into()];
        let input = r#"{"command":"df -h"}"#;
        let digest = format!("{:x}", Sha256::digest(input.as_bytes()));
        // This fixture tests durable identity/claim transactions, not classification.
        let make_request = || {
            let mut value = request("command-call", input, &digest, &resources, &operations, 1);
            value.call.tool_name = desk_agent_protocol::tool_names::COMMAND_RUN;
            value
        };
        store.prepare(make_request()).await.unwrap();
        let origin = desk_diagnose_core::action_result::ActionResultOrigin {
            command_completion: Some(completion.clone()),
            schema_version: 1,
            turn_fence: desk_diagnose_core::action_turn_fence::AgentTurnFence {
                desktop: None,
                schema_version: 1,
                control_revision: 1,
                conversation_id: "run-1".into(),
                turn_id: "turn-1".into(),
                actor_id: "actor-1".into(),
                device_id: "device-1".into(),
                input_revision: 1,
                lease_token: 1,
            },
            tool_call_id: "original-model-call".into(),
            provider_id: "file.workspace".into(),
            tool_name: desk_agent_protocol::tool_names::COMMAND_RUN.into(),
            source_object_id: "device-1:original-model-call".into(),
            source_envelope_ids: vec!["original-envelope".into()],
            sensitivity: desk_agent_protocol::data_lineage::Sensitivity::Secret,
            retention: desk_agent_protocol::data_lineage::RetentionBoundary {
                expires_at_unix_ms: completion.expires_at_unix_ms,
                delete_with_run: true,
            },
            ephemeral: false,
        };
        let DispatchIntentResult::Recorded { dispatch_id, .. } =
            store.record_dispatch_intent(make_request()).await.unwrap()
        else {
            panic!("expected command intent")
        };
        assert!(
            store
                .claim_command_dispatch(
                    &dispatch_id,
                    600,
                    "host",
                    "wrong-run",
                    "original-model-call",
                    (10000, desk_agent_protocol::exec::ExecRunMode::Foreground),
                    &[],
                    &origin,
                    None
                )
                .await
                .is_err()
        );
        assert_eq!(
            crate::entity::agent_exec_task::Entity::find()
                .count(&db)
                .await
                .unwrap(),
            0
        );
        assert!(matches!(
            store
                .claim_command_dispatch(
                    &dispatch_id,
                    600,
                    "host",
                    "run-1",
                    "original-model-call",
                    (10000, desk_agent_protocol::exec::ExecRunMode::Foreground),
                    &[],
                    &origin,
                    Some(&export)
                )
                .await
                .unwrap(),
            DispatchClaimResult::Claimed(_)
        ));
        let task = crate::agent_exec_store::SignalAgentExecStore::new(db.clone())
            .find("command-call", &dispatch_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(task.tool_call_id, "original-model-call");
        assert_eq!(task.target_connection_id, "host");
        // The authority work and the execution it started share one identity.
        let work = agent_action_item::Entity::find()
            .filter(agent_action_item::Column::ActionRequestId.eq("command-call"))
            .one(&db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(work.exec_request_id.as_deref(), Some("command-call"));
        let other_store = SignalCapabilityGrantStore::new(db.clone());
        assert!(
            other_store
                .claim_command_dispatch(
                    &dispatch_id,
                    700,
                    "host",
                    "run-1",
                    "original-model-call",
                    (10000, desk_agent_protocol::exec::ExecRunMode::Foreground),
                    &[],
                    &origin,
                    None
                )
                .await
                .is_err()
        );
        let exec_store = crate::agent_exec_store::SignalAgentExecStore::new(db.clone());
        let finished = exec_store
            .finalize(
                "host",
                &dispatch_id,
                &desk_agent_protocol::edge_exec::EdgeExecDisposition::Executed {
                    outcome: desk_agent_protocol::AgentOutcome::Err(
                        desk_agent_protocol::AgentError {
                            kind: desk_agent_protocol::AgentErrorKind::Internal,
                            message: "fixture-result".into(),
                            retryable: false,
                            safe_for_model: true,
                            error_code: None,
                        },
                    ),
                },
            )
            .await
            .unwrap()
            .unwrap();
        let before_receipt = agent_capability_dispatch_outbox::Entity::find()
            .one(&db)
            .await
            .unwrap()
            .unwrap();
        let before_work = agent_action_item::Entity::find_by_id(before_receipt.work_id)
            .one(&db)
            .await
            .unwrap()
            .unwrap();
        let txn = db.begin().await.unwrap();
        let staged =
            crate::agent_exec_store::SignalAgentExecStore::command_result_on(&txn, &finished)
                .await
                .unwrap()
                .unwrap();
        let staged_completion = CapabilityDispatchCompletion {
            dispatch_id: dispatch_id.clone(),
            call_id: finished.exec_request_id.clone(),
            generation: 1,
            outcome: CapabilityDispatchOutcome::Succeeded,
            result_digest_sha256: staged.1.result_sha256.clone(),
        };
        SignalCapabilityGrantStore::record_dispatch_completion_on(
            &txn,
            &staged_completion,
            policy.now_unix_ms,
        )
        .await
        .unwrap();
        let staged_row = agent_capability_dispatch_outbox::Entity::find()
            .one(&txn)
            .await
            .unwrap()
            .unwrap();
        assert_ne!(staged_row.payload_json, before_receipt.payload_json);
        assert_eq!(staged_row.state, DISPATCH_OUTBOX_COMPLETED);
        txn.rollback().await.unwrap();
        assert_eq!(
            agent_action_item::Entity::find_by_id(before_work.id)
                .one(&db)
                .await
                .unwrap()
                .unwrap(),
            before_work
        );
        assert_eq!(
            agent_capability_dispatch_outbox::Entity::find()
                .one(&db)
                .await
                .unwrap()
                .unwrap(),
            before_receipt
        );
        let mut forged = finished.clone();
        forged.result_text = Some("not the original device result".into());
        assert!(exec_store.command_result(&forged).await.is_err());
        assert_eq!(
            agent_capability_dispatch_outbox::Entity::find()
                .one(&db)
                .await
                .unwrap()
                .unwrap(),
            before_receipt
        );
        let first = exec_store.command_result(&finished).await.unwrap().unwrap();
        assert_eq!(first.0.content, staged.0.content);
        assert_eq!(first.0.image_data_url, staged.0.image_data_url);
        assert_eq!(first.1, staged.1);
        assert_eq!(
            first.1.envelope.retention.expires_at_unix_ms,
            completion.expires_at_unix_ms
        );
        let mut message = desk_diagnose_core::chat::ChatMessage::untrusted_output(
            &finished.event_id,
            &finished.tool_call_id,
            &finished.exec_request_id,
            &first.0.content,
        );
        message.data_envelope = Some(first.1.envelope.clone());
        session.conversation.push(message);
        session
            .pending_auto_triggers
            .push(desk_diagnose_core::session::PendingWorkTrigger {
                work_id: finished.id,
                kind: desk_diagnose_core::session::WorkKind::AgentExec,
                execution_id: dispatch_id.clone(),
                tool_call_id: finished.tool_call_id.clone(),
                event_id: finished.event_id.clone(),
                chain_id: session.chain_id.clone(),
                since: desk_utils::datetime::rfc3339(jiff::Timestamp::now()),
                binding: None,
            });
        assert_eq!(
            store
                .completion_export(&session, &finished.event_id, &policy.destination)
                .await
                .unwrap(),
            export
        );
        for change in ["input", "chain", "policy", "output", "envelope", "event"] {
            let mut changed = session.clone();
            match change {
                "input" => changed.input_revision += 1,
                "chain" => changed.chain_id = "new-user-chain".into(),
                "policy" => changed.policy_revision += 1,
                "output" => changed
                    .conversation
                    .last_mut()
                    .unwrap()
                    .text
                    .push_str(" changed"),
                "envelope" => changed.conversation.last_mut().unwrap().data_envelope = None,
                "event" => changed.pending_auto_triggers[0].work_id += 1,
                _ => unreachable!(),
            }
            assert!(
                store
                    .completion_export(&changed, &finished.event_id, &policy.destination)
                    .await
                    .is_err(),
                "{change}"
            );
        }
        let other_destination = desk_agent_protocol::data_lineage::DestinationIdentity::Model {
            connection_id: "other-model".into(),
            connection_revision: 1,
            model_id: "fixture".into(),
            profile_revision: 1,
        };
        assert!(
            store
                .completion_export(&session, &finished.event_id, &other_destination)
                .await
                .is_err()
        );
        assert_eq!(
            first.1.envelope.sensitivity,
            desk_agent_protocol::data_lineage::Sensitivity::Secret
        );
        let original_dispatch = agent_capability_dispatch_outbox::Entity::find()
            .one(&db)
            .await
            .unwrap()
            .unwrap();
        for change in ["missing-export", "expired-export", "unselected-command"] {
            let mut payload: serde_json::Value =
                serde_json::from_str(&original_dispatch.payload_json).unwrap();
            match change {
                "missing-export" => {
                    payload.as_object_mut().unwrap().remove("command_export");
                }
                "expired-export" => {
                    payload["command_export"]["captured_at_unix_ms"] = serde_json::json!(1);
                    payload["command_export"]["expires_at_unix_ms"] = serde_json::json!(2);
                }
                "unselected-command" => {
                    payload["command_export"]["selected_source_tools"] = serde_json::json!([])
                }
                _ => unreachable!(),
            }
            let mut changed: agent_capability_dispatch_outbox::ActiveModel =
                original_dispatch.clone().into();
            changed.payload_json = Set(payload.to_string());
            changed.update(&db).await.unwrap();
            assert!(
                store
                    .completion_export(&session, &finished.event_id, &policy.destination)
                    .await
                    .is_err(),
                "{change}"
            );
        }
        let mut restored: agent_capability_dispatch_outbox::ActiveModel =
            original_dispatch.clone().into();
        restored.payload_json = Set(original_dispatch.payload_json);
        restored.update(&db).await.unwrap();
        store
            .revoke(
                &grant.grant_id,
                &grant.actor_id,
                &grant.target_device_id,
                policy.now_unix_ms,
                "owner revoked",
            )
            .await
            .unwrap();
        assert!(
            store
                .completion_export(&session, &finished.event_id, &policy.destination)
                .await
                .is_err()
        );
        assert_eq!(
            first.1.envelope.provenance.source_envelope_ids,
            vec!["original-envelope"]
        );
        // A non-retryable pre-claim failure (no model configuration in this
        // fixture) must not keep this completed command pending forever.
        let mut stored: agent_session::ActiveModel = row.into();
        stored.state_json = Set(session.encode_json_for_storage().unwrap());
        stored.update(&db).await.unwrap();
        exec_store.publish_once().await.unwrap();
        exec_store.publish_once().await.unwrap();
        let settled = agent_session::Entity::find()
            .one(&db)
            .await
            .unwrap()
            .unwrap();
        let settled = PersistedAgentSession::decode_json(&settled.state_json).unwrap();
        assert!(settled.pending_auto_triggers.is_empty());
        assert_eq!(settled.automation_turns_used, 0);
        assert_eq!(settled.conversation.len(), session.conversation.len());
        assert_eq!(
            agent_capability_dispatch_outbox::Entity::find()
                .one(&db)
                .await
                .unwrap()
                .unwrap()
                .state,
            "completed"
        );
        let reloaded = exec_store
            .find("command-call", &dispatch_id)
            .await
            .unwrap()
            .unwrap();
        let replay = exec_store.command_result(&reloaded).await.unwrap().unwrap();
        assert_eq!(
            reloaded.delivery_state,
            crate::agent_exec_store::DELIVERY_CONSUMED
        );
        assert_eq!(replay.0.content, first.0.content);
        assert_eq!(replay.1, first.1);
        assert_eq!(
            crate::entity::agent_exec_task::Entity::find()
                .count(&db)
                .await
                .unwrap(),
            1
        );
        assert_eq!(
            agent_capability_grant::Entity::find()
                .one(&db)
                .await
                .unwrap()
                .unwrap()
                .remaining_uses,
            0
        );
    }

    async fn kill_child_at_boundary(path: &Path, marker: &Path, phase: &str) {
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .arg("--exact")
            .arg("capability_grant_store::tests::capability_crash_child")
            .arg("--nocapture")
            .env(CRASH_DB_ENV, path)
            .env(CRASH_MARKER_ENV, marker)
            .env(CRASH_PHASE_ENV, phase)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let mut committed = false;
        for _ in 0..200 {
            if marker.exists() {
                committed = true;
                break;
            }
            if let Some(status) = child.try_wait().unwrap() {
                panic!("crash fixture exited before commit marker: {status}");
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        assert!(
            committed,
            "crash fixture did not reach the requested boundary"
        );
        child.kill().unwrap();
        let status = child.wait().unwrap();
        assert!(
            !status.success(),
            "fixture must be terminated by the parent"
        );
    }

    #[tokio::test]
    async fn prepared_reservation_and_work_are_atomic_and_replay_after_wal_reopen() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("grant-prepare.db");
        let db = file_db(&path).await;
        let store = SignalCapabilityGrantStore::new(db.clone());
        store.issue(&grant(1)).await.unwrap();
        let resources = vec!["root:selected".into()];
        let operations = vec!["create_new".into()];
        let canonical_json = r#"{"path":"report-a.txt"}"#;
        let canonical = format!("{:x}", Sha256::digest(canonical_json.as_bytes()));
        let prepared = store
            .prepare(request(
                "call-1",
                canonical_json,
                &canonical,
                &resources,
                &operations,
                1,
            ))
            .await
            .unwrap();
        assert!(!prepared.idempotent_replay);
        drop(store);
        db.close().await.unwrap();

        let reopened = crate::config::test_support::Database::connect(format!(
            "sqlite://{}?mode=rw",
            path.display()
        ))
        .await
        .unwrap();
        let store = SignalCapabilityGrantStore::new(reopened.clone());
        let replay = store
            .prepare(request(
                "call-1",
                canonical_json,
                &canonical,
                &resources,
                &operations,
                1,
            ))
            .await
            .unwrap();
        assert!(replay.idempotent_replay);
        assert_eq!(replay.work_id, prepared.work_id);
        assert_eq!(replay.reservation_id, prepared.reservation_id);
        assert!(
            store
                .prepare(request(
                    "call-1",
                    r#"{"path":"report-b.txt"}"#,
                    &format!(
                        "{:x}",
                        Sha256::digest(r#"{"path":"report-b.txt"}"#.as_bytes())
                    ),
                    &resources,
                    &operations,
                    1,
                ))
                .await
                .is_err(),
            "same call id with different canonical input is rejected"
        );
        assert!(
            store
                .prepare(request(
                    "call-2",
                    r#"{"path":"report-b.txt"}"#,
                    &format!(
                        "{:x}",
                        Sha256::digest(r#"{"path":"report-b.txt"}"#.as_bytes())
                    ),
                    &resources,
                    &operations,
                    1,
                ))
                .await
                .is_err(),
            "the one reserved use cannot be consumed again"
        );
        let grant_row = agent_capability_grant::Entity::find()
            .filter(agent_capability_grant::Column::GrantId.eq("grant-1"))
            .one(&reopened)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(grant_row.remaining_uses, 0);
        assert_eq!(
            agent_grant_reservation::Entity::find()
                .count(&reopened)
                .await
                .unwrap(),
            1
        );
        let work = agent_action_item::Entity::find_by_id(prepared.work_id)
            .one(&reopened)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(work.status, CAPABILITY_WORK_PREPARED);
        assert!(work.dispatch_intent_at.is_none());
        reopened.close().await.unwrap();
    }

    #[tokio::test]
    async fn concurrent_reusable_preparations_wait_for_writer_before_reading() {
        let directory = tempfile::tempdir().unwrap();
        let db = file_db(&directory.path().join("reusable-writers.db")).await;
        insert_session(&db, 1, 1).await;
        let store = SignalCapabilityGrantStore::new(db.clone());
        store.issue(&grant(2)).await.unwrap();
        let resources = vec!["root:selected".into()];
        let operations = vec!["create_new".into()];
        let args = r#"{"path":"parallel.txt"}"#;
        let digest = format!("{:x}", Sha256::digest(args.as_bytes()));
        let (left, right) = tokio::join!(
            store.prepare(request(
                "parallel-a",
                args,
                &digest,
                &resources,
                &operations,
                1
            )),
            store.prepare(request(
                "parallel-b",
                args,
                &digest,
                &resources,
                &operations,
                1
            )),
        );
        left.unwrap();
        right.unwrap();
        assert_eq!(
            agent_grant_reservation::Entity::find()
                .count(&db)
                .await
                .unwrap(),
            2
        );
        db.close().await.unwrap();
    }

    #[tokio::test]
    async fn concurrent_dispatch_intents_and_claims_preserve_one_handoff() {
        let directory = tempfile::tempdir().unwrap();
        let db = file_db(&directory.path().join("dispatch-writers.db")).await;
        insert_session(&db, 1, 1).await;
        let store = SignalCapabilityGrantStore::new(db.clone());
        store.issue(&grant(1)).await.unwrap();
        let resources = vec!["root:selected".into()];
        let operations = vec!["create_new".into()];
        let args = r#"{"path":"parallel.txt"}"#;
        let digest = format!("{:x}", Sha256::digest(args.as_bytes()));
        let input = || request("same-call", args, &digest, &resources, &operations, 1);
        store.prepare(input()).await.unwrap();
        let (left, right) = tokio::join!(
            store.record_dispatch_intent(input()),
            store.record_dispatch_intent(input()),
        );
        let DispatchIntentResult::Recorded {
            dispatch_id,
            idempotent_replay: first_replay,
            ..
        } = left.unwrap()
        else {
            panic!("intent must be recorded")
        };
        let DispatchIntentResult::Recorded {
            dispatch_id: second_id,
            idempotent_replay: second_replay,
            ..
        } = right.unwrap()
        else {
            panic!("intent must be recorded")
        };
        assert_eq!(dispatch_id, second_id);
        assert_ne!(first_replay, second_replay);
        let (left, right) = tokio::join!(
            store.claim_dispatch(&dispatch_id, 1001),
            store.claim_dispatch(&dispatch_id, 1001),
        );
        assert_ne!(
            left.is_ok(),
            right.is_ok(),
            "only one handoff may be claimed"
        );
        let rejected = left.err().or_else(|| right.err()).unwrap();
        assert!(!rejected.to_string().contains("locked"), "{rejected}");
        assert_eq!(
            agent_capability_dispatch_outbox::Entity::find()
                .count(&db)
                .await
                .unwrap(),
            1
        );
        assert_eq!(
            agent_grant_reservation::Entity::find()
                .count(&db)
                .await
                .unwrap(),
            1
        );
        db.close().await.unwrap();
    }

    #[tokio::test]
    async fn concurrent_one_shot_prepare_has_one_winner_and_one_complete_fact_set() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("grant-race.db");
        let db = file_db(&path).await;
        let store = SignalCapabilityGrantStore::new(db.clone());
        store.issue(&grant(1)).await.unwrap();
        let resources = vec!["root:selected".into()];
        let operations = vec!["create_new".into()];
        let canonical_json_a = r#"{"path":"a.txt"}"#;
        let canonical_json_b = r#"{"path":"b.txt"}"#;
        let canonical_a = format!("{:x}", Sha256::digest(canonical_json_a.as_bytes()));
        let canonical_b = format!("{:x}", Sha256::digest(canonical_json_b.as_bytes()));
        let (left, right) = tokio::join!(
            store.prepare(request(
                "call-race-a",
                canonical_json_a,
                &canonical_a,
                &resources,
                &operations,
                1,
            )),
            store.prepare(request(
                "call-race-b",
                canonical_json_b,
                &canonical_b,
                &resources,
                &operations,
                1,
            )),
        );
        assert_eq!(usize::from(left.is_ok()) + usize::from(right.is_ok()), 1);
        assert_eq!(
            agent_grant_reservation::Entity::find()
                .count(&db)
                .await
                .unwrap(),
            1
        );
        assert_eq!(
            agent_action_item::Entity::find()
                .filter(agent_action_item::Column::Kind.eq(CAPABILITY_WORK_KIND))
                .count(&db)
                .await
                .unwrap(),
            1
        );
        db.close().await.unwrap();
    }

    #[tokio::test]
    async fn web_host_grant_keeps_its_authority_across_calls_and_releases() {
        let directory = tempfile::tempdir().unwrap();
        let db = file_db(&directory.path().join("web-host.db")).await;
        insert_session(&db, 1, 1).await;
        let store = SignalCapabilityGrantStore::new(db.clone());
        let mut issued = grant(1);
        issued.provider_id = "web.fetch".into();
        issued.capability_id = "web.fetch.page".into();
        issued.tool_name = "web_fetch_page".into();
        issued.effect = CapabilityEffect::ReadExternal;
        issued.risk_tier = CapabilityRiskTier::R1;
        issued.resource_scope = vec!["external_web_host:example.com".into()];
        issued.operation_scope = vec!["fetch_public_web".into()];
        issued.use_policy = CapabilityGrantUsePolicy::UntilRevoked;
        store.issue(&issued).await.unwrap();
        for index in 0..3 {
            let call_id = format!("web-call-{index}");
            let canonical =
                serde_json::json!({"url":format!("http://example.com/page-{index}")}).to_string();
            let digest = format!("{:x}", Sha256::digest(canonical.as_bytes()));
            let mut input = request(
                &call_id,
                &canonical,
                &digest,
                &issued.resource_scope,
                &issued.operation_scope,
                1,
            );
            input.call.provider_id = &issued.provider_id;
            input.call.capability_id = &issued.capability_id;
            input.call.tool_name = &issued.tool_name;
            input.call.effect = issued.effect;
            input.call.risk_tier = issued.risk_tier;
            let prepared = store.prepare(input).await.unwrap();
            assert_eq!(
                decode_grant(
                    &agent_capability_grant::Entity::find()
                        .one(&db)
                        .await
                        .unwrap()
                        .unwrap()
                )
                .unwrap(),
                issued
            );
            store
                .close_prepared_after_review(
                    &call_id,
                    prepared.work_id,
                    600,
                    if index == 2 {
                        "ai_review_limited"
                    } else {
                        "ai_review_unavailable"
                    },
                )
                .await
                .unwrap();
            assert_eq!(
                decode_grant(
                    &agent_capability_grant::Entity::find()
                        .one(&db)
                        .await
                        .unwrap()
                        .unwrap()
                )
                .unwrap(),
                issued
            );
        }
        assert_eq!(
            agent_grant_reservation::Entity::find()
                .count(&db)
                .await
                .unwrap(),
            3
        );
    }

    #[tokio::test]
    async fn reusable_grant_allows_only_bounded_in_scope_calls_without_reprompt() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("grant-reusable.db");
        let db = file_db(&path).await;
        let store = SignalCapabilityGrantStore::new(db.clone());
        store.issue(&grant(2)).await.unwrap();
        let resources = vec!["root:selected".into()];
        let outside = vec!["root:outside".into()];
        let create = vec!["create_new".into()];
        let overwrite = vec!["overwrite".into()];
        let first_json = r#"{"path":"first.txt"}"#;
        let first_digest = format!("{:x}", Sha256::digest(first_json.as_bytes()));

        assert!(
            store
                .prepare(request(
                    "call-outside",
                    first_json,
                    &first_digest,
                    &outside,
                    &create,
                    1,
                ))
                .await
                .is_err()
        );
        assert!(
            store
                .prepare(request(
                    "call-overwrite",
                    first_json,
                    &first_digest,
                    &resources,
                    &overwrite,
                    1,
                ))
                .await
                .is_err()
        );
        let mut oversized = request(
            "call-oversized",
            first_json,
            &first_digest,
            &resources,
            &create,
            1,
        );
        oversized.call.byte_count = 1_025;
        assert!(store.prepare(oversized).await.is_err());
        let untouched = agent_capability_grant::Entity::find()
            .filter(agent_capability_grant::Column::GrantId.eq("grant-1"))
            .one(&db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(untouched.remaining_uses, 2);

        store
            .prepare(request(
                "call-first",
                first_json,
                &first_digest,
                &resources,
                &create,
                1,
            ))
            .await
            .unwrap();
        let second_json = r#"{"path":"second.txt"}"#;
        let second_digest = format!("{:x}", Sha256::digest(second_json.as_bytes()));
        store
            .prepare(request(
                "call-second",
                second_json,
                &second_digest,
                &resources,
                &create,
                1,
            ))
            .await
            .unwrap();
        assert!(
            store
                .prepare(request(
                    "call-third",
                    r#"{"path":"third.txt"}"#,
                    &format!("{:x}", Sha256::digest(r#"{"path":"third.txt"}"#.as_bytes())),
                    &resources,
                    &create,
                    1,
                ))
                .await
                .is_err(),
            "the reusable grant must stop at its durable max_calls limit"
        );
        let exhausted = agent_capability_grant::Entity::find()
            .filter(agent_capability_grant::Column::GrantId.eq("grant-1"))
            .one(&db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(exhausted.remaining_uses, 0);
        let replay = store.issue(&grant(2)).await.unwrap();
        assert_eq!(
            replay, exhausted,
            "issuance retry must not refill consumed uses"
        );
        assert!(store.issue(&grant(3)).await.is_err());
        let revoked = store
            .revoke("grant-1", "actor-1", "device-1", 600, "owner revoked")
            .await
            .unwrap();
        let replay = store.issue(&grant(2)).await.unwrap();
        assert_eq!(decode_grant(&replay).unwrap(), revoked);
        assert_eq!(replay.remaining_uses, 0);
        assert_eq!(
            agent_grant_reservation::Entity::find()
                .count(&db)
                .await
                .unwrap(),
            2
        );
        db.close().await.unwrap();
    }

    #[tokio::test]
    async fn text_read_pages_of_one_source_version_take_one_grant_use() {
        let directory = tempfile::tempdir().unwrap();
        let db = file_db(&directory.path().join("grant-read-pages.db")).await;
        let store = SignalCapabilityGrantStore::new(db.clone());
        let mut read_grant = grant(1);
        read_grant.tool_name = desk_diagnose_core::tool_names::FILE_READ_TEXT.into();
        store.issue(&read_grant).await.unwrap();
        let scope = [vec!["root:selected".into()], vec!["create_new".into()]];
        // Window and search arguments are not part of the canonical input, so
        // every page and search of one source version has the same digest.
        let source_json = r#"{"file":"notes.txt","sha256":"v1"}"#;
        let source = format!("{:x}", Sha256::digest(source_json.as_bytes()));
        let changed_json = r#"{"file":"notes.txt","sha256":"v2"}"#;
        let changed = format!("{:x}", Sha256::digest(changed_json.as_bytes()));
        fn read<'a>(
            call_id: &'a str,
            json: &'a str,
            digest: &'a str,
            [resources, operations]: &'a [Vec<String>; 2],
        ) -> PrepareCapabilityCall<'a> {
            let mut request = request(call_id, json, digest, resources, operations, 1);
            request.call.tool_name = desk_diagnose_core::tool_names::FILE_READ_TEXT;
            request
        }
        let remaining = || async {
            agent_capability_grant::Entity::find()
                .filter(agent_capability_grant::Column::GrantId.eq("grant-1"))
                .one(&db)
                .await
                .unwrap()
                .unwrap()
                .remaining_uses
        };

        let first = store
            .prepare(read("call-page-1", source_json, &source, &scope))
            .await
            .unwrap();
        assert_eq!(remaining().await, 0);
        let grants = store
            .list_for_subject("run-1", "actor-1", "device-1")
            .await
            .unwrap();
        for seconds in [119, 120, 121] {
            let mut repeat = read("call-page-2", source_json, &source, &scope).call;
            repeat.now_unix_ms += seconds * 1000;
            let reopened = SignalCapabilityGrantStore::new(db.clone());
            assert!(
                reopened
                    .find_candidate(&grants, &repeat)
                    .await
                    .unwrap()
                    .is_some()
            );
            assert!(
                reopened
                    .reusable_read_grant_ids("run-1", &grants)
                    .await
                    .unwrap()
                    .contains("grant-1")
            );
        }
        let repeat = read("call-page-2", source_json, &source, &scope).call;
        assert_eq!(
            store
                .find_candidate(&grants, &repeat)
                .await
                .unwrap()
                .map(|grant| grant.grant_id.as_str()),
            Some("grant-1"),
            "a spent grant stays selectable for its own source version"
        );
        let other = read("call-other", changed_json, &changed, &scope).call;
        assert!(
            store
                .find_candidate(&grants, &other)
                .await
                .unwrap()
                .is_none()
        );
        let second = store
            .prepare(read("call-page-2", source_json, &source, &scope))
            .await
            .unwrap();
        let search = store
            .prepare(read("call-search", source_json, &source, &scope))
            .await
            .unwrap();
        assert_eq!(remaining().await, 0);
        let error = store
            .prepare(read("call-other", changed_json, &changed, &scope))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("does not match call"), "{error}");

        // Releasing a page that took no use restores nothing; the source keeps
        // costing its one use while any of its reservations remains.
        store
            .close_prepared_after_review("call-page-2", second.work_id, 500, "ai_review_denied")
            .await
            .unwrap();
        store
            .close_prepared_after_review("call-page-1", first.work_id, 500, "ai_review_denied")
            .await
            .unwrap();
        assert_eq!(remaining().await, 0);
        // A policy stop also releases the source's last use without dispatch.
        store
            .close_prepared_after_review("call-search", search.work_id, 500, "ai_review_limited")
            .await
            .unwrap();
        assert_eq!(remaining().await, 1);
        assert!(
            !store
                .prepared_has_dispatch_intent("call-search", search.work_id)
                .await
                .unwrap()
        );
        store
            .prepare(read("call-other", changed_json, &changed, &scope))
            .await
            .unwrap();
        assert_eq!(remaining().await, 0);
        db.close().await.unwrap();
    }

    #[tokio::test]
    async fn other_tools_take_one_use_per_reservation_of_the_same_input() {
        let directory = tempfile::tempdir().unwrap();
        let db = file_db(&directory.path().join("grant-same-input.db")).await;
        let store = SignalCapabilityGrantStore::new(db.clone());
        store.issue(&grant(1)).await.unwrap();
        let resources = vec!["root:selected".into()];
        let operations = vec!["create_new".into()];
        let json = r#"{"path":"same.txt"}"#;
        let digest = format!("{:x}", Sha256::digest(json.as_bytes()));
        store
            .prepare(request("call-1", json, &digest, &resources, &operations, 1))
            .await
            .unwrap();
        let grants = store
            .list_for_subject("run-1", "actor-1", "device-1")
            .await
            .unwrap();
        let again = request("call-2", json, &digest, &resources, &operations, 1);
        assert!(
            store
                .find_candidate(&grants, &again.call)
                .await
                .unwrap()
                .is_none()
        );
        assert!(store.prepare(again).await.is_err());
        db.close().await.unwrap();
    }

    #[tokio::test]
    async fn dispatch_intent_commits_reservation_work_and_exact_outbox_atomically() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("grant-intent.db");
        let db = file_db(&path).await;
        insert_session(&db, 1, 1).await;
        let store = SignalCapabilityGrantStore::new(db.clone());
        store.issue(&grant(1)).await.unwrap();
        let resources = vec!["root:selected".into()];
        let operations = vec!["create_new".into()];
        let canonical_json = r#"{"path":"report.txt"}"#;
        let canonical = format!("{:x}", Sha256::digest(canonical_json.as_bytes()));
        store
            .prepare(request(
                "call-intent",
                canonical_json,
                &canonical,
                &resources,
                &operations,
                1,
            ))
            .await
            .unwrap();
        let first = store
            .record_dispatch_intent(request(
                "call-intent",
                canonical_json,
                &canonical,
                &resources,
                &operations,
                1,
            ))
            .await
            .unwrap();
        let DispatchIntentResult::Recorded {
            dispatch_id,
            outbox_id,
            idempotent_replay,
        } = first
        else {
            panic!("current input must record an intent")
        };
        assert!(!idempotent_replay);
        let reservation = agent_grant_reservation::Entity::find()
            .filter(agent_grant_reservation::Column::CallId.eq("call-intent"))
            .one(&db)
            .await
            .unwrap()
            .unwrap();
        let work = agent_action_item::Entity::find_by_id(reservation.work_id)
            .one(&db)
            .await
            .unwrap()
            .unwrap();
        let outbox = agent_capability_dispatch_outbox::Entity::find_by_id(outbox_id)
            .one(&db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(reservation.state, RESERVATION_STATUS_COMMITTED);
        assert_eq!(work.status, CAPABILITY_WORK_INTENT_RECORDED);
        assert!(work.dispatch_intent_at.is_some());
        assert_eq!(outbox.state, DISPATCH_OUTBOX_PENDING);
        let payload: CapabilityDispatchPayload =
            serde_json::from_str(&outbox.payload_json).unwrap();
        assert_eq!(payload.dispatch_id, dispatch_id);
        assert_eq!(payload.canonical_input_json, canonical_json);
        assert_eq!(payload.canonical_input_digest_sha256, canonical);
        drop(store);
        db.close().await.unwrap();

        let reopened = crate::config::test_support::Database::connect(format!(
            "sqlite://{}?mode=rw",
            path.display()
        ))
        .await
        .unwrap();
        let replay = SignalCapabilityGrantStore::new(reopened.clone())
            .record_dispatch_intent(request(
                "call-intent",
                canonical_json,
                &canonical,
                &resources,
                &operations,
                1,
            ))
            .await
            .unwrap();
        assert_eq!(
            replay,
            DispatchIntentResult::Recorded {
                dispatch_id,
                outbox_id,
                idempotent_replay: true,
            }
        );
        let grant = agent_capability_grant::Entity::find()
            .filter(agent_capability_grant::Column::GrantId.eq("grant-1"))
            .one(&reopened)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(grant.remaining_uses, 0, "intent never restores the use");
        reopened.close().await.unwrap();
    }

    #[tokio::test]
    async fn late_completion_refines_unknown_once_without_refunding_or_retrying() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("grant-late-completion.db");
        let db = file_db(&path).await;
        insert_session(&db, 1, 1).await;
        let store = SignalCapabilityGrantStore::new(db.clone());
        store.issue(&grant(1)).await.unwrap();
        let resources = vec!["root:selected".into()];
        let operations = vec!["create_new".into()];
        let canonical_json = r#"{"path":"late.txt"}"#;
        let canonical = format!("{:x}", Sha256::digest(canonical_json.as_bytes()));
        store
            .prepare(request(
                "call-late",
                canonical_json,
                &canonical,
                &resources,
                &operations,
                1,
            ))
            .await
            .unwrap();
        let intent = store
            .record_dispatch_intent(request(
                "call-late",
                canonical_json,
                &canonical,
                &resources,
                &operations,
                1,
            ))
            .await
            .unwrap();
        let DispatchIntentResult::Recorded { dispatch_id, .. } = intent else {
            panic!("current input must record an intent")
        };
        let claimed = store.claim_dispatch(&dispatch_id, 600).await.unwrap();
        assert!(matches!(claimed, DispatchClaimResult::Claimed(_)));
        let unknown = store
            .mark_dispatch_outcome_unknown(&dispatch_id, "call-late", 1, 650)
            .await
            .unwrap();
        assert!(!unknown.idempotent_replay);
        assert_eq!(
            store
                .mark_dispatch_outcome_unknown(&dispatch_id, "call-late", 1, 651)
                .await
                .unwrap(),
            DispatchUnknownResult {
                work_id: unknown.work_id,
                idempotent_replay: true,
            }
        );
        let completion = CapabilityDispatchCompletion {
            dispatch_id: dispatch_id.clone(),
            call_id: "call-late".into(),
            generation: 1,
            outcome: CapabilityDispatchOutcome::Succeeded,
            result_digest_sha256: format!("{:x}", Sha256::digest(b"verified result")),
        };
        let first = store
            .record_dispatch_completion(&completion, 700)
            .await
            .unwrap();
        assert!(!first.idempotent_replay);
        assert_eq!(
            store
                .record_dispatch_completion(&completion, 701)
                .await
                .unwrap(),
            DispatchCompletionResult {
                work_id: first.work_id,
                idempotent_replay: true,
            }
        );
        let conflicting = CapabilityDispatchCompletion {
            outcome: CapabilityDispatchOutcome::Failed,
            ..completion.clone()
        };
        assert!(
            store
                .record_dispatch_completion(&conflicting, 702)
                .await
                .is_err()
        );
        let outbox = agent_capability_dispatch_outbox::Entity::find()
            .filter(agent_capability_dispatch_outbox::Column::DispatchId.eq(dispatch_id))
            .one(&db)
            .await
            .unwrap()
            .unwrap();
        let work = agent_action_item::Entity::find_by_id(first.work_id)
            .one(&db)
            .await
            .unwrap()
            .unwrap();
        let stored_grant = agent_capability_grant::Entity::find()
            .filter(agent_capability_grant::Column::GrantId.eq("grant-1"))
            .one(&db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(outbox.state, DISPATCH_OUTBOX_COMPLETED);
        assert_eq!(work.status, CAPABILITY_WORK_SUCCEEDED);
        assert!(work.manual_resolved_at.is_none());
        assert_eq!(stored_grant.remaining_uses, 0);
        db.close().await.unwrap();
    }

    #[tokio::test]
    async fn claimed_dispatch_revalidation_rejects_revocation_and_new_input() {
        for change in ["revoke", "input"] {
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().join(format!("grant-claimed-{change}.db"));
            let db = file_db(&path).await;
            insert_session(&db, 1, 1).await;
            let store = SignalCapabilityGrantStore::new(db.clone());
            store.issue(&grant(1)).await.unwrap();
            let resources = vec!["root:selected".into()];
            let operations = vec!["create_new".into()];
            let canonical_json = r#"{"path":"claimed.txt"}"#;
            let canonical = format!("{:x}", Sha256::digest(canonical_json.as_bytes()));
            store
                .prepare(request(
                    "call-claimed",
                    canonical_json,
                    &canonical,
                    &resources,
                    &operations,
                    1,
                ))
                .await
                .unwrap();
            let intent = store
                .record_dispatch_intent(request(
                    "call-claimed",
                    canonical_json,
                    &canonical,
                    &resources,
                    &operations,
                    1,
                ))
                .await
                .unwrap();
            let DispatchIntentResult::Recorded { dispatch_id, .. } = intent else {
                panic!("current input must record an intent")
            };
            assert!(matches!(
                store.claim_dispatch(&dispatch_id, 600).await.unwrap(),
                DispatchClaimResult::Claimed(_)
            ));
            let current = || {
                let mut request = request(
                    "call-claimed",
                    canonical_json,
                    &canonical,
                    &resources,
                    &operations,
                    1,
                );
                request.call.now_unix_ms = 650;
                request
            };
            assert_eq!(
                store
                    .validate_claimed_dispatch(&dispatch_id, current())
                    .await
                    .unwrap()
                    .grant_id,
                "grant-1"
            );
            match change {
                "revoke" => {
                    store
                        .revoke("grant-1", "actor-1", "device-1", 651, "owner revoked")
                        .await
                        .unwrap();
                }
                "input" => advance_session_input(&db, 2, 2).await,
                _ => unreachable!(),
            }
            assert!(
                store
                    .validate_claimed_dispatch(&dispatch_id, current())
                    .await
                    .is_err(),
                "{change} must invalidate a claimed dispatch before result use"
            );
            db.close().await.unwrap();
        }
    }

    #[tokio::test]
    async fn completion_retries_sqlite_writer_contention_without_replaying_dispatch() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("grant-completion-contention.db");
        let db = file_db(&path).await;
        insert_session(&db, 1, 1).await;
        let store = SignalCapabilityGrantStore::new(db.clone());
        store.issue(&grant(1)).await.unwrap();
        let resources = vec!["root:selected".into()];
        let operations = vec!["create_new".into()];
        let canonical_json = r#"{"path":"contended.txt"}"#;
        let canonical = format!("{:x}", Sha256::digest(canonical_json.as_bytes()));
        store
            .prepare(request(
                "call-contended",
                canonical_json,
                &canonical,
                &resources,
                &operations,
                1,
            ))
            .await
            .unwrap();
        let intent = store
            .record_dispatch_intent(request(
                "call-contended",
                canonical_json,
                &canonical,
                &resources,
                &operations,
                1,
            ))
            .await
            .unwrap();
        let DispatchIntentResult::Recorded { dispatch_id, .. } = intent else {
            panic!("current input must record an intent")
        };
        let claimed = store.claim_dispatch(&dispatch_id, 600).await.unwrap();
        let DispatchClaimResult::Claimed(payload) = claimed else {
            panic!("dispatch must be claimed exactly once")
        };

        let lock_path = path.clone();
        let lock_work_id = payload.work_id;
        let (lock_ready_tx, lock_ready_rx) = std::sync::mpsc::sync_channel(1);
        // Keep the competing writer on an independent OS thread and runtime.
        // This models another process and prevents the fixture's unlock from
        // being queued behind completion retries on SQLx's test worker pool.
        let lock_thread = std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(async move {
                let lock_db = crate::config::test_support::Database::connect(format!(
                    "sqlite://{}?mode=rw",
                    lock_path.display()
                ))
                .await
                .unwrap();
                lock_db
                    .execute_unprepared("PRAGMA busy_timeout = 1000")
                    .await
                    .unwrap();
                let lock_txn = lock_db.begin().await.unwrap();
                agent_action_item::Entity::update_many()
                    .col_expr(
                        agent_action_item::Column::UpdatedAt,
                        Expr::value(timestamp(601).unwrap()),
                    )
                    .filter(agent_action_item::Column::Id.eq(lock_work_id))
                    .exec(&lock_txn)
                    .await
                    .unwrap();
                lock_ready_tx.send(()).unwrap();
                std::thread::sleep(std::time::Duration::from_millis(100));
                lock_txn.commit().await.unwrap();
                lock_db.close().await.unwrap();
            });
        });
        lock_ready_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();

        let completion = CapabilityDispatchCompletion {
            dispatch_id: dispatch_id.clone(),
            call_id: "call-contended".into(),
            generation: 1,
            outcome: CapabilityDispatchOutcome::Succeeded,
            result_digest_sha256: format!("{:x}", Sha256::digest(b"verified result")),
        };
        let completion_store = store.clone();
        let completion_task = tokio::spawn(async move {
            completion_store
                .record_dispatch_completion(&completion, 700)
                .await
        });
        let unlock_task = tokio::task::spawn_blocking(move || lock_thread.join().unwrap());

        let result = completion_task.await.unwrap().unwrap();
        unlock_task.await.unwrap();
        assert_eq!(result.work_id, payload.work_id);
        assert!(!result.idempotent_replay);
        let outbox = agent_capability_dispatch_outbox::Entity::find()
            .filter(agent_capability_dispatch_outbox::Column::DispatchId.eq(dispatch_id))
            .one(&db)
            .await
            .unwrap()
            .unwrap();
        let work = agent_action_item::Entity::find_by_id(payload.work_id)
            .one(&db)
            .await
            .unwrap()
            .unwrap();
        let action_count = agent_action_item::Entity::find().count(&db).await.unwrap();
        assert_eq!(outbox.state, DISPATCH_OUTBOX_COMPLETED);
        assert_eq!(work.status, CAPABILITY_WORK_SUCCEEDED);
        assert_eq!(
            action_count, 1,
            "database retry must not replay the Provider call"
        );
        db.close().await.unwrap();
    }

    #[tokio::test]
    async fn child_kill_reopens_every_dispatch_boundary_conservatively() {
        for phase in [
            "prepare_before_commit",
            "after_prepare",
            "intent_before_commit",
            "after_intent",
            "after_claim",
        ] {
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().join(format!("grant-{phase}.db"));
            let marker = directory.path().join("boundary.marker");
            kill_child_at_boundary(&path, &marker, phase).await;

            let reopened = crate::config::test_support::Database::connect(format!(
                "sqlite://{}?mode=rw",
                path.display()
            ))
            .await
            .unwrap();
            let quick_check: String = reopened
                .query_one_raw(Statement::from_string(
                    reopened.get_database_backend(),
                    "PRAGMA quick_check".to_string(),
                ))
                .await
                .unwrap()
                .unwrap()
                .try_get("", "quick_check")
                .unwrap();
            assert_eq!(quick_check, "ok");
            let grant_row = agent_capability_grant::Entity::find()
                .filter(agent_capability_grant::Column::GrantId.eq("grant-1"))
                .one(&reopened)
                .await
                .unwrap()
                .unwrap();
            let reservation = agent_grant_reservation::Entity::find()
                .filter(agent_grant_reservation::Column::CallId.eq("call-crash"))
                .one(&reopened)
                .await
                .unwrap();
            if phase == "prepare_before_commit" {
                assert_eq!(grant_row.remaining_uses, 1);
                assert!(reservation.is_none());
                assert_eq!(
                    agent_action_item::Entity::find()
                        .filter(agent_action_item::Column::Kind.eq(CAPABILITY_WORK_KIND))
                        .count(&reopened)
                        .await
                        .unwrap(),
                    0
                );
                assert_eq!(
                    agent_capability_dispatch_outbox::Entity::find()
                        .count(&reopened)
                        .await
                        .unwrap(),
                    0
                );
                reopened.close().await.unwrap();
                continue;
            }
            let reservation = reservation.unwrap();
            let work = agent_action_item::Entity::find_by_id(reservation.work_id)
                .one(&reopened)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(grant_row.remaining_uses, 0);
            assert_eq!(reservation.generation, 1);

            if matches!(phase, "after_prepare" | "intent_before_commit") {
                assert_eq!(reservation.state, RESERVATION_STATUS_RESERVED);
                assert_eq!(work.status, CAPABILITY_WORK_PREPARED);
                assert_eq!(
                    agent_capability_dispatch_outbox::Entity::find()
                        .count(&reopened)
                        .await
                        .unwrap(),
                    0
                );
                let resources = vec!["root:selected".into()];
                let operations = vec!["create_new".into()];
                let canonical_json = r#"{"path":"crash.txt"}"#;
                let canonical = format!("{:x}", Sha256::digest(canonical_json.as_bytes()));
                let replay = SignalCapabilityGrantStore::new(reopened.clone())
                    .prepare(request(
                        "call-crash",
                        canonical_json,
                        &canonical,
                        &resources,
                        &operations,
                        1,
                    ))
                    .await
                    .unwrap();
                assert!(replay.idempotent_replay);
            } else {
                assert_eq!(reservation.state, RESERVATION_STATUS_COMMITTED);
                let expected_outbox = if phase == "after_claim" {
                    DISPATCH_OUTBOX_SENDING
                } else {
                    DISPATCH_OUTBOX_PENDING
                };
                let expected_work = if phase == "after_claim" {
                    CAPABILITY_WORK_DISPATCHING
                } else {
                    CAPABILITY_WORK_INTENT_RECORDED
                };
                assert_eq!(work.status, expected_work);
                let before_recovery = agent_capability_dispatch_outbox::Entity::find()
                    .filter(agent_capability_dispatch_outbox::Column::CallId.eq("call-crash"))
                    .one(&reopened)
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(before_recovery.state, expected_outbox);
                assert_eq!(
                    SignalCapabilityGrantStore::new(reopened.clone())
                        .recover_unfinished_dispatches_after_restart(800)
                        .await
                        .unwrap(),
                    1
                );
                let outbox = agent_capability_dispatch_outbox::Entity::find()
                    .filter(agent_capability_dispatch_outbox::Column::CallId.eq("call-crash"))
                    .one(&reopened)
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(outbox.state, DISPATCH_OUTBOX_OUTCOME_UNKNOWN);
                let recovered = agent_action_item::Entity::find_by_id(work.id)
                    .one(&reopened)
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(recovered.status, CAPABILITY_WORK_OUTCOME_UNKNOWN);
            }
            reopened.close().await.unwrap();
        }
    }

    #[tokio::test]
    async fn newer_user_input_before_intent_releases_exactly_once_and_writes_no_outbox() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("grant-superseded.db");
        let db = file_db(&path).await;
        insert_session(&db, 1, 1).await;
        let store = SignalCapabilityGrantStore::new(db.clone());
        store.issue(&grant(1)).await.unwrap();
        let resources = vec!["root:selected".into()];
        let operations = vec!["create_new".into()];
        let canonical_json = r#"{"path":"stale.txt"}"#;
        let canonical = format!("{:x}", Sha256::digest(canonical_json.as_bytes()));
        let prepared = store
            .prepare(request(
                "call-stale",
                canonical_json,
                &canonical,
                &resources,
                &operations,
                1,
            ))
            .await
            .unwrap();
        advance_session_input(&db, 2, 2).await;
        assert_eq!(
            store
                .record_dispatch_intent(request(
                    "call-stale",
                    canonical_json,
                    &canonical,
                    &resources,
                    &operations,
                    1,
                ))
                .await
                .unwrap(),
            DispatchIntentResult::SupersededBeforeIntent {
                work_id: prepared.work_id,
                idempotent_replay: false,
            }
        );
        assert_eq!(
            store
                .record_dispatch_intent(request(
                    "call-stale",
                    canonical_json,
                    &canonical,
                    &resources,
                    &operations,
                    1,
                ))
                .await
                .unwrap(),
            DispatchIntentResult::SupersededBeforeIntent {
                work_id: prepared.work_id,
                idempotent_replay: true,
            }
        );
        let grant = agent_capability_grant::Entity::find()
            .filter(agent_capability_grant::Column::GrantId.eq("grant-1"))
            .one(&db)
            .await
            .unwrap()
            .unwrap();
        let reservation = agent_grant_reservation::Entity::find()
            .filter(agent_grant_reservation::Column::CallId.eq("call-stale"))
            .one(&db)
            .await
            .unwrap()
            .unwrap();
        let work = agent_action_item::Entity::find_by_id(prepared.work_id)
            .one(&db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(grant.remaining_uses, 1);
        assert_eq!(reservation.state, RESERVATION_STATUS_RELEASED);
        assert_eq!(work.status, CAPABILITY_WORK_SUPERSEDED);
        assert!(work.dispatch_intent_at.is_none());
        assert_eq!(
            agent_capability_dispatch_outbox::Entity::find()
                .count(&db)
                .await
                .unwrap(),
            0
        );
        db.close().await.unwrap();
    }

    #[tokio::test]
    async fn restart_after_intent_marks_pending_and_sending_unknown_without_retry_or_refund() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("grant-restart.db");
        let db = file_db(&path).await;
        insert_session(&db, 1, 1).await;
        let store = SignalCapabilityGrantStore::new(db.clone());
        store.issue(&grant(2)).await.unwrap();
        let resources = vec!["root:selected".into()];
        let operations = vec!["create_new".into()];
        let pending_json = r#"{"path":"pending.txt"}"#;
        let sending_json = r#"{"path":"sending.txt"}"#;
        let pending_digest = format!("{:x}", Sha256::digest(pending_json.as_bytes()));
        let sending_digest = format!("{:x}", Sha256::digest(sending_json.as_bytes()));
        for (call_id, canonical_json, digest) in [
            ("call-pending", pending_json, pending_digest.as_str()),
            ("call-sending", sending_json, sending_digest.as_str()),
        ] {
            store
                .prepare(request(
                    call_id,
                    canonical_json,
                    digest,
                    &resources,
                    &operations,
                    1,
                ))
                .await
                .unwrap();
            store
                .record_dispatch_intent(request(
                    call_id,
                    canonical_json,
                    digest,
                    &resources,
                    &operations,
                    1,
                ))
                .await
                .unwrap();
        }
        let sending_row = agent_capability_dispatch_outbox::Entity::find()
            .filter(agent_capability_dispatch_outbox::Column::CallId.eq("call-sending"))
            .one(&db)
            .await
            .unwrap()
            .unwrap();
        let claimed = store
            .claim_dispatch(&sending_row.dispatch_id, 600)
            .await
            .unwrap();
        let DispatchClaimResult::Claimed(payload) = claimed else {
            panic!("fresh intent must be claimable exactly once")
        };
        assert_eq!(payload.canonical_input_json, sending_json);
        assert_eq!(payload.canonical_input_digest_sha256, sending_digest);
        drop(store);
        db.close().await.unwrap();

        let reopened = crate::config::test_support::Database::connect(format!(
            "sqlite://{}?mode=rw",
            path.display()
        ))
        .await
        .unwrap();
        let store = SignalCapabilityGrantStore::new(reopened.clone());
        assert_eq!(
            store
                .recover_unfinished_dispatches_after_restart(700)
                .await
                .unwrap(),
            2,
            "both pre-handoff and handoff-in-progress intents are uncertain after restart"
        );
        assert_eq!(
            store
                .recover_unfinished_dispatches_after_restart(701)
                .await
                .unwrap(),
            0,
            "recovery is idempotent"
        );
        let rows = agent_capability_dispatch_outbox::Entity::find()
            .all(&reopened)
            .await
            .unwrap();
        assert_eq!(rows.len(), 2);
        for row in rows {
            assert_eq!(row.state, DISPATCH_OUTBOX_OUTCOME_UNKNOWN);
            assert_eq!(
                store.claim_dispatch(&row.dispatch_id, 800).await.unwrap(),
                DispatchClaimResult::OutcomeUnknown {
                    dispatch_id: row.dispatch_id.clone(),
                }
            );
            let work = agent_action_item::Entity::find_by_id(row.work_id)
                .one(&reopened)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(work.status, CAPABILITY_WORK_OUTCOME_UNKNOWN);
        }
        let grant = agent_capability_grant::Entity::find()
            .filter(agent_capability_grant::Column::GrantId.eq("grant-1"))
            .one(&reopened)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            grant.remaining_uses, 0,
            "uncertain intents are never refunded"
        );
        reopened.close().await.unwrap();
    }

    #[tokio::test]
    async fn revocation_blocks_new_reserve_and_releases_prepared_use_before_intent() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("grant-revoke.db");
        let db = file_db(&path).await;
        insert_session(&db, 1, 1).await;
        let store = SignalCapabilityGrantStore::new(db.clone());
        store.issue(&grant(1)).await.unwrap();
        let resources = vec!["root:selected".into()];
        let operations = vec!["create_new".into()];
        let canonical_json = r#"{"path":"revoked.txt"}"#;
        let canonical = format!("{:x}", Sha256::digest(canonical_json.as_bytes()));
        let prepared = store
            .prepare(request(
                "call-revoked",
                canonical_json,
                &canonical,
                &resources,
                &operations,
                1,
            ))
            .await
            .unwrap();
        let revoked = store
            .revoke("grant-1", "actor-1", "device-1", 600, "owner revoked")
            .await
            .unwrap();
        assert_eq!(revoked.revoked_at_unix_ms, Some(600));
        assert!(
            store
                .prepare(request(
                    "call-after-revoke",
                    canonical_json,
                    &canonical,
                    &resources,
                    &operations,
                    1,
                ))
                .await
                .is_err()
        );
        assert_eq!(
            store
                .record_dispatch_intent(request(
                    "call-revoked",
                    canonical_json,
                    &canonical,
                    &resources,
                    &operations,
                    1,
                ))
                .await
                .unwrap(),
            DispatchIntentResult::RevokedBeforeIntent {
                work_id: prepared.work_id,
                idempotent_replay: false,
            }
        );
        assert_eq!(
            store
                .record_dispatch_intent(request(
                    "call-revoked",
                    canonical_json,
                    &canonical,
                    &resources,
                    &operations,
                    1,
                ))
                .await
                .unwrap(),
            DispatchIntentResult::RevokedBeforeIntent {
                work_id: prepared.work_id,
                idempotent_replay: true,
            }
        );
        let grants = store
            .list_for_subject("run-1", "actor-1", "device-1")
            .await
            .unwrap();
        assert_eq!(grants.len(), 1);
        assert_eq!(grants[0].remaining_uses, 1);
        assert_eq!(grants[0].revoked_reason.as_deref(), Some("owner revoked"));
        assert_eq!(
            agent_capability_dispatch_outbox::Entity::find()
                .count(&db)
                .await
                .unwrap(),
            0
        );
        db.close().await.unwrap();
    }
    #[tokio::test]
    async fn task_grant_persists_parent_schema_and_rejects_metadata_drift() {
        use desk_agent_protocol::capability_grant::{
            CAPABILITY_GRANT_SCHEMA_VERSION, TaskGrantProvenance,
        };
        let directory = tempfile::tempdir().unwrap();
        let db = file_db(&directory.path().join("task-grant.db")).await;
        let store = SignalCapabilityGrantStore::new(db.clone());
        let mut task = grant(1);
        task.schema_version = CAPABILITY_GRANT_SCHEMA_VERSION;
        task.issued_by = CapabilityGrantIssuer::ScheduledRun {
            task: TaskGrantProvenance {
                schedule_id: "schedule-1".into(),
                scheduled_run_id: "scheduled-run-1".into(),
                task_revision: 1,
                policy_revision: 3,
                recovery_epoch: 4,
            },
            exception: None,
        };
        let row = store.issue(&task).await.unwrap();
        assert_eq!(
            row.payload_schema_version,
            i32::from(CAPABILITY_GRANT_SCHEMA_VERSION)
        );
        assert_eq!(
            store
                .list_for_subject("run-1", "actor-1", "device-1")
                .await
                .unwrap(),
            vec![task.clone()]
        );
        let mut substituted = task.clone();
        if let CapabilityGrantIssuer::ScheduledRun { task: parent, .. } = &mut substituted.issued_by
        {
            parent.policy_revision += 1;
        }
        assert!(store.issue(&substituted).await.is_err());
        agent_capability_grant::Entity::update_many()
            .set(agent_capability_grant::ActiveModel {
                payload_schema_version: Set(2),
                ..Default::default()
            })
            .filter(agent_capability_grant::Column::GrantId.eq(&task.grant_id))
            .exec(&db)
            .await
            .unwrap();
        assert!(
            store
                .list_for_subject("run-1", "actor-1", "device-1")
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn directory_scope_grant_prepares_claims_and_blocks_revocation_at_every_stage() {
        use desk_agent_protocol::capability_grant::DirectoryConsentAuthority;
        use desk_agent_protocol::computer_use::{ObjectKind, ObjectRef};
        use desk_diagnose_core::file_scope::{DirectoryConsentSource, DirectoryProposal};
        use desk_diagnose_core::session::AgentSessionSurface;

        for stage in ["approved", "revoke-before-prepare", "revoke-before-claim"] {
            let temp = tempfile::tempdir().unwrap();
            let db = file_db(&temp.path().join("dir-scope.db")).await;
            insert_session(&db, 1, 1).await;

            async fn set_dir(db: &DatabaseConnection, revoke: bool) {
                let row = agent_session::Entity::find()
                    .one(db)
                    .await
                    .unwrap()
                    .unwrap();
                let mut session = PersistedAgentSession::decode_json(&row.state_json).unwrap();
                session.adopt_client_metadata(Some("client"), AgentSessionSurface::AiAgent);
                if !revoke {
                    session
                        .begin_focus_epoch(session.input_revision, std::iter::empty::<String>())
                        .unwrap();
                    let subject = session
                        .file_scope_subject("actor-1", "device-1", "run-1")
                        .unwrap();
                    session
                        .file_scope
                        .propose(
                            &subject,
                            0,
                            DirectoryProposal {
                                source_directory_handle: None,
                                request_id: "dir-root".into(),
                                requested_path: "/tmp/workspace".into(),
                                canonical_path: "/tmp/workspace".into(),
                                purpose: "inspect source files".into(),
                                source: DirectoryConsentSource::OwnerSelection,
                                directory: ObjectRef {
                                    token: "dir-token".into(),
                                    snapshot_id: "worker:1".into(),
                                    object_kind: ObjectKind::Directory,
                                },
                            },
                            100,
                        )
                        .unwrap();
                    session
                        .file_scope
                        .decide(&subject, 1, "dir-root", true, 100)
                        .unwrap();
                } else {
                    let subject = session
                        .file_scope_subject("actor-1", "device-1", "run-1")
                        .unwrap();
                    session.file_scope.revoke(&subject, 2, "dir-root").unwrap();
                }
                let mut active: agent_session::ActiveModel = row.into();
                active.state_json = Set(session.encode_json_for_storage().unwrap());
                active.update(db).await.unwrap();
            }

            set_dir(&db, false).await;
            if stage == "revoke-before-prepare" {
                set_dir(&db, true).await;
            }

            let registry = desk_diagnose_core::ai_agent::ai_agent_provider_registry();
            let store = SignalCapabilityGrantStore::new(db.clone());
            let count = if stage == "approved" { 105 } else { 1 };
            for index in 0..count {
                let (name, provider, capability, input) = match index {
                    0..7 => (
                        "file_list",
                        "file.workspace",
                        "file.list",
                        serde_json::json!({"directory_request_id":"dir-root","relative_path":format!("src/{index}")}),
                    ),
                    7..53 => (
                        "file_search_text",
                        "file.search",
                        "file.search.text",
                        serde_json::json!({"directory_request_id":"dir-root","relative_path":"src","query":format!("needle-{index}")}),
                    ),
                    _ => (
                        "file_read_text",
                        "file.content",
                        "file.read.text",
                        serde_json::json!({"directory_request_id":"dir-root","relative_path":format!("src/{index}.rs")}),
                    ),
                };
                let canonical =
                    desk_diagnose_core::permission_tools::canonical_tool_permission_input_json(
                        name, input,
                    )
                    .unwrap();
                let digest = format!("{:x}", Sha256::digest(canonical.as_bytes()));
                let resources = vec!["root:selected".to_string()];
                let operations = vec!["read_file".to_string()];
                let id = format!("dir-read-{index}");
                let call_id = id.as_str();

                let make_req = || {
                    let mut req = request(call_id, &canonical, &digest, &resources, &operations, 1);

                    req.call.provider_id = provider;
                    req.call.capability_id = capability;
                    req.call.tool_name = name;
                    req.call.effect = CapabilityEffect::ReadFile;
                    req.call.risk_tier = CapabilityRiskTier::R1;
                    req.call.target_session_id = None;
                    req.call.byte_count = canonical.len() as u64;
                    req.source = CallAuthority::Directory(
                        desk_diagnose_core::file_model_input::DirectoryReadAuthority {
                            directory_request_id: "dir-root".into(),
                            file_scope_revision: 1,
                            consent_source: DirectoryConsentAuthority::OwnerSelection,
                        },
                    );
                    req
                };

                if stage == "revoke-before-prepare" {
                    assert!(store.prepare_outcome(make_req(), &registry).await.is_err());
                    assert_eq!(
                        agent_capability_grant::Entity::find()
                            .count(&db)
                            .await
                            .unwrap(),
                        0
                    );
                    assert_eq!(
                        agent_capability_dispatch_outbox::Entity::find()
                            .count(&db)
                            .await
                            .unwrap(),
                        0
                    );
                    break;
                }

                let CapabilityPreparation::Ready(prepared) =
                    store.prepare_outcome(make_req(), &registry).await.unwrap()
                else {
                    panic!("approved directory scope read should be ready");
                };
                assert_eq!(
                    store.prepared_authority(call_id).await.unwrap(),
                    Some(make_req().source)
                );
                assert!(!prepared.idempotent_replay);

                let DispatchIntentResult::Recorded { dispatch_id, .. } =
                    store.record_dispatch_intent(make_req()).await.unwrap()
                else {
                    panic!("directory scope dispatch intent should record");
                };

                if stage == "revoke-before-claim" {
                    set_dir(&db, true).await;
                    assert!(store.claim_dispatch(&dispatch_id, 600).await.is_err());
                    break;
                }

                assert!(matches!(
                    store.claim_dispatch(&dispatch_id, 600).await.unwrap(),
                    DispatchClaimResult::Claimed(_)
                ));
                let completion = CapabilityDispatchCompletion {
                    dispatch_id,
                    call_id: call_id.into(),
                    generation: 1,
                    outcome: CapabilityDispatchOutcome::Succeeded,
                    result_digest_sha256: format!("{:x}", Sha256::digest(call_id.as_bytes())),
                };
                assert!(
                    !store
                        .record_dispatch_completion(&completion, 700)
                        .await
                        .unwrap()
                        .idempotent_replay
                );
            }
            if stage == "approved" {
                assert_eq!(
                    agent_capability_dispatch_outbox::Entity::find()
                        .count(&db)
                        .await
                        .unwrap(),
                    105
                );
                assert_eq!(
                    agent_capability_grant::Entity::find()
                        .count(&db)
                        .await
                        .unwrap(),
                    0
                );
            }
            let grants = store
                .list_for_subject("run-1", "actor-1", "device-1")
                .await
                .unwrap();
            assert!(grants.is_empty());
            db.close().await.unwrap();
        }
    }
}
