//! Owner-scoped durable task storage; transport authorization happens upstream.
use crate::config::connection::DatabaseConnection;
use crate::entity::agent_schedule as entity;
#[cfg(test)]
use desk_agent_data_store::entity_table::EntityTableExt;
use desk_agent_protocol::schedule::ScheduleCreation;
#[cfg(test)]
use desk_diagnose_core::schedule::lifecycle::FailureState;
#[cfg(test)]
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter, Set};

mod history;
mod model_management;
mod proposal;
mod proposal_review;
pub(crate) use desk_agent_data_store::proposal_review::review_proposal_on;
pub(crate) use proposal_review::decide_by_ai_on;
mod search;
pub use desk_agent_data_store::schedule::RunHistoryPage;
mod fresh_admission;
mod fresh_children;
mod fresh_children_settlement;
mod fresh_model;
mod fresh_recovery;
mod fresh_result;
mod fresh_session;
pub(crate) use desk_agent_data_store::schedule::TaskReceiptContext;
mod approval_admission;
mod approval_claim;
mod approval_expiry;
mod approval_request;
mod continuation_wait;
mod session_host;
pub(crate) use approval_admission::lock_fresh_approval_on;
pub(crate) use approval_request::{validate_task_directory_on, validate_task_permission_on};
pub use fresh_admission::{ClaimedFreshTask, FreshTaskClaim};
pub use fresh_model::FreshModelDispatch;
pub(crate) use session_host::SignalScheduleHost;
mod materializer;
pub use materializer::ScheduleScanReport;
pub(crate) mod budget;
pub(crate) use desk_agent_data_store::schedule::CurrentDelegationSourceAuthority;
pub use desk_agent_data_store::schedule::{
    CurrentTaskAuthority, TaskBudgetKind, TaskBudgetRequest,
};
mod cancel;
mod device_wait;
mod edit;
mod subject;
pub use resume_activation::ProposalDecider;
pub use subject::SignalTaskSubjectVerifier;
mod queue;
mod resume_admission;
pub(crate) use resume_admission::{
    admit_scheduled_task_call, fresh_action_authority_on, lock_action_session,
};
mod continuation_candidates;
mod continuation_heartbeat;
mod resume_activation;
mod resume_claim;
mod resume_lease;
pub use continuation_heartbeat::ScheduleHeartbeat;
pub use desk_agent_data_store::schedule::ScheduleStoreError;
use desk_agent_data_store::schedule::{digest, json, key};
pub use resume_claim::{ClaimedContinuation, ContinuationClaim, ContinuationPermissionClaim};
pub use resume_lease::{ContinuationLease, FreshTaskLease};
mod resume_result;
mod settlement;

/// A conversation timer must run before its source session can be reclaimed.
/// Fits a published spec under the caller's transaction to the current window.
pub(super) async fn check_resume_retention(
    txn: &crate::config::connection::DatabaseTransaction,
    spec: &desk_agent_protocol::schedule::ScheduleSpec,
    now_ms: i64,
) -> Result<desk_agent_protocol::schedule::ScheduleSpec, ScheduleStoreError> {
    let days = crate::usage_retention::load(txn).await?.agent_session_days;
    desk_diagnose_core::schedule::retention::fit_resume_retention(
        spec,
        now_ms,
        desk_diagnose_core::schedule::retention::retention_ms_from_days(days),
    )
    .map_err(|exceeded| ScheduleStoreError::ExceedsSessionRetention {
        max_delay_seconds: exceeded.max_delay_seconds,
    })
}

#[derive(Clone)]
pub struct ScheduleStore {
    db: DatabaseConnection,
}
impl ScheduleStore {
    pub(crate) async fn database_time(&self) -> Result<i64, ScheduleStoreError> {
        desk_agent_data_store::schedule::database_now(&self.db).await
    }

    pub fn new(db: DatabaseConnection) -> Self {
        Self { db }
    }

    /// Pausing scheduling never pretends to cancel an already dispatched action.
    pub async fn pause(
        &self,
        owner: i32,
        schedule_id: &str,
        expected_revision: i64,
        now_ms: i64,
    ) -> Result<entity::Model, ScheduleStoreError> {
        let txn = crate::db::begin_write(&self.db, crate::entity::agent_schedule::Entity).await?;
        desk_agent_data_store::schedule::pause_on(
            &txn,
            owner,
            schedule_id,
            expected_revision,
            now_ms,
        )
        .await?;
        txn.commit().await?;
        self.read(owner, schedule_id).await
    }

    /// Test helper: insert a pending task row without enabling it.
    #[cfg(test)]
    pub async fn create_pending_task(
        &self,
        owner: i32,
        request: &ScheduleCreation,
        now_ms: i64,
    ) -> Result<entity::Model, ScheduleStoreError> {
        use sea_orm::TransactionTrait;
        let txn = self.db.begin().await?;
        let task = Self::create_task_on(&txn, owner, request, now_ms, None).await?;
        txn.commit().await?;
        Ok(task)
    }

    pub(crate) async fn create_task_on(
        txn: &crate::config::connection::DatabaseTransaction,
        owner: i32,
        request: &ScheduleCreation,
        now_ms: i64,
        original: Option<&desk_diagnose_core::session::PersistedAgentSession>,
    ) -> Result<entity::Model, ScheduleStoreError> {
        desk_agent_data_store::schedule::create_task_on(
            &SignalScheduleHost,
            txn,
            owner,
            request,
            now_ms,
            original,
        )
        .await
    }

    pub async fn read(
        &self,
        owner: i32,
        schedule_id: &str,
    ) -> Result<entity::Model, ScheduleStoreError> {
        desk_agent_data_store::schedule::read(&self.db, owner, schedule_id).await
    }

    pub async fn list(
        &self,
        owner: i32,
        after_id: i64,
        limit: u64,
    ) -> Result<Vec<entity::Model>, ScheduleStoreError> {
        desk_agent_data_store::schedule::list(&self.db, owner, after_id, limit).await
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use sea_orm::TransactionTrait;

    #[tokio::test]
    async fn pause_preserves_active_work_and_blockers_and_rejects_stale_revision() {
        use desk_agent_protocol::schedule::SchedulePauseReason;
        let store = store().await;
        let row = store.create_pending_task(1, &draft(), 1000).await.unwrap();
        let mut failures = FailureState::default();
        failures
            .pause_reasons
            .insert(SchedulePauseReason::UnknownSideEffect);
        entity::Entity::update_many()
            .set(entity::ActiveModel {
                status: Set("active".into()),
                next_run_at: Set(Some(5000)),
                active_run_id: Set(Some("running-1".into())),
                failure_state_json: Set(json(&failures).unwrap()),
                ..Default::default()
            })
            .filter(entity::Column::Id.eq(row.id))
            .exec(&store.db)
            .await
            .unwrap();
        let paused = store.pause(1, &row.schedule_id, 1, 2000).await.unwrap();
        assert_eq!(paused.active_run_id.as_deref(), Some("running-1"));
        assert!(paused.next_run_at.is_none());
        let state: FailureState = serde_json::from_str(&paused.failure_state_json).unwrap();
        assert!(state.pause_reasons.contains(&SchedulePauseReason::User));
        assert!(
            state
                .pause_reasons
                .contains(&SchedulePauseReason::UnknownSideEffect)
        );
        assert!(matches!(
            store.pause(1, &row.schedule_id, 1, 3000).await,
            Err(ScheduleStoreError::Conflict)
        ));
        assert!(matches!(
            store.pause(2, &row.schedule_id, 2, 3000).await,
            Err(ScheduleStoreError::NotFound)
        ));
    }
    use desk_agent_protocol::schedule::{
        ScheduleCreationSource, ScheduleRule, ScheduleSpec, ScheduledTaskKind,
    };
    use sea_orm::{ConnectionTrait, Schema};
    pub(crate) fn draft() -> ScheduleCreation {
        ScheduleCreation {
            time_confirmation: None,
            client_create_key: "create-1".into(),
            kind: ScheduledTaskKind::FreshTask,
            target_device_id: "device-1".into(),
            title: "Report".into(),
            prompt: "Write a daily report".into(),
            locale: Some("en".into()),
            model_id: None,
            spec: ScheduleSpec {
                until: None,
                schema_version: 1,
                rule: ScheduleRule::Daily {
                    utc_time: "06:00:00".into(),
                },
            },
            source_conversation_id: None,
            requirement_revision: None,
            creation_source: ScheduleCreationSource::Manual,
        }
    }
    /// Storage-only fixtures do not represent current device readiness.
    pub(crate) struct AcceptSubject;
    #[async_trait::async_trait]
    impl
        desk_agent_data_store::schedule::TaskSubjectVerifier<
            crate::config::connection::DatabaseTransaction,
        > for AcceptSubject
    {
        async fn lock_subject(
            &self,
            _: &crate::config::connection::DatabaseTransaction,
            _: &entity::Model,
        ) -> Result<(), ScheduleStoreError> {
            Ok(())
        }
    }

    /// An enabled fresh task on `device`, created as `owner` would create it.
    /// With `source`, the task carries that session's retrieval consent.
    pub(crate) async fn enabled_fresh_task_on(
        db: crate::config::connection::DatabaseConnection,
        device: Option<&str>,
        owner: i32,
        source: Option<&desk_diagnose_core::session::PersistedAgentSession>,
    ) -> (ScheduleStore, entity::Model) {
        let schema = Schema::new(db.get_database_backend());
        db.execute(
            schema
                .entity_table(crate::entity::agent_runtime::Entity)
                .if_not_exists(),
        )
        .await
        .unwrap();
        for mut table in [
            schema.entity_table(desk_agent_data_store::entity::agent_snapshot_input::Entity),
            schema.entity_table(desk_agent_data_store::entity::agent_snapshot_root::Entity),
            schema.entity_table(entity::Entity),
            schema.entity_table(crate::entity::agent_schedule_run::Entity),
            schema.entity_table(crate::entity::agent_task_budget_reservation::Entity),
        ] {
            db.execute(table.if_not_exists()).await.unwrap();
        }
        for mut index in schema
            .create_index_from_entity(entity::Entity)
            .into_iter()
            .chain(schema.create_index_from_entity(crate::entity::agent_schedule_run::Entity))
            .chain(
                schema
                    .create_index_from_entity(crate::entity::agent_task_budget_reservation::Entity),
            )
        {
            db.execute(index.if_not_exists()).await.unwrap();
        }
        let store = ScheduleStore::new(db);
        let mut draft = draft();
        if let Some(device) = device {
            draft.target_device_id = device.into();
        }
        // Tests keep the earlier fixture's limits unless they pinned their own.
        let current = crate::schedule_budget_policy::read(&store.db)
            .await
            .unwrap();
        if current.revision == 0 {
            crate::schedule_budget_policy::update(
                &store.db,
                &desk_agent_protocol::schedule::policy::UpdateScheduleBudgetPolicy {
                    expected_revision: 0,
                    maximum: desk_agent_protocol::schedule::policy::TaskBudget {
                        max_runs_per_utc_day: 24,
                        max_calls_per_run: 10,
                        max_model_tokens_per_run: 10_000,
                        max_runtime_seconds: 300,
                    },
                },
            )
            .await
            .unwrap();
        }
        let task = match source {
            Some(source) => {
                let txn = crate::db::begin_write(&store.db, entity::Entity)
                    .await
                    .unwrap();
                let now = desk_agent_data_store::schedule::authority_now(&txn)
                    .await
                    .unwrap();
                let pending = ScheduleStore::create_task_on(&txn, owner, &draft, now, Some(source))
                    .await
                    .unwrap();
                let task = ScheduleStore::activate_on(&txn, owner, &pending, false)
                    .await
                    .unwrap();
                txn.commit().await.unwrap();
                task
            }
            None => store.create_task(owner, &draft).await.unwrap(),
        };
        (store, task)
    }

    pub(super) async fn store() -> ScheduleStore {
        let db = crate::config::test_support::Database::connect("sqlite::memory:")
            .await
            .unwrap();
        let schema = Schema::new(db.get_database_backend());
        db.execute(
            &schema.entity_table(desk_agent_data_store::entity::agent_snapshot_input::Entity),
        )
        .await
        .unwrap();
        db.execute(
            &schema.entity_table(desk_agent_data_store::entity::agent_snapshot_root::Entity),
        )
        .await
        .unwrap();
        db.execute(&schema.entity_table(crate::entity::agent_runtime::Entity))
            .await
            .unwrap();
        db.execute(&schema.entity_table(crate::entity::agent_schedule_run::Entity))
            .await
            .unwrap();
        db.execute(&schema.entity_table(crate::entity::agent_goal_run::Entity))
            .await
            .unwrap();
        db.execute(&schema.entity_table(crate::entity::agent_decision_resume::Entity))
            .await
            .unwrap();
        db.execute(&schema.entity_table(entity::Entity))
            .await
            .unwrap();
        for index in schema.create_index_from_entity(entity::Entity) {
            db.execute(&index).await.unwrap();
        }
        ScheduleStore::new(db)
    }

    pub(super) async fn retrieval_source(
        store: &ScheduleStore,
        enabled: bool,
    ) -> desk_diagnose_core::session::PersistedAgentSession {
        use crate::entity::agent_session;
        use desk_agent_protocol::{
            AgentScope,
            ai_agent::user_instructions::{AgentDataSettings, UserInstructions},
        };
        use desk_diagnose_core::{
            ai_agent::{data_control::AgentDataSession, history::AgentRetrievalBudget},
            session::{AgentSessionSurface, PersistedAgentSession},
        };
        use sea_orm::ActiveModelTrait;
        store
            .db
            .execute(
                &Schema::new(store.db.get_database_backend())
                    .entity_table(agent_session::Entity)
                    .if_not_exists()
                    .to_owned(),
            )
            .await
            .unwrap();
        let mut session = PersistedAgentSession::new(
            "source",
            "1",
            "device-1",
            1,
            AgentScope {
                granted: vec![],
                expires_at: None,
                policy_name: None,
            },
            "2026-10-23T00:00:00Z",
        );
        session.surface = AgentSessionSurface::AiAgent;
        session.input_revision = 1;
        session.bind_agent_input_targets(&[]).unwrap();
        session.begin_focus_epoch(1, Vec::<String>::new()).unwrap();
        let settings = AgentDataSettings {
            automatic_memory_enabled: enabled,
            model_history_search_enabled: enabled,
            ..Default::default()
        };
        session.agent_data = Some(Box::new(AgentDataSession {
            limits: Box::default(),
            temporary: false,
            source_device_ref: "original-device-public-id".into(),
            source_instance_id: None,
            current_actor_input_seq: 1,
            current_input_recorded_at_unix_ms: jiff::Timestamp::now().as_millisecond() as u64,
            current_input_timezone: "UTC".into(),
            instructions: desk_diagnose_core::ai_agent::settings::freeze_instructions(
                &UserInstructions::default(),
                1,
                100,
            )
            .unwrap(),
            memory_state_generation: 1,
            control_generation: 1,
            current_memories: vec![],
            retrieval_budget: AgentRetrievalBudget::new("original-episode".into()).unwrap(),
            retrieval_task_id: None,
            history_access_scope: desk_diagnose_core::ai_agent::data_access::owner_history_scope(
                "1",
                "source",
                "original-device-public-id",
                1,
                100,
                "original-episode",
                1,
                &settings,
                "UTC",
                false,
            )
            .unwrap(),
            memory_access_scope: desk_diagnose_core::ai_agent::memory_access::owner_memory_scope(
                "1",
                "source",
                "original-device-public-id",
                1,
                100,
                "original-episode",
                1,
                &settings,
                false,
            )
            .unwrap(),
            read_uses: vec![],
        }));
        agent_session::ActiveModel {
            conversation_id: Set(session.conversation_id.clone()),
            actor_id: Set(session.actor_id.clone()),
            device_id: Set(session.device_id.clone()),
            state_json: Set(session.encode_json_for_storage().unwrap()),
            version: Set(session.version),
            lease_token: Set(session.lease_token as i64),
            created_at: Set(desk_agent_data_store::datetime::utc_now()),
            updated_at: Set(desk_agent_data_store::datetime::utc_now()),
            ..Default::default()
        }
        .insert(&store.db)
        .await
        .unwrap();
        session
    }

    #[tokio::test]
    async fn scheduled_retrieval_consent_is_atomic_and_retries_keep_the_original_scope() {
        for enabled in [false, true] {
            let store = store().await;
            let session = retrieval_source(&store, enabled).await;
            exercise_retrieval_consent(store, session, enabled).await;
        }
    }

    async fn exercise_retrieval_consent(
        store: ScheduleStore,
        session: desk_diagnose_core::session::PersistedAgentSession,
        enabled: bool,
    ) {
        use crate::entity::agent_session;
        use desk_diagnose_core::ai_agent::scheduled_retrieval::TaskRetrievalConsent;
        let original = agent_session::Entity::find()
            .one(&store.db)
            .await
            .unwrap()
            .unwrap();
        store.db.execute_unprepared("CREATE TRIGGER reject_task_consent BEFORE INSERT ON agent_schedule BEGIN SELECT RAISE(ABORT, 'injected'); END").await.unwrap();
        let input = draft();
        let txn = store.db.begin().await.unwrap();
        assert!(
            desk_diagnose_core::future::send_phase(|| ScheduleStore::create_task_on(
                &txn,
                1,
                &input,
                1000,
                Some(&session)
            ))
            .await
            .is_err()
        );
        txn.rollback().await.unwrap();
        assert!(
            entity::Entity::find()
                .all(&store.db)
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            agent_session::Entity::find_by_id(original.id)
                .one(&store.db)
                .await
                .unwrap()
                .unwrap(),
            original
        );
        store
            .db
            .execute_unprepared("DROP TRIGGER reject_task_consent")
            .await
            .unwrap();
        let txn = store.db.begin().await.unwrap();
        let task = desk_diagnose_core::future::send_phase(|| {
            ScheduleStore::create_task_on(&txn, 1, &input, 1000, Some(&session))
        })
        .await
        .unwrap();
        txn.commit().await.unwrap();
        let consent =
            TaskRetrievalConsent::decode(task.retrieval_consent_json.as_deref().unwrap()).unwrap();
        assert_eq!(
            consent.source_device_ref.as_deref(),
            Some("original-device-public-id")
        );
        assert_eq!(consent.history_scope.is_some(), enabled);
        assert_eq!(consent.memory_scope.is_some(), enabled);
        assert_eq!(
            consent.source_conversation_id.as_deref(),
            Some(session.conversation_id.as_str())
        );
        assert_eq!(consent.source_input_revision, Some(1));
        assert!(
            consent.captured_at_unix_ms
                >= session
                    .agent_data
                    .as_ref()
                    .unwrap()
                    .current_input_recorded_at_unix_ms
        );
        assert!(consent.captured_at_unix_ms <= jiff::Timestamp::now().as_millisecond() as u64);
        // A retry after the source changed cannot replace the first consent.
        let mut later = session.clone();
        later.input_revision += 1;
        later.agent_data = None;
        agent_session::Entity::update_many()
            .set(agent_session::ActiveModel {
                state_json: Set(later.encode_json_for_storage().unwrap()),
                ..Default::default()
            })
            .filter(agent_session::Column::Id.eq(original.id))
            .exec(&store.db)
            .await
            .unwrap();
        let txn = store.db.begin().await.unwrap();
        let retry = desk_diagnose_core::future::send_phase(|| {
            ScheduleStore::create_task_on(&txn, 1, &input, 2000, Some(&later))
        })
        .await
        .unwrap();
        txn.commit().await.unwrap();
        assert_eq!(retry, task);
        // Only an enabled task can be edited.
        let task = store
            .activate_pending_for_test(1, &task.schedule_id, task.revision)
            .await
            .unwrap();
        let edited = store
            .change_prompt(1, &task.schedule_id, task.revision, "A revised report")
            .await
            .unwrap();
        let mut revised = consent;
        revised.task_revision += 1;
        assert_eq!(
            desk_agent_data_store::schedule::retrieval_consent(&edited).unwrap(),
            Some(revised)
        );
    }

    #[test]
    fn scheduled_retrieval_consent_fits_small_stacks() {
        const STACK: &str = "LAD_TEST_SCHEDULE_CONSENT_STACK_BYTES";
        if let Some(bytes) = std::env::var_os(STACK) {
            let bytes: usize = bytes.to_str().unwrap().parse().unwrap();
            assert!([1024 * 1024, 2 * 1024 * 1024].contains(&bytes));
            actix_web::rt::System::new().block_on(async {
                let mut cases = Vec::new();
                for enabled in [false, true] {
                    let store = store().await;
                    let source = retrieval_source(&store, enabled).await;
                    cases.push((store, source, enabled));
                }
                let (done, ready) = tokio::sync::oneshot::channel();
                let thread = std::thread::Builder::new()
                    .name("schedule-consent-stack".into())
                    .stack_size(bytes)
                    .spawn(move || {
                        actix_web::rt::System::new().block_on(async move {
                            eprintln!("scheduled retrieval consent running on {bytes} byte thread");
                            for (store, source, enabled) in cases {
                                desk_diagnose_core::future::boxed(|| {
                                    exercise_retrieval_consent(store, source, enabled)
                                })
                                .await;
                            }
                            let _ = done.send(());
                        });
                    })
                    .unwrap();
                ready.await.unwrap();
                thread.join().unwrap();
            });
            return;
        }
        for bytes in [1024 * 1024, 2 * 1024 * 1024] {
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "scheduled_retrieval_consent_fits_small_stacks",
                    "--nocapture",
                    "--test-threads=1",
                ])
                .env(STACK, bytes.to_string())
                .env_remove("RUST_MIN_STACK")
                .status()
                .unwrap();
            assert!(
                status.success(),
                "scheduled consent failed on {bytes} bytes: {status}"
            );
        }
    }

    #[tokio::test]
    async fn scheduled_retrieval_consent_rejects_spoofed_sources_without_creating_tasks() {
        let store = store().await;
        let original = retrieval_source(&store, true).await;
        let input = draft();
        for change in ["actor", "device", "version", "surface"] {
            let mut altered = original.clone();
            match change {
                "actor" => altered.actor_id = "2".into(),
                "device" => altered.device_id = "other-device".into(),
                "version" => altered.version += 1,
                _ => altered.surface = desk_diagnose_core::session::AgentSessionSurface::Unknown,
            }
            let txn = store.db.begin().await.unwrap();
            assert!(
                desk_diagnose_core::future::send_phase(|| ScheduleStore::create_task_on(
                    &txn,
                    1,
                    &input,
                    1000,
                    Some(&altered)
                ))
                .await
                .is_err(),
                "{change}"
            );
            txn.rollback().await.unwrap();
        }
        assert!(
            entity::Entity::find()
                .all(&store.db)
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn create_is_idempotent_but_changed_payload_conflicts() {
        let store = store().await;
        let input = draft();
        let first = store.create_pending_task(1, &input, 1000).await.unwrap();
        let second = store.create_pending_task(1, &input, 2000).await.unwrap();
        assert_eq!(first, second);
        assert_eq!(first.status, "pending_review");
        assert!(first.next_run_at.is_none());
        let mut changed = input.clone();
        changed.prompt = "Different requirement".into();
        assert!(matches!(
            store.create_pending_task(1, &changed, 3000).await,
            Err(ScheduleStoreError::Conflict)
        ));
        assert_eq!(store.list(1, 0, 100).await.unwrap().len(), 1);
    }
    #[tokio::test]
    async fn ownership_and_client_keys_are_isolated_and_pagination_is_bounded() {
        let store = store().await;
        let first = store.create_pending_task(1, &draft(), 1000).await.unwrap();
        assert!(matches!(
            store.create_pending_task(2, &draft(), 1000).await,
            Err(ScheduleStoreError::NotFound)
        ));
        assert!(matches!(
            store.read(2, &first.schedule_id).await,
            Err(ScheduleStoreError::NotFound)
        ));
        assert!(store.list(2, 0, 100).await.unwrap().is_empty());
        assert!(store.list(1, first.id, 100).await.unwrap().is_empty());
        assert!(matches!(
            store.list(1, 0, 101).await,
            Err(ScheduleStoreError::Invalid)
        ));
    }
}

mod late_receipts;

mod outcome_review;
pub(crate) use desk_agent_data_store::schedule::outcome_reviewed_at;

mod cancel_actions;
