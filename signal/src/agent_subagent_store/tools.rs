//! Subagent tools of the main agent and of its subagents. Each call commits
//! its change, its labelled result and the held session together; a replay of
//! the same call in the same turn returns the committed result.

use super::*;
use crate::config::connection::DatabaseTransaction;
use desk_agent_data_store::subagent_store::{self, SubAgentChange, TaskChange, TaskScope};
use desk_agent_protocol::{AgentError, data_lineage::DataEnvelope};
use desk_diagnose_core::{
    chat::{ChatMessage, ChatRole, ToolCall},
    future::boxed,
    model_observability::tool::ToolObservation,
    native_ids::{self, Kind},
    subagent::{
        SubAgentIdentity, SubAgentTaskResult, SubAgentTaskState,
        mailbox::MailboxDirection,
        seam::ToolReceipt,
        tools::{DeviceSelection, Operation},
        wait::{SubAgentWait, WaitTarget},
    },
};
use sea_orm::{ActiveModelTrait, Set};

/// Storage errors with this prefix carry text the model may read.
pub(super) const MODEL_ERROR_PREFIX: &str = "subagent_tool: ";

/// The model-safe text of a tool error, if any.
pub(crate) fn model_error(error: &DbErr) -> Option<&str> {
    match error {
        DbErr::Custom(message) => message.strip_prefix(MODEL_ERROR_PREFIX),
        _ => None,
    }
}

fn model_invalid(message: &'static str) -> DbErr {
    DbErr::Custom(format!("{MODEL_ERROR_PREFIX}{message}"))
}

/// Ids derived from the issuing call, stable for its replay.
fn call_ids(session: &PersistedAgentSession, call: &ToolCall) -> Result<(String, String), DbErr> {
    let turn = session.current_turn_id.as_deref().ok_or_else(invalid)?;
    let origin = format!("call:{}:{turn}:{}", session.conversation_id, call.id);
    Ok((
        origin.clone(),
        native_ids::stable(Kind::SubAgent, &(&session.conversation_id, turn, &call.id)),
    ))
}

fn summary_json(
    session: &PersistedAgentSession,
    row: &desk_agent_data_store::entity::agent_subagent::Model,
    unfinished: u64,
) -> Result<serde_json::Value, DbErr> {
    let devices = subagent_store::devices(row)
        .map_err(store_error)?
        .map(|ids| {
            ids.into_iter()
                .map(|id| {
                    session
                        .ui_references
                        .device_alias(&id)
                        .map(str::to_owned)
                        .unwrap_or(id)
                })
                .collect::<Vec<_>>()
        });
    Ok(serde_json::json!({
        "subagent_id": row.subagent_id,
        "name": row.name,
        "instructions": row.instructions,
        "devices": devices.map_or_else(
            || serde_json::json!("all of this conversation's devices"),
            |devices| serde_json::json!(devices),
        ),
        "version": row.version,
        "unfinished_tasks": unfinished,
    }))
}

fn task_json(
    row: &desk_agent_data_store::entity::agent_subagent_task::Model,
) -> Result<serde_json::Value, DbErr> {
    serde_json::to_value(subagent_store::task_view(row).map_err(store_error)?)
        .map_err(|_| invalid())
}

/// The read selection the main conversation's current source carries, which
/// the subagent may read for the entries it sends.
async fn source_read_context_on(
    txn: &DatabaseTransaction,
    root: &PersistedAgentSession,
) -> Result<Option<desk_diagnose_core::input_read_context::ReadContextSelection>, DbErr> {
    let Some(group_id) = &root.delegation_group_id else {
        return Ok(None);
    };
    let row = group_row::Entity::find()
        .filter(group_row::Column::GroupId.eq(group_id))
        .filter(group_row::Column::RootConversationId.eq(&root.conversation_id))
        .one(txn)
        .await?
        .ok_or_else(invalid)?;
    let creation = decode_creation(&row)?;
    if creation.is_pending_safety_review() {
        return Err(invalid());
    }
    Ok(creation.child_read_context())
}

/// The issuing model message's label for this call.
fn caller_label(session: &PersistedAgentSession, call: &ToolCall) -> Result<DataEnvelope, DbErr> {
    desk_diagnose_core::model_controls::caller(session, call)
        .ok()
        .and_then(|message| message.data_envelope.clone())
        .ok_or_else(invalid)
}

/// The committed result of this call in the current turn, if any. Only the
/// result that follows the call's own message counts, so a later turn that
/// reuses a provider call id is not given an older result.
fn committed_receipt(
    session: &PersistedAgentSession,
    call: &ToolCall,
) -> Result<Option<ToolReceipt>, DbErr> {
    let Some(caller) = session.conversation.iter().position(|message| {
        message.role == ChatRole::Assistant
            && message.turn_id == session.current_turn_id
            && message
                .tool_calls
                .iter()
                .any(|reference| reference.id == call.id)
    }) else {
        return Ok(None);
    };
    let Some(result) = session.conversation[caller + 1..].iter().find(|message| {
        message.role == ChatRole::Tool && message.tool_call_id.as_deref() == Some(call.id.as_str())
    }) else {
        return Ok(None);
    };
    if result
        .data_envelope
        .as_ref()
        .is_none_or(|label| label.provenance.source_tool_name != call.name)
    {
        return Err(invalid());
    }
    Ok(Some(ToolReceipt {
        payload: serde_json::from_str(&result.text).map_err(|_| invalid())?,
        result_message_id: result.message_id.clone(),
    }))
}

impl SubAgentStore {
    async fn begin_tool(
        &self,
        _held: &PersistedAgentSession,
    ) -> Result<DatabaseTransaction, DbErr> {
        desk_diagnose_core::future::boxed(|| async {
            crate::db::begin_write(&self.db, session_row::Entity).await
        })
        .await
    }

    pub async fn fork_skills(
        &self,
        held: &mut PersistedAgentSession,
        call: Option<&ToolCall>,
        result_id: &str,
    ) -> Result<bool, DbErr> {
        let txn = self.begin_tool(held).await?;
        let label = match call {
            Some(call) => caller_label(held, call)?,
            None => held
                .authorization_requirement()
                .and_then(|m| m.data_envelope.clone())
                .ok_or_else(invalid)?,
        };
        let now = desk_agent_data_store::datetime::utc_now();
        let limits = crate::subagent_policy::read(&txn)
            .await
            .map_err(|_| invalid())?
            .limits;
        let read_context = source_read_context_on(&txn, held).await?;
        let mut next = Box::new(held.clone());
        let Some(children) = boxed(|| {
            subagent_store::skill_fork::dispatch_on(
                &txn,
                &mut next,
                subagent_store::skill_fork::Dispatch {
                    label: &label,
                    limits,
                    read_context,
                    now_ms: now.timestamp_millis(),
                    call_id: call.map(|c| c.id.as_str()),
                    result_id,
                },
            )
        })
        .await
        .map_err(store_error)?
        else {
            return Ok(false);
        };
        let targets = held.admitted_agent_request_targets().unwrap_or_default();
        for (row, skills) in children {
            boxed(|| insert_child_session_on(&txn, held, &row, targets, Some(skills), now)).await?;
        }
        next.version = boxed(|| session::write_child_session_on(&txn, &next, now)).await?;
        boxed(|| async { txn.commit().await }).await?;
        *held = *next;
        Ok(true)
    }

    pub async fn execute_tool(
        &self,
        held: &mut PersistedAgentSession,
        call: &ToolCall,
        operation: Operation,
        result_message_id: &str,
        observation: &ToolObservation,
    ) -> Result<ToolReceipt, DbErr> {
        use desk_diagnose_core::model_observability::{Stage, StageOutcome};
        if desk_diagnose_core::subagent::tools::parse_observed(held, call, observation)
            .map_err(|_| invalid())?
            != operation
            || !desk_diagnose_core::subagent::valid_id(result_message_id)
        {
            return Err(invalid());
        }
        let txn = self.begin_tool(held).await?;
        if let Some(receipt) = committed_receipt(held, call)? {
            desk_diagnose_core::future::boxed(|| async { txn.commit().await }).await?;
            return Ok(receipt);
        }
        let now = desk_agent_data_store::datetime::utc_now();
        let label = caller_label(held, call)?;
        let mut next = held.clone();
        let mut receipt = None;
        let mut wait_ends =
            desk_diagnose_core::model_observability::permission::PendingWaitEnds::default();
        let payload = desk_diagnose_core::future::boxed(|| {
            run_operation(
                &txn,
                &mut next,
                call,
                operation,
                result_message_id,
                &label,
                now,
                &mut receipt,
                &mut wait_ends,
            )
        })
        .await?;
        observation.stage(Stage::Preflight, StageOutcome::Passed);
        let message = match receipt {
            Some(message) => message,
            None => {
                let text = payload.to_string();
                let mut message = ChatMessage::tool_result(result_message_id, &call.id, &text);
                message.tool_ok = Some(true);
                if call.name == desk_agent_protocol::tool_names::SUBAGENT_WAIT {
                    message.tool_status =
                        Some(desk_agent_protocol::agent_event::ToolStatus::Unavailable);
                }
                message.set_label(Some(
                    desk_diagnose_core::subagent::projection::envelope(
                        result_message_id,
                        &text,
                        &call.name,
                        std::slice::from_ref(&label),
                    )
                    .map_err(|_| invalid())?,
                ));
                message
            }
        };
        let payload: serde_json::Value =
            serde_json::from_str(&message.text).map_err(|_| invalid())?;
        if next
            .conversation
            .iter()
            .any(|existing| existing.message_id == result_message_id)
        {
            return Err(invalid());
        }
        next.conversation.push(message);
        let version = desk_diagnose_core::future::boxed(|| async {
            session::write_child_session_on(&txn, &next, now).await
        })
        .await?;
        if let Some(identity) = next.agent_role.subagent() {
            desk_agent_data_store::agent_view_clock::bump_on(&txn, &identity.root_conversation_id)
                .await?;
        }
        desk_diagnose_core::future::boxed(|| async { txn.commit().await }).await?;
        if !wait_ends.is_empty() {
            wait_ends.submit(
                now.timestamp_millis(),
                crate::model_metrics::runtime::submit,
            );
        }
        next.version = version;
        *held = next;
        Ok(ToolReceipt {
            payload,
            result_message_id: result_message_id.into(),
        })
    }
}

/// The main conversation a tool acts for: the session itself, or a
/// subagent's main conversation.
fn root_id(session: &PersistedAgentSession) -> &str {
    session
        .agent_role
        .subagent()
        .map_or(session.conversation_id.as_str(), |identity| {
            identity.root_conversation_id.as_str()
        })
}

#[allow(clippy::too_many_arguments)]
async fn run_operation(
    txn: &DatabaseTransaction,
    session: &mut PersistedAgentSession,
    call: &ToolCall,
    operation: Operation,
    result_message_id: &str,
    label: &DataEnvelope,
    now: sea_orm::prelude::DateTimeUtc,
    receipt: &mut Option<ChatMessage>,
    wait_ends: &mut desk_diagnose_core::model_observability::permission::PendingWaitEnds,
) -> Result<serde_json::Value, DbErr> {
    let now_ms = now.timestamp_millis();
    let root = root_id(session).to_owned();
    let actor = session.actor_id.clone();
    let (origin, derived_id) = call_ids(session, call)?;
    Ok(match operation {
        Operation::Create(request) => boxed(|| async move {
            if let Some(group_id) = &session.delegation_group_id {
                let row = group_row::Entity::find()
                    .filter(group_row::Column::GroupId.eq(group_id))
                    .filter(group_row::Column::RootConversationId.eq(&root))
                    .one(txn)
                    .await?
                    .ok_or_else(invalid)?;
                if decode_creation(&row)?.is_pending_safety_review() {
                    return Err(invalid());
                }
            }
            let main_targets = session
                .admitted_agent_request_targets()
                .map(<[_]>::to_vec)
                .unwrap_or_default();
            let devices = match &request.devices {
                DeviceSelection::FollowMain => None,
                DeviceSelection::Subset(refs) => Some(
                    subagent_store::resolve_device_refs(refs, &main_targets)
                        .map_err(store_error)?,
                ),
            };
            let limits = crate::subagent_policy::read(txn)
                .await
                .map_err(|_| invalid())?
                .limits;
            let child_id = native_ids::stable(Kind::ChildConversation, &derived_id);
            let (row, created) = subagent_store::create_on(
                txn,
                subagent_store::NewSubAgent {
                    subagent_id: &derived_id,
                    child_conversation_id: &child_id,
                    root_conversation_id: &root,
                    actor_id: &actor,
                    device_id: &session.device_id,
                    origin_key: &origin,
                    name: &request.name,
                    instructions: &request.instructions,
                    devices: devices.as_deref(),
                    creation_label: label,
                    limits,
                    now_ms,
                },
            )
            .await
            .map_err(store_error)?;
            if created {
                insert_child_session_on(txn, session, &row, &main_targets, None,now).await?;
            }
            summary_json(session, &row, 0)
        })
        .await?,
        Operation::Update(request) => boxed(|| async move {
            let row = subagent_store::find_persistent_on(txn, &root, &actor, &request.subagent_id)
                .await
                .map_err(store_error)?;
            let main_targets = session
                .admitted_agent_request_targets()
                .map(<[_]>::to_vec)
                .unwrap_or_default();
            let devices = match &request.devices {
                None => None,
                Some(DeviceSelection::FollowMain) => Some(None),
                Some(DeviceSelection::Subset(refs)) => Some(Some(
                    subagent_store::resolve_device_refs(refs, &main_targets)
                        .map_err(store_error)?,
                )),
            };
            let row = subagent_store::update_on(
                txn,
                &row,
                SubAgentChange {
                    expected_version: request.expected_version,
                    name: request.name.as_deref(),
                    instructions: request.instructions.as_deref(),
                    devices: devices.as_ref().map(|devices| devices.as_deref()),
                },
                now_ms,
            )
            .await
            .map_err(store_error)?;
            let unfinished = subagent_store::unfinished_count_on(txn, &row.subagent_id)
                .await
                .map_err(store_error)?;
            summary_json(session, &row, unfinished)
        })
        .await?,
        Operation::List => boxed(|| async move {
            let mut items = Vec::new();
            for row in subagent_store::persistent_on(txn, &root, &actor)
                .await
                .map_err(store_error)?
            {
                let unfinished = subagent_store::unfinished_count_on(txn, &row.subagent_id)
                    .await
                    .map_err(store_error)?;
                let mut item = summary_json(session, &row, unfinished)?;
                let child = child_session_on(txn, &row).await?;
                let pending_question = child
                    .owner_question
                    .as_ref()
                    .is_some_and(|question| question.open);
                let pending_approval = child.terminal_permission_request_id.is_some()
                    || child.decision_pause.is_some();
                let waiting_device_ref =
                    desk_diagnose_core::subagent::wait::waiting_device_ref(&child).map(
                        |public_ref| {
                            session
                                .ui_references
                                .device_alias(&public_ref)
                                .map(str::to_owned)
                                .unwrap_or(public_ref)
                        },
                    );
                item["active_turn"] = serde_json::json!(child.turn_state.is_active());
                item["pending_question"] = serde_json::json!(pending_question);
                item["pending_approval"] = serde_json::json!(pending_approval);
                item["waiting_device_ref"] = serde_json::json!(waiting_device_ref);
                item["waiting_for_owner"] =
                    serde_json::json!(pending_question || pending_approval);
                items.push(item);
            }
            Ok::<_, DbErr>(serde_json::json!({"subagents": items}))
        })
        .await?,
        Operation::Assign(request) => boxed(|| async move {
            let row = subagent_store::find_persistent_on(txn, &root, &actor, &request.subagent_id)
                .await
                .map_err(store_error)?;
            let group_id = session
                .delegation_group_id
                .clone()
                .ok_or_else(|| model_invalid("Tasks can be assigned only while this conversation works on an owner request, goal or scheduled run."))?;
            let read_context = source_read_context_on(txn, session).await?;
            let task_id = native_ids::stable(Kind::Task, &origin);
            let task = subagent_store::assign_on(
                txn,
                &row,
                &task_id,
                &group_id,
                &origin,
                &request,
                label,
                read_context,
                now_ms,
            )
            .await
            .map_err(store_error)?;
            task_json(&task)
        })
        .await?,
        Operation::ListTasks(query) => boxed(|| async move {
            serde_json::to_value(
                subagent_store::tasks_page_on(txn, TaskScope::Root(&root), &query)
                    .await
                    .map_err(store_error)?,
            )
            .map_err(|_| invalid())
        })
        .await?,
        Operation::CancelTask {
            task_id,
            expected_revision,
        } => boxed(|| async move {
            let task = subagent_store::root_task_on(txn, &root, &task_id)
                .await
                .map_err(store_error)?;
            let row = subagent_store::find_on(txn, &root, &actor, &task.subagent_id)
                .await
                .map_err(store_error)?;
            let (task, updated_row) = subagent_store::change_task_on(
                txn,
                &row,
                &task,
                TaskChange {
                    expected_revision,
                    state: SubAgentTaskState::Cancelled,
                    result: None,
                    by: desk_diagnose_core::subagent::mailbox::TaskActor::MainAgent,
                },
                label,
                now_ms,
            )
            .await
            .map_err(store_error)?;
            let remaining = subagent_store::unfinished_count_on(txn, &updated_row.subagent_id)
                .await
                .map_err(store_error)?;
            let has_input =
                subagent_store::has_pending_non_cancel_input_on(txn, &updated_row.subagent_id)
                    .await
                    .map_err(store_error)?;
            let subagent_stopped = if remaining == 0 && !has_input {
                let (_, closed_waits) = deletion::stop_subagent_on(
                    txn,
                    &updated_row,
                    TaskActor::MainAgent,
                    &format!("cancel_task:{}", task.task_id),
                    now,
                    native_cancel::Services::Keep,
                )
                .await?;
                wait_ends.extend(closed_waits);
                true
            } else {
                false
            };
            let mut value = task_json(&task)?;
            if let Some(object) = value.as_object_mut() {
                object.insert(
                    "subagent_stopped".into(),
                    serde_json::json!(subagent_stopped),
                );
            }
            Ok::<_, DbErr>(value)
        })
        .await?,
        Operation::MessageSubAgent {
            subagent_id,
            task_id,
            text,
        } => boxed(|| async move {
            let row = subagent_store::find_persistent_on(txn, &root, &actor, &subagent_id)
                .await
                .map_err(store_error)?;
            let read_context = source_read_context_on(txn, session).await?;
            let entry = subagent_store::send_message_on(
                txn,
                &row,
                MailboxDirection::ToSubAgent,
                &origin,
                task_id.as_deref(),
                &text,
                label,
                read_context,
                now_ms,
            )
            .await
            .map_err(store_error)?;
            Ok::<_, DbErr>(serde_json::json!({"status": "sent", "seq": entry.id}))
        })
        .await?,
        Operation::WaitUpdates { task_ids } => {
            let unavailable = boxed(|| subagent_store::updates_unavailable_on(txn, session, &task_ids))
                .await.map_err(store_error)?;
            let wait = SubAgentWait {
                wait_id: native_ids::stable(Kind::Message, &("subagent-wait", &origin)),
                tool_call_id: call.id.clone(),
                result_message_id: result_message_id.into(),
                target: WaitTarget::Updates { task_ids },
            };
            if unavailable {
                serde_json::from_str(&wait.receipt_text(desk_diagnose_core::subagent::wait::WaitStatus::Unavailable))
                    .map_err(|_| invalid())?
            } else {
                *receipt = Some(
                    desk_diagnose_core::subagent::wait::pending_receipt(&wait, &call.name, label)
                        .map_err(|_| invalid())?,
                );
                session.subagent_wait = Some(wait);
                serde_json::Value::Null
            }
        }
        Operation::UpdateTask(update) => boxed(|| async move {
            let row = own_subagent_on(txn, session).await?;
            let task = subagent_store::task_on(txn, &row.subagent_id, &update.task_id)
                .await
                .map_err(store_error)?;
            // Evidence names results of this subagent's own conversation.
            if update.evidence_refs.iter().any(|reference| {
                !session.conversation.iter().any(|message| {
                    message.message_id == *reference && message.is_tool_evidence()
                })
            }) {
                return Err(model_invalid(
                    "evidence_refs must name result ids in your own conversation.",
                ));
            }
            let result = update.summary.map(|summary| SubAgentTaskResult {
                summary,
                evidence_refs: update.evidence_refs,
            });
            let (task, _) = subagent_store::change_task_on(
                txn,
                &row,
                &task,
                TaskChange {
                    expected_revision: update.expected_revision,
                    state: update.state,
                    result: result.as_ref(),
                    by: desk_diagnose_core::subagent::mailbox::TaskActor::Subagent,
                },
                label,
                now_ms,
            )
            .await
            .map_err(store_error)?;
            task_json(&task)
        })
        .await?,
        Operation::MessageMain { task_id, text } => boxed(|| async move {
            let row = own_subagent_on(txn, session).await?;
            let entry = subagent_store::send_message_on(
                txn,
                &row,
                MailboxDirection::ToMain,
                &origin,
                task_id.as_deref(),
                &text,
                label,
                None,
                now_ms,
            )
            .await
            .map_err(store_error)?;
            Ok::<_, DbErr>(serde_json::json!({"status": "sent", "seq": entry.id}))
        })
        .await?,
        Operation::ListMyTasks(query) => boxed(|| async move {
            let row = own_subagent_on(txn, session).await?;
            serde_json::to_value(
                    subagent_store::tasks_page_on(
                        txn,
                        TaskScope::SubAgent(&row.subagent_id),
                        &query,
                    )
                    .await
                    .map_err(store_error)?,
                )
                .map_err(|_| invalid())
        })
        .await?,
        Operation::WaitDevice { target_ref } => boxed(|| async move {
            own_subagent_on(txn, session).await?;
            if !session
                .admitted_agent_request_targets()
                .is_some_and(|targets| {
                    targets.iter().any(|target| {
                        target.reference == target_ref || target.device_id == target_ref
                    })
                })
            {
                return Err(model_invalid("target_ref is not one of your devices."));
            }
            let wait = SubAgentWait {
                wait_id: native_ids::stable(Kind::Message, &("device-wait", &origin)),
                tool_call_id: call.id.clone(),
                result_message_id: result_message_id.into(),
                target: WaitTarget::Device { target_ref },
            };
            *receipt = Some(
                desk_diagnose_core::subagent::wait::pending_receipt(&wait, &call.name, label)
                    .map_err(|_| invalid())?,
            );
            session.subagent_wait = Some(wait);
            Ok::<_, DbErr>(serde_json::Value::Null)
        })
        .await?,
    })
}

/// The live subagent row of a subagent session.
async fn own_subagent_on(
    txn: &DatabaseTransaction,
    session: &PersistedAgentSession,
) -> Result<desk_agent_data_store::entity::agent_subagent::Model, DbErr> {
    let identity = session.agent_role.subagent().ok_or_else(invalid)?;
    subagent_store::find_on(
        txn,
        &identity.root_conversation_id,
        &session.actor_id,
        &identity.subagent_id,
    )
    .await
    .map_err(store_error)
}

pub(super) async fn child_session_on(
    txn: &impl ConnectionTrait,
    row: &desk_agent_data_store::entity::agent_subagent::Model,
) -> Result<Box<PersistedAgentSession>, DbErr> {
    let stored = session_row::Entity::find()
        .filter(session_row::Column::ConversationId.eq(&row.child_conversation_id))
        .filter(session_row::Column::ActorId.eq(&row.actor_id))
        .filter(session_row::Column::DeviceId.eq(&row.device_id))
        .one(txn)
        .await?
        .ok_or_else(invalid)?;
    PersistedAgentSession::decode_boxed_json(&stored.state_json).map_err(|_| invalid())
}

/// The new subagent's own conversation. It starts empty; the first mailbox
/// claim gives it its input.
async fn insert_child_session_on(
    txn: &DatabaseTransaction,
    root: &PersistedAgentSession,
    row: &desk_agent_data_store::entity::agent_subagent::Model,
    main_targets: &[desk_diagnose_core::dynamic_run::AgentInputTarget],
    skills: Option<desk_diagnose_core::skills::SkillState>,
    now: sea_orm::prelude::DateTimeUtc,
) -> Result<(), DbErr> {
    let identity = SubAgentIdentity::of_root(&row.subagent_id, root).map_err(|_| invalid())?;
    let targets = subagent_store::effective_targets(row, main_targets).map_err(store_error)?;
    let mut child = PersistedAgentSession::new_subagent(
        &row.child_conversation_id,
        root,
        identity,
        &targets,
        now.to_rfc3339(),
    )
    .map_err(|_| invalid())?;
    if let Some(skills) = skills {
        child.skills = skills;
    }
    let projection = crate::agent_session_store::AgentSessionProjection::from_session(&child);
    let mut active = session_row::ActiveModel {
        conversation_id: Set(row.child_conversation_id.clone()),
        actor_id: Set(root.actor_id.clone()),
        device_id: Set(root.device_id.clone()),
        conversation_schema_version: Set(Some(i32::from(
            desk_diagnose_core::session::CONVERSATION_SCHEMA_VERSION,
        ))),
        state_json: Set(child.encode_json_for_storage().map_err(|_| invalid())?),
        version: Set(0),
        lease_token: Set(0),
        lease_deadline: Set(None),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    };
    crate::agent_session_store::apply_projection_to_active(&mut active, &projection);
    active.insert(txn).await?;
    Ok(())
}

/// A workbench work the coordinator dispatched gets its own subagent, with
/// the work's original request as its first task. Runs in the transaction
/// that admits the work's input, after its delegation group exists; a
/// replay of the same request creates nothing new.
pub(crate) async fn first_dispatch_on(
    txn: &DatabaseTransaction,
    work: &mut PersistedAgentSession,
    queued: &desk_agent_data_store::entity::agent_main_request::Model,
    now: sea_orm::prelude::DateTimeUtc,
) -> Result<Option<String>, DbErr> {
    use desk_agent_data_store::main_request::dispatch::FirstDispatch;
    let Some((name, mut assignment)) =
        FirstDispatch::request_from(queued, work).map_err(|_| invalid())?
    else {
        return Ok(None);
    };
    let now_ms = now.timestamp_millis();
    let origin = format!("first_dispatch:{}", queued.request_id);
    let subagent_id = native_ids::stable(Kind::SubAgent, &origin);
    let child_id = native_ids::stable(Kind::ChildConversation, &origin);
    // The coordinator only routes; the subagent's text and data are the
    // work's own input and selections.
    let label = work
        .authorization_requirement()
        .and_then(|message| message.data_envelope.clone())
        .ok_or_else(invalid)?;
    let main_targets = work
        .admitted_agent_request_targets()
        .map(<[_]>::to_vec)
        .unwrap_or_default();
    let limits = crate::subagent_policy::read(txn)
        .await
        .map_err(|_| invalid())?
        .limits;
    let (row, created) = subagent_store::create_on(
        txn,
        subagent_store::NewSubAgent {
            subagent_id: &subagent_id,
            child_conversation_id: &child_id,
            root_conversation_id: &work.conversation_id,
            actor_id: &work.actor_id,
            device_id: &work.device_id,
            origin_key: &origin,
            name: &name,
            instructions: "Work on the original request of this workbench work.",
            devices: None,
            creation_label: &label,
            limits,
            now_ms,
        },
    )
    .await
    .map_err(store_error)?;
    if created {
        insert_child_session_on(txn, work, &row, &main_targets, None, now).await?;
    }
    let group_id = work.delegation_group_id.clone().ok_or_else(invalid)?;
    let read_context = source_read_context_on(txn, work).await?;
    assignment.subagent_id = row.subagent_id.clone();
    let task = subagent_store::assign_on(
        txn,
        &row,
        &native_ids::stable(Kind::Task, &origin),
        &group_id,
        &origin,
        &assignment,
        &label,
        read_context,
        now_ms,
    )
    .await
    .map_err(store_error)?;
    work.handled_input_seq = work.latest_input_seq;
    Ok(Some(task.task_id))
}

/// A tool error the model may read, or a generic one.
pub(crate) fn tool_error(error: DbErr) -> AgentError {
    match model_error(&error) {
        Some(message) => desk_diagnose_core::subagent::invalid(message.to_owned()),
        None => desk_diagnose_core::subagent::invalid(
            "The subagent tool is temporarily unavailable; no change was applied.",
        ),
    }
}
