//! Background commands whose host reconnected or restarted, and resident
//! `run_in_background` commands. A dispatch connection that is gone cannot
//! answer, so the device's current connection — the same device, routed by its
//! client id — answers for it, and a final answer settles the task instead of
//! leaving it running forever. A resident command is also asked on its
//! dispatch connection: its first `Reserved` or `Running` report ends its
//! dispatch deadline, a terminal frame lost on a connection that stayed up is
//! recovered, and a deadline that passes without run evidence makes it
//! unknown.

use super::*;
use crate::agent_exec_store::SignalAgentExecStore;
use crate::entity::agent_exec_task;

/// How often unsettled tasks are checked against their device's current host.
const RECONCILE_INTERVAL: Duration = Duration::from_secs(15);
/// Tasks checked per pass, in id order from the cursor.
const RECONCILE_BATCH: u64 = 64;

/// The device's current host connection.
async fn current_host(
    connections: &SharedConnectionMap,
    task: &agent_exec_task::Model,
) -> Option<ConnectionState> {
    connections
        .read()
        .await
        .current_oss_server(&task.target_device_id)
        .filter(|state| !state.lifecycle.is_retired())
        .cloned()
}

/// Record a final answer of `host` for `task`: from its dispatch connection,
/// or from the device's current connection after a reconnect.
async fn settle_from(
    store: &SignalAgentExecStore,
    host: &ConnectionState,
    task: &agent_exec_task::Model,
    mut disposition: EdgeExecDisposition,
) -> Result<Option<agent_exec_task::Model>, AgentError> {
    store
        .admit_file_changes(&task.execution_generation, &mut disposition)
        .await;
    let settled = if host.model.connection_id == task.target_connection_id {
        store
            .finalize(
                &host.model.connection_id,
                &task.execution_generation,
                &disposition,
            )
            .await?
    } else {
        store
            .finalize_from_reconnected_host(
                &task.target_device_id,
                &host.model.connection_id,
                &task.execution_generation,
                &disposition,
            )
            .await?
    };
    Ok(settled.filter(|row| row.status == crate::agent_exec_store::STATUS_DONE))
}

/// Whether a host without a record of `task` on a new connection proves it is
/// gone. A background command still within its dispatch deadline may not
/// have reached any ledger yet, so only its deadline can make it unknown.
fn unknown_is_final(task: &agent_exec_task::Model, connection_changed: bool) -> bool {
    connection_changed
        && !(crate::agent_exec_store::run_mode(task).is_background() && task.deadline.is_some())
}

/// Ask the device's current host about a task dispatched over a connection
/// that is gone, and record the answer when it is final. Returns the task when
/// it settled.
pub(super) async fn settle_on_reconnected_host(
    db: &DatabaseConnection,
    connections: &SharedConnectionMap,
    pending: &SignalAgentExecPending,
    task: &agent_exec_task::Model,
) -> Result<Option<agent_exec_task::Model>, AgentError> {
    let Some(host) = current_host(connections, task)
        .await
        .filter(|host| host.model.connection_id != task.target_connection_id)
    else {
        return Ok(None);
    };
    let Some(reply) = query_state_on(pending, &host, &task.execution_generation).await? else {
        return Ok(None);
    };
    let Some(disposition) =
        EdgeExecDisposition::settle_from_host_reply(&reply, unknown_is_final(task, true))
    else {
        return Ok(None);
    };
    settle_from(
        &SignalAgentExecStore::new(db.clone()),
        &host,
        task,
        disposition,
    )
    .await
}

/// Reconcile one resident background command with its device's current host.
/// Returns whether it settled.
pub(crate) async fn reconcile_background(
    db: &DatabaseConnection,
    connections: &SharedConnectionMap,
    pending: &SignalAgentExecPending,
    task: &agent_exec_task::Model,
) -> Result<bool, AgentError> {
    let store = SignalAgentExecStore::new(db.clone());
    if let Some(host) = current_host(connections, task).await
        && let Some(reply) = query_state_on(pending, &host, &task.execution_generation).await?
    {
        if matches!(reply.state, ExecState::Reserved | ExecState::Running) {
            store
                .confirm_background_running(&task.execution_generation)
                .await?;
            return Ok(false);
        }
        let changed = host.model.connection_id != task.target_connection_id;
        if let Some(disposition) =
            EdgeExecDisposition::settle_from_host_reply(&reply, unknown_is_final(task, changed))
            && settle_from(&store, &host, task, disposition)
                .await?
                .is_some()
        {
            return Ok(true);
        }
    }
    let now = desk_agent_data_store::datetime::utc_now();
    if task.deadline.is_some_and(|deadline| deadline <= now) {
        return store
            .expire_unconfirmed_background(&task.execution_generation, now)
            .await;
    }
    Ok(false)
}

/// One pass over up to one batch of unsettled tasks after `after`. Returns
/// the cursor for the next pass (`0` starts over) and how many settled. A
/// task whose host cannot be reached now is left for a later pass.
pub(super) async fn reconcile_once(
    db: &DatabaseConnection,
    connections: &SharedConnectionMap,
    pending: &SignalAgentExecPending,
    after: i64,
) -> Result<(i64, usize), AgentError> {
    let tasks = SignalAgentExecStore::new(db.clone())
        .unsettled(after, RECONCILE_BATCH)
        .await?;
    let next = if tasks.len() as u64 == RECONCILE_BATCH {
        tasks.last().map_or(0, |task| task.id)
    } else {
        0
    };
    let mut settled = 0;
    for task in &tasks {
        let result = if crate::agent_exec_store::run_mode(task).is_background() {
            reconcile_background(db, connections, pending, task).await
        } else {
            settle_on_reconnected_host(db, connections, pending, task)
                .await
                .map(|row| row.is_some())
        };
        match result {
            Ok(true) => settled += 1,
            Ok(false) => {}
            Err(error) => log::debug!(
                "[agent-exec] host did not answer for {}: {}",
                task.execution_generation,
                error.message
            ),
        }
    }
    Ok((next, settled))
}

/// Settle background commands left by a host that reconnected, restarted or
/// was reinstalled, including after this signal itself restarted, and keep
/// resident background commands in step with their device.
pub async fn run_reconnected_host_reconciler(
    db: DatabaseConnection,
    connections: actix_web::web::Data<SharedConnectionMap>,
) {
    let pending = global_agent_exec_pending();
    let mut cursor = 0;
    loop {
        tokio::time::sleep(RECONCILE_INTERVAL).await;
        match reconcile_once(&db, &connections, &pending, cursor).await {
            Ok((next, settled)) => {
                cursor = next;
                if settled > 0 {
                    log::info!("[agent-exec] reconciled {settled} background command(s)");
                }
            }
            Err(error) => {
                cursor = 0;
                log::warn!(
                    "[agent-exec] background command reconciliation failed: {}",
                    error.message
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use desk_agent_protocol::exec_lifecycle::ExecState;

    async fn fixture() -> (
        DatabaseConnection,
        crate::agent_exec_store::SignalAgentExecStore,
    ) {
        let db = crate::config::test_support::Database::connect("sqlite::memory:")
            .await
            .unwrap();
        crate::db::initialize_schema(&db).await.unwrap();
        let store = crate::agent_exec_store::SignalAgentExecStore::new(db.clone());
        store
            .create(
                "exec-1",
                "generation-1",
                "conversation-1",
                "call-1",
                "host-old",
                "device-1",
                desk_agent_data_store::datetime::utc_now()
                    + desk_agent_data_store::datetime::database_interval(
                        jiff::SignedDuration::from_mins(5),
                    ),
            )
            .await
            .unwrap();
        (db, store)
    }

    async fn host(connections: &SharedConnectionMap, connection_id: &str, device: &str) {
        let state =
            crate::command_policy::tests::owner_host(connection_id, device, &["bash"], None).await;
        connections
            .write()
            .await
            .insert(connection_id.into(), state);
    }

    /// Answer the next state query of `generation` as `connection_id`.
    fn answer(pending: Arc<SignalAgentExecPending>, connection_id: &'static str, state: ExecState) {
        actix_web::rt::spawn(async move {
            for _ in 0..200 {
                let reply = ExecStateReplyPayload {
                    execution_generation: "generation-1".into(),
                    state,
                    containment_identity: None,
                    running_ms: None,
                    detail: None,
                    result_json: None,
                    output_tail: None,
                };
                if pending.answer_pending(connection_id, reply) {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        });
    }

    /// A host that reconnected after a restart has no record of the command:
    /// the task settles as an unknown outcome, never success or failure, once.
    #[actix_web::test]
    async fn a_reconnected_host_settles_a_lost_command_once() {
        let (db, store) = fixture().await;
        let connections = SharedConnectionMap::new_oss();
        host(&connections, "host-new", "device-1").await;
        let pending = Arc::new(SignalAgentExecPending::new());
        answer(pending.clone(), "host-new", ExecState::Unknown);

        assert_eq!(
            reconcile_once(&db, &connections, &pending, 0)
                .await
                .unwrap(),
            (0, 1)
        );
        let task = store.find("exec-1", "generation-1").await.unwrap().unwrap();
        assert_eq!(task.status, crate::agent_exec_store::STATUS_DONE);
        let result = task.result_text.unwrap();
        assert!(
            result.contains(EdgeExecDisposition::OUTCOME_UNAVAILABLE_MESSAGE),
            "{result}"
        );
        // Nothing is left to settle; a late real result cannot overwrite it.
        assert_eq!(
            reconcile_once(&db, &connections, &pending, 0)
                .await
                .unwrap(),
            (0, 0)
        );
        let late = EdgeExecDisposition::Executed {
            outcome: AgentOutcome::Err(AgentError {
                kind: AgentErrorKind::Internal,
                message: "late".into(),
                retryable: false,
                safe_for_model: true,
                error_code: None,
            }),
        };
        store
            .finalize("host-old", "generation-1", &late)
            .await
            .unwrap();
        let task = store.find("exec-1", "generation-1").await.unwrap().unwrap();
        assert!(
            task.result_text
                .unwrap()
                .contains(EdgeExecDisposition::OUTCOME_UNAVAILABLE_MESSAGE)
        );
    }

    /// The dispatch connection itself, another device's host and a command
    /// still running never settle a task here.
    #[actix_web::test]
    async fn only_a_reconnected_host_of_the_same_device_with_a_final_answer_settles() {
        let (db, store) = fixture().await;
        let connections = SharedConnectionMap::new_oss();
        let pending = Arc::new(SignalAgentExecPending::new());
        host(&connections, "host-old", "device-1").await;
        assert_eq!(
            reconcile_once(&db, &connections, &pending, 0)
                .await
                .unwrap(),
            (0, 0)
        );

        let connections = SharedConnectionMap::new_oss();
        host(&connections, "host-other", "device-2").await;
        assert_eq!(
            reconcile_once(&db, &connections, &pending, 0)
                .await
                .unwrap(),
            (0, 0)
        );

        let connections = SharedConnectionMap::new_oss();
        host(&connections, "host-new", "device-1").await;
        answer(pending.clone(), "host-new", ExecState::Running);
        assert_eq!(
            reconcile_once(&db, &connections, &pending, 0)
                .await
                .unwrap(),
            (0, 0)
        );
        let task = store.find("exec-1", "generation-1").await.unwrap().unwrap();
        assert_eq!(task.status, crate::agent_exec_store::STATUS_DISPATCHING);
    }

    fn reply(generation: &str, state: ExecState, result: Option<&str>) -> ExecStateReplyPayload {
        ExecStateReplyPayload {
            execution_generation: generation.into(),
            state,
            containment_identity: None,
            running_ms: None,
            detail: None,
            result_json: result.map(|stdout| {
                serde_json::to_string(&AgentOutcome::Ok(
                    desk_agent_protocol::OperationOutput::Exec(desk_agent_protocol::ExecOutput {
                        started: true,
                        termination_signal: None,
                        failure: None,
                        diagnostics: vec![],
                        exit_code: Some(0),
                        duration_ms: 1,
                        redactions: vec![],
                        streams: desk_agent_protocol::ExecOutputStreams::Split {
                            stdout: stdout.into(),
                            stderr: String::new(),
                            stdout_truncated: false,
                            stderr_truncated: false,
                            stdout_total_bytes: stdout.len() as u64,
                            stderr_total_bytes: 0,
                        },
                        file_changes: None,
                    }),
                ))
                .unwrap()
            }),
            output_tail: None,
        }
    }

    /// Answer every state query of `connection_id` with `answer(generation)`
    /// until the returned handle is dropped.
    fn responder(
        pending: Arc<SignalAgentExecPending>,
        connection_id: &'static str,
        generations: Vec<String>,
        answer: fn(&str) -> Option<ExecStateReplyPayload>,
    ) -> tokio::task::JoinHandle<()> {
        actix_web::rt::spawn(async move {
            loop {
                for generation in &generations {
                    if let Some(reply) = answer(generation) {
                        pending.answer_pending(connection_id, reply);
                    }
                }
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        })
    }

    async fn task(
        store: &crate::agent_exec_store::SignalAgentExecStore,
        db: &DatabaseConnection,
        generation: &str,
        connection_id: &str,
        background: bool,
        deadline: sea_orm::prelude::DateTimeUtc,
    ) -> agent_exec_task::Model {
        use sea_orm::{ActiveModelTrait, Set};
        let row = store
            .create(
                &format!("exec-{generation}"),
                generation,
                "conversation-1",
                "call-1",
                connection_id,
                "device-1",
                deadline,
            )
            .await
            .unwrap();
        store.mark_running(generation).await.unwrap();
        let mut active: agent_exec_task::ActiveModel = row.into();
        active.status = Set(crate::agent_exec_store::STATUS_RUNNING.into());
        if background {
            active.run_mode = Set(crate::agent_exec_store::RUN_MODE_BACKGROUND.into());
        }
        active.update(db).await.unwrap()
    }

    fn minutes(minutes: i64) -> sea_orm::prelude::DateTimeUtc {
        desk_agent_data_store::datetime::utc_now()
            + desk_agent_data_store::datetime::database_interval(jiff::SignedDuration::from_mins(
                minutes,
            ))
    }

    /// Resident tasks that keep running cannot starve a task after them: the
    /// pass continues from its cursor, so the 65th task's lost terminal result
    /// is recorded on the next pass and the cursor wraps around.
    #[actix_web::test]
    async fn a_task_behind_a_full_batch_of_running_tasks_is_reached() {
        use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
        let (db, store) = fixture().await;
        let connections = SharedConnectionMap::new_oss();
        host(&connections, "host-new", "device-1").await;
        let pending = Arc::new(SignalAgentExecPending::new());
        // The first batch is the fixture's running task and 63 of another
        // device that is offline; neither settles.
        for index in 2..=64 {
            task(
                &store,
                &db,
                &format!("generation-{index}"),
                "host-old",
                false,
                minutes(5),
            )
            .await;
            crate::entity::agent_exec_task::Entity::update_many()
                .col_expr(
                    agent_exec_task::Column::TargetDeviceId,
                    sea_orm::sea_query::Expr::value("device-2"),
                )
                .filter(
                    agent_exec_task::Column::ExecutionGeneration.eq(format!("generation-{index}")),
                )
                .exec(&db)
                .await
                .unwrap();
        }
        task(&store, &db, "generation-65", "host-old", false, minutes(5)).await;
        let generations = vec!["generation-1".to_string(), "generation-65".to_string()];
        let _answers = responder(pending.clone(), "host-new", generations, |generation| {
            Some(if generation == "generation-65" {
                reply(
                    generation,
                    ExecState::Terminal,
                    Some("finished while offline"),
                )
            } else {
                reply(generation, ExecState::Running, None)
            })
        });
        let (next, settled) = reconcile_once(&db, &connections, &pending, 0)
            .await
            .unwrap();
        assert_eq!(settled, 0);
        assert_ne!(next, 0);
        assert_eq!(
            reconcile_once(&db, &connections, &pending, next)
                .await
                .unwrap(),
            (0, 1)
        );
        let finished = store
            .find("exec-generation-65", "generation-65")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(finished.status, crate::agent_exec_store::STATUS_DONE);
        assert!(
            finished
                .result_text
                .unwrap()
                .contains("finished while offline")
        );
    }

    /// A resident task on its unchanged dispatch connection: a `Running`
    /// answer ends its dispatch deadline, a lost terminal result is recovered,
    /// a finished one whose result is gone settles once as unavailable, and
    /// a missing record within the deadline settles nothing.
    #[actix_web::test]
    async fn a_resident_task_is_reconciled_on_its_own_connection() {
        let (db, store) = fixture().await;
        let connections = SharedConnectionMap::new_oss();
        host(&connections, "host-old", "device-1").await;
        let pending = Arc::new(SignalAgentExecPending::new());
        for generation in ["running", "lost", "aged", "unrecorded"] {
            task(&store, &db, generation, "host-old", true, minutes(5)).await;
        }
        let _answers = responder(
            pending.clone(),
            "host-old",
            ["running", "lost", "aged", "unrecorded"]
                .map(str::to_owned)
                .to_vec(),
            |generation| {
                Some(match generation {
                    "running" => reply(generation, ExecState::Running, None),
                    "lost" => reply(generation, ExecState::Terminal, Some("lost frame")),
                    "aged" => reply(generation, ExecState::Terminal, None),
                    _ => reply(generation, ExecState::Unknown, None),
                })
            },
        );
        assert_eq!(
            reconcile_once(&db, &connections, &pending, 0)
                .await
                .unwrap(),
            (0, 2)
        );
        let find = |generation: &'static str| {
            let store = store.clone();
            async move {
                store
                    .find(&format!("exec-{generation}"), generation)
                    .await
                    .unwrap()
                    .unwrap()
            }
        };
        let running = find("running").await;
        assert_eq!(running.status, crate::agent_exec_store::STATUS_RUNNING);
        assert_eq!(running.deadline, None);
        let lost = find("lost").await;
        assert_eq!(lost.status, crate::agent_exec_store::STATUS_DONE);
        assert!(lost.result_text.unwrap().contains("lost frame"));
        let aged = find("aged").await;
        assert_eq!(aged.status, crate::agent_exec_store::STATUS_DONE);
        assert!(
            aged.result_text
                .unwrap()
                .contains(EdgeExecDisposition::OUTCOME_UNAVAILABLE_MESSAGE)
        );
        let unrecorded = find("unrecorded").await;
        assert_eq!(unrecorded.status, crate::agent_exec_store::STATUS_RUNNING);
        assert!(unrecorded.deadline.is_some());
    }

    /// A resident task without run evidence becomes unknown once its dispatch
    /// deadline passes, also while its device is offline; a later `Running`
    /// does not revive it, and its real terminal result still settles it.
    #[actix_web::test]
    async fn an_expired_dispatch_deadline_makes_a_resident_task_unknown_once() {
        let (db, store) = fixture().await;
        let pending = Arc::new(SignalAgentExecPending::new());
        task(&store, &db, "expired", "host-old", true, minutes(-1)).await;
        task(&store, &db, "pending", "host-old", true, minutes(5)).await;
        let offline = SharedConnectionMap::new_oss();
        assert_eq!(
            reconcile_once(&db, &offline, &pending, 0).await.unwrap(),
            (0, 1)
        );
        let expired = store
            .find("exec-expired", "expired")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(expired.status, crate::agent_exec_store::STATUS_UNKNOWN);
        assert_eq!(
            store
                .find("exec-pending", "pending")
                .await
                .unwrap()
                .unwrap()
                .status,
            crate::agent_exec_store::STATUS_RUNNING
        );

        let connections = SharedConnectionMap::new_oss();
        host(&connections, "host-new", "device-1").await;
        let running = responder(
            pending.clone(),
            "host-new",
            vec!["expired".into(), "pending".into()],
            |generation| Some(reply(generation, ExecState::Running, None)),
        );
        reconcile_once(&db, &connections, &pending, 0)
            .await
            .unwrap();
        running.abort();
        let still = store
            .find("exec-expired", "expired")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(still.status, crate::agent_exec_store::STATUS_UNKNOWN);
        assert!(still.deadline.is_some());

        let _finished = responder(
            pending.clone(),
            "host-new",
            vec!["expired".into(), "pending".into()],
            |generation| {
                Some(if generation == "expired" {
                    reply(generation, ExecState::Terminal, Some("late exit"))
                } else {
                    reply(generation, ExecState::Running, None)
                })
            },
        );
        reconcile_once(&db, &connections, &pending, 0)
            .await
            .unwrap();
        let settled = store
            .find("exec-expired", "expired")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(settled.status, crate::agent_exec_store::STATUS_DONE);
        assert!(settled.result_text.unwrap().contains("late exit"));
    }
}
