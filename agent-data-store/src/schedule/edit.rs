//! Versioned task edits and tombstones preserve immutable running snapshots.
use super::{
    ScheduleStoreError, json,
    queue::database_now,
    resume_activation::{ProposalDecider, lock_original_requirement, record_decision_on},
    session::ScheduleHostStores,
    task::read,
};
use crate::entity::{agent_schedule as entity, agent_schedule_run as run};
use desk_agent_protocol::schedule::{
    ScheduleSpec, management::ScheduleManagementRequest as ManagementRequest,
};
use desk_diagnose_core::schedule::{normalize, validate_publication};
use sea_orm::{ColumnTrait, ConnectionTrait, EntityTrait, QueryFilter, Set};

/// Called only while the task's version CAS owns the transaction.
pub async fn stop_pending<C: ConnectionTrait>(
    txn: &C,
    work: &run::Model,
    now: i64,
    request_running_cancel: bool,
) -> Result<bool, ScheduleStoreError> {
    let unstarted = matches!(work.status.as_str(), "queued" | "waiting_device");
    if !unstarted && !request_running_cancel {
        return Ok(false);
    }
    if work.failure_accounted {
        return Ok(false);
    }
    let changed = run::Entity::update_many()
        .set(run::ActiveModel {
            status: Set(if unstarted {
                "cancelled".into()
            } else {
                work.status.clone()
            }),
            cancel_requested_at: Set(Some(now)),
            failure_accounted: Set(unstarted),
            finished_at: Set(if unstarted {
                Some(now)
            } else {
                work.finished_at
            }),
            updated_at: Set(now),
            ..Default::default()
        })
        .filter(run::Column::Id.eq(work.id))
        .filter(run::Column::LeaseEpoch.eq(work.lease_epoch))
        .filter(run::Column::Status.eq(&work.status))
        .exec(txn)
        .await?;
    if changed.rows_affected != 1 {
        return Err(ScheduleStoreError::Conflict);
    }
    Ok(unstarted)
}

/// Change failure policy only between runs. This never clears pauses or
/// changes the recovery epoch, and it cannot revive a completed occurrence.
pub async fn set_failure_threshold_on<C: ConnectionTrait>(
    txn: &C,
    owner: i32,
    id: &str,
    expected: i64,
    threshold: u32,
) -> Result<entity::Model, ScheduleStoreError> {
    let task = entity::Entity::find()
        .filter(entity::Column::OwnerUserId.eq(owner))
        .filter(entity::Column::ScheduleId.eq(id))
        .one(txn)
        .await?
        .ok_or(ScheduleStoreError::NotFound)?;
    if task.revision != expected
        || task.active_run_id.is_some()
        || matches!(
            task.status.as_str(),
            "deleted" | "completed" | "expired" | "pending_review"
        )
    {
        return Err(ScheduleStoreError::Conflict);
    }
    let mut failures: desk_diagnose_core::schedule::lifecycle::FailureState =
        serde_json::from_str(&task.failure_state_json).map_err(|_| ScheduleStoreError::Invalid)?;
    failures
        .set_threshold(threshold)
        .map_err(|_| ScheduleStoreError::Invalid)?;
    let paused = !failures.pause_reasons.is_empty();
    let now = database_now(txn).await?;
    let changed = entity::Entity::update_many()
        .set(entity::ActiveModel {
            failure_state_json: Set(json(&failures)?),
            revision: Set(expected.checked_add(1).ok_or(ScheduleStoreError::Invalid)?),
            next_run_at: Set(if paused { None } else { task.next_run_at }),
            status: Set(
                if paused && matches!(task.status.as_str(), "active" | "triggered" | "paused") {
                    "paused".into()
                } else {
                    task.status
                },
            ),
            updated_at: Set(now),
            ..Default::default()
        })
        .filter(entity::Column::Id.eq(task.id))
        .filter(entity::Column::Revision.eq(expected))
        .exec(txn)
        .await?;
    if changed.rows_affected != 1 {
        return Err(ScheduleStoreError::Conflict);
    }
    let result = entity::Entity::find_by_id(task.id)
        .one(txn)
        .await?
        .ok_or(ScheduleStoreError::NotFound)?;
    Ok(result)
}

pub async fn rename<C: ConnectionTrait>(
    db: &C,
    owner: i32,
    id: &str,
    expected: i64,
    title: &str,
) -> Result<entity::Model, ScheduleStoreError> {
    if title.trim().is_empty() || title.len() > 240 {
        return Err(ScheduleStoreError::Invalid);
    }
    let revision = expected.checked_add(1).ok_or(ScheduleStoreError::Invalid)?;
    let now = database_now(db).await?;
    let changed = entity::Entity::update_many()
        .set(entity::ActiveModel {
            title: Set(title.into()),
            revision: Set(revision),
            updated_at: Set(now),
            ..Default::default()
        })
        .filter(entity::Column::OwnerUserId.eq(owner))
        .filter(entity::Column::ScheduleId.eq(id))
        .filter(entity::Column::Revision.eq(expected))
        .filter(entity::Column::Status.is_not_in(["deleted", "pending_review"]))
        .exec(db)
        .await?;
    if changed.rows_affected != 1 {
        read(db, owner, id).await?;
        return Err(ScheduleStoreError::Conflict);
    }
    read(db, owner, id).await
}

#[allow(clippy::too_many_arguments)]
pub async fn edit_on<C: ConnectionTrait, H: ScheduleHostStores<C>>(
    host: &H,
    txn: &C,
    owner: i32,
    id: &str,
    expected: i64,
    new_spec: Option<&ScheduleSpec>,
    prompt: Option<&str>,
    delete: bool,
) -> Result<entity::Model, ScheduleStoreError> {
    // Checked before anything else, an unchanged prompt included.
    if let Some(prompt) = prompt {
        super::check_prompt(prompt)?;
    }
    let now = database_now(txn).await?;
    let row = entity::Entity::find()
        .filter(entity::Column::OwnerUserId.eq(owner))
        .filter(entity::Column::ScheduleId.eq(id))
        .one(txn)
        .await?
        .ok_or(ScheduleStoreError::NotFound)?;
    if row.revision != expected {
        return Err(ScheduleStoreError::Conflict);
    }
    if row.status == "deleted" {
        if delete {
            return Ok(row);
        }
        return Err(ScheduleStoreError::Conflict);
    }
    if matches!(
        row.status.as_str(),
        "completed" | "expired" | "pending_review"
    ) && !delete
    {
        return Err(ScheduleStoreError::Conflict);
    }
    if prompt == Some(row.prompt.as_str()) {
        return Ok(row);
    }
    // A conversation timer's row is written under its conversation lock,
    // taken before the revision CAS below.
    if row.kind == "conversation_resume"
        && let Some(source) = row.source_conversation_id.as_deref()
    {
        host.lock_conversation(txn, source).await?;
    }
    // Deleting a pending proposal writes the decision to its proposing turn.
    if delete
        && row.status == "pending_review"
        && let Some(conversation) = row.proposal_conversation_id.as_deref()
    {
        host.lock_conversation(txn, conversation).await?;
    }
    if let Some(spec) = new_spec {
        let normalized = normalize(spec).map_err(|_| ScheduleStoreError::Invalid)?;
        if json(&normalized)? == row.spec_json {
            return Ok(row);
        }
    }
    let work = if let Some(run_id) = row.active_run_id.as_deref() {
        run::Entity::find()
            .filter(run::Column::RunId.eq(run_id))
            .one(txn)
            .await?
    } else {
        None
    };
    let unstarted = work
        .as_ref()
        .is_some_and(|w| matches!(w.status.as_str(), "queued" | "waiting_device"));
    if prompt.is_some()
        && row.kind == "conversation_resume"
        && row.active_run_id.is_some()
        && !unstarted
    {
        return Err(ScheduleStoreError::Conflict);
    }
    if row.status == "triggered" && new_spec.is_some() && !unstarted {
        return Err(ScheduleStoreError::Conflict);
    }
    let mut patch = entity::ActiveModel {
        revision: Set(expected.checked_add(1).ok_or(ScheduleStoreError::Invalid)?),
        updated_at: Set(now),
        active_run_id: Set(if unstarted {
            None
        } else {
            row.active_run_id.clone()
        }),
        ..Default::default()
    };
    if delete {
        patch.status = Set("deleted".into());
        patch.next_run_at = Set(None);
    }
    if let Some(prompt) = prompt {
        let prompt_actor = owner.to_string();
        patch.prompt = Set(prompt.into());
        patch.prompt_retention_json = Set(if row.kind == "fresh_task" {
            Some(
                desk_diagnose_core::future::send_phase(|| {
                    host.owner_prompt_retention(txn, &prompt_actor, &row.target_device_id)
                })
                .await?,
            )
        } else {
            None
        });
        let task_revision = row
            .task_revision
            .checked_add(1)
            .ok_or(ScheduleStoreError::Invalid)?;
        patch.task_revision = Set(task_revision);
        if let Some(mut consent) = super::retrieval_consent(&row)? {
            // Editing a requirement keeps its original narrower consent.
            // It cannot pick up scopes enabled after task creation.
            consent.task_revision = task_revision
                .try_into()
                .map_err(|_| ScheduleStoreError::Invalid)?;
            patch.retrieval_consent_json = Set(Some(
                consent.encode().map_err(|_| ScheduleStoreError::Invalid)?,
            ));
        }
    }
    if let Some(spec) = new_spec {
        let normalized = normalize(spec).map_err(|_| ScheduleStoreError::Invalid)?;
        let continuation = row.kind == "conversation_resume";
        // An edit sets a one-time continuation time; it never makes a task
        // recurring, and a fresh task never carries `until`.
        if continuation && !desk_diagnose_core::schedule::one_time_resume(&normalized)
            || !continuation
                && (normalized.until.is_some()
                    || matches!(
                        normalized.rule,
                        desk_agent_protocol::schedule::ScheduleRule::AfterConfirmation { .. }
                    ))
        {
            return Err(ScheduleStoreError::Invalid);
        }
        let published = validate_publication(&normalized, now, continuation);
        // A paused continuation stores its draft and is published again on
        // resume; only a time with a future run is checked against the window.
        if continuation && let Ok(published) = &published {
            host.check_resume_retention(txn, published, now).await?;
        }
        patch.spec_json = Set(json(&normalized)?);
        if matches!(row.status.as_str(), "active" | "triggered") {
            let normalized = published.map_err(|_| ScheduleStoreError::Invalid)?;
            patch.spec_json = Set(json(&normalized)?);
            patch.next_run_at = Set(desk_diagnose_core::schedule::next_after(&normalized, now)
                .map_err(|_| ScheduleStoreError::Invalid)?);
            patch.status = Set("active".into());
            patch.recurrence_cursor_at = Set(Some(now));
        }
    }
    // The owner's edit makes the edited fields the owner's own text; the
    // other fields keep where they came from.
    if prompt.is_some() || new_spec.is_some() {
        let mut sources = super::field_sources::ScheduleFieldSources::of(&row);
        let owner_source = super::field_sources::owner_source(
            host,
            txn,
            &owner.to_string(),
            &row.target_device_id,
        )
        .await?;
        if prompt.is_some() {
            sources.prompt = Some(owner_source.clone());
        }
        if new_spec.is_some() {
            sources.rule = Some(owner_source);
        }
        patch.field_sources_json = Set(Some(sources.encode()?));
    }
    let changed = entity::Entity::update_many()
        .set(patch)
        .filter(entity::Column::Id.eq(row.id))
        .filter(entity::Column::Revision.eq(expected))
        .exec(txn)
        .await?;
    if changed.rows_affected != 1 {
        return Err(ScheduleStoreError::Conflict);
    }
    if prompt.is_some() && row.kind == "conversation_resume" {
        lock_original_requirement(host, txn, owner, &row).await?;
    }
    if let Some(work) = work {
        stop_pending(txn, &work, now, delete).await?;
    }
    let result = entity::Entity::find_by_id(row.id)
        .one(txn)
        .await?
        .ok_or(ScheduleStoreError::NotFound)?;
    if delete && row.status == "pending_review" && result.proposal_conversation_id.is_some() {
        record_decision_on(host, txn, &result, Some(&ProposalDecider::Owner)).await?;
    }
    Ok(result)
}

/// The task an owner request changes beyond cancelling its current run or
/// deleting it; read-only requests and those naming no task have none.
pub fn periodic_fixed_target(request: &ManagementRequest) -> Option<&str> {
    use ManagementRequest as R;
    match request {
        R::DecideRunDirectory { schedule_id, .. }
        | R::RevokeRunDirectory { schedule_id, .. }
        | R::DisposeRunOutcome { schedule_id, .. }
        | R::AcknowledgeRunOutcome { schedule_id, .. }
        | R::ResumeTask { schedule_id, .. }
        | R::RunTaskNow { schedule_id, .. }
        | R::DecideScheduleProposal { schedule_id, .. }
        | R::Rename { schedule_id, .. }
        | R::SetFailureThreshold { schedule_id, .. }
        | R::ChangePrompt { schedule_id, .. }
        | R::ChangeTime { schedule_id, .. }
        | R::Pause { schedule_id, .. } => Some(schedule_id),
        R::ListResumeSources { .. }
        | R::ConvertTime { .. }
        | R::Search { .. }
        | R::List { .. }
        | R::Get { .. }
        | R::CancelTaskRun { .. }
        | R::ListRuns { .. }
        | R::CreateTask { .. }
        | R::Delete { .. } => None,
    }
}

/// A periodic conversation timer is fixed once created: the owner can only
/// cancel its current run or delete it. `task` is the task the request's
/// [`periodic_fixed_target`] names, read before its store function runs.
pub fn periodic_resume_allows(
    task: &entity::Model,
    request: &ManagementRequest,
) -> Result<(), ScheduleStoreError> {
    if periodic_fixed_target(request).is_some() && super::settlement::periodic_spec(task)?.is_some()
    {
        return Err(ScheduleStoreError::PeriodicResumeFixed);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::entity_table::EntityTableExt;
    use crate::schedule::test_host::Recorder;
    use sea_orm::{Database, Schema};

    /// A periodic conversation timer refuses every owner change except
    /// cancelling its current run and deletion; a one-time timer and
    /// read-only requests pass.
    #[tokio::test]
    async fn a_periodic_resume_accepts_only_run_cancellation_and_deletion() {
        use ManagementRequest as R;
        let db = Database::connect("sqlite::memory:").await.unwrap();
        crate::schedule::test_host::continuation_rows(&db, "running", None, false, None).await;
        let mut task = entity::Entity::find().one(&db).await.unwrap().unwrap();
        task.spec_json = serde_json::json!({"schema_version":1,
            "rule":{"kind":"once","at":"2026-12-01T00:00:00Z"}})
        .to_string();
        let id = || "task".to_owned();
        let edits = [
            R::Rename {
                schedule_id: id(),
                expected_revision: 2,
                title: "t".into(),
            },
            R::SetFailureThreshold {
                schedule_id: id(),
                expected_revision: 2,
                failure_threshold: 2,
            },
            R::ChangePrompt {
                schedule_id: id(),
                expected_revision: 2,
                prompt: "p".into(),
            },
            R::ChangeTime {
                schedule_id: id(),
                expected_revision: 2,
                spec: serde_json::from_str(&task.spec_json).unwrap(),
                time_confirmation: None,
            },
            R::Pause {
                schedule_id: id(),
                expected_revision: 2,
            },
            R::ResumeTask {
                schedule_id: id(),
                expected_revision: 2,
            },
        ];
        let kept = [
            R::CancelTaskRun {
                run_id: "run".into(),
            },
            R::Delete {
                schedule_id: id(),
                expected_revision: 2,
            },
            R::Get { schedule_id: id() },
        ];
        for request in edits.iter().chain(&kept) {
            assert!(periodic_resume_allows(&task, request).is_ok());
        }
        task.spec_json = serde_json::json!({"schema_version":1,
            "rule":{"kind":"interval","every_seconds":600,"anchor_at":"2026-12-01T00:00:00Z"},
            "until":{"max_runs":3,"end_at":"2026-12-02T00:00:00Z"}})
        .to_string();
        for request in &edits {
            assert_eq!(periodic_fixed_target(request), Some("task"));
            assert!(matches!(
                periodic_resume_allows(&task, request),
                Err(ScheduleStoreError::PeriodicResumeFixed)
            ));
        }
        for request in &kept {
            assert_eq!(periodic_fixed_target(request), None);
            assert!(periodic_resume_allows(&task, request).is_ok());
        }
    }

    #[tokio::test]
    async fn a_prompt_change_carrying_a_secret_or_credential_is_refused() {
        let db = Database::connect("sqlite::memory:").await.unwrap();
        db.execute(&Schema::new(db.get_database_backend()).entity_table(entity::Entity))
            .await
            .unwrap();
        let host = Recorder::new(desk_diagnose_core::session::PersistedAgentSession::new(
            "source",
            "1",
            "device",
            1,
            desk_agent_protocol::AgentScope {
                granted: vec![],
                expires_at: None,
                policy_name: None,
            },
            "2026-11-13T00:00:00Z",
        ));
        for prompt in [
            "Call the API with <secret:abcdefghijklmnop>",
            "Log in with <secret:in1>",
            "Use password=hunter2 to log in",
        ] {
            assert!(matches!(
                edit_on(&host, &db, 1, "task", 1, None, Some(prompt), false).await,
                Err(ScheduleStoreError::CredentialInPrompt)
            ));
        }
        assert!(matches!(
            edit_on(
                &host,
                &db,
                1,
                "task",
                1,
                None,
                Some("Write a report"),
                false
            )
            .await,
            Err(ScheduleStoreError::NotFound)
        ));
        assert!(host.calls().is_empty());
    }
}
