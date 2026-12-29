//! Storage rules for persistent subagents, their tasks and their mailbox,
//! shared by both hosts. Call these inside the host transaction that holds
//! the main conversation's lock; hosts own sessions, leases, model calls and
//! authorization.

use crate::{
    AgentStoreError,
    entity::{
        agent_subagent as subagent_row, agent_subagent_mailbox as mailbox_row,
        agent_subagent_task as task_row,
    },
};
use desk_agent_protocol::{
    ai_agent::subagent::{
        AiAgentSubAgentTask, AiAgentSubAgentTaskPage, SubAgentTaskResult, SubAgentTaskState,
    },
    ai_agent::subagent_policy::SubAgentLimits,
    data_lineage::DataEnvelope,
};
use desk_diagnose_core::{
    input_read_context::ReadContextSelection,
    subagent::{
        budget::{ActivationQuota, BudgetDimension, Usage},
        mailbox::{ClaimedEntry, MailboxContent, MailboxDirection, MailboxPayload, TaskActor},
        tools::{AssignRequest, TaskQuery},
    },
};
use sea_orm::{
    ActiveModelTrait, ColumnTrait, Condition, ConnectionTrait, EntityTrait, PaginatorTrait,
    QueryFilter, QueryOrder, QuerySelect, Set,
};

pub const VERSION_CONFLICT: &str = "The subagent changed since it was read. Call subagent_list (target=\"agents\") again and retry with the current version.";
pub const REVISION_CONFLICT: &str = "The task changed since it was read. Call the task list again and retry with the current revision; no change was applied.";
pub const TASK_ENDED: &str =
    "The task has already ended and cannot change. Assign a new task for further work.";
pub const UNKNOWN_SUBAGENT: &str = "The subagent does not exist in this conversation or was deleted. Call subagent_list (target=\"agents\") for the current subagents.";
pub const UNKNOWN_TASK: &str =
    "The task does not exist for this subagent. Call the task list again for current task ids.";
pub const CAPACITY: &str = "This conversation already has its maximum number of subagents. Reuse one for further tasks, or ask the owner to delete one.";

fn invalid(message: &'static str) -> AgentStoreError {
    AgentStoreError::Invalid(message)
}

fn corrupt() -> AgentStoreError {
    AgentStoreError::Inaccessible
}

/// The devices a subagent may use: `None` follows the main conversation.
pub fn devices_from_json(
    device_refs_json: Option<&str>,
) -> Result<Option<Vec<String>>, AgentStoreError> {
    device_refs_json
        .map(serde_json::from_str)
        .transpose()
        .map_err(|_| corrupt())
}

/// The devices a subagent may use: `None` follows the main conversation.
pub fn devices(row: &subagent_row::Model) -> Result<Option<Vec<String>>, AgentStoreError> {
    devices_from_json(row.device_refs_json.as_deref())
}

/// Lightweight summary columns of a persistent subagent, omitting large fields
/// (`instructions`, `creation_label_json`) not needed by snapshots or full lists.
#[derive(Debug, Clone, PartialEq, Eq, sea_orm::FromQueryResult)]
pub struct SubAgentSummaryRow {
    pub subagent_id: String,
    pub child_conversation_id: String,
    pub name: String,
    pub device_refs_json: Option<String>,
    pub version: i64,
    pub created_at: i64,
    pub updated_at: i64,
}

/// The subagent's targets among the main conversation's current ones.
pub fn effective_targets(
    row: &subagent_row::Model,
    main: &[desk_diagnose_core::dynamic_run::AgentInputTarget],
) -> Result<Vec<desk_diagnose_core::dynamic_run::AgentInputTarget>, AgentStoreError> {
    Ok(match devices(row)? {
        None => main.to_vec(),
        Some(subset) => main
            .iter()
            .filter(|target| subset.contains(&target.device_id))
            .cloned()
            .collect(),
    })
}

/// Resolve the model's target refs to device ids of the main conversation's
/// current devices.
pub fn resolve_device_refs(
    refs: &[String],
    main: &[desk_diagnose_core::dynamic_run::AgentInputTarget],
) -> Result<Vec<String>, AgentStoreError> {
    refs.iter()
        .map(|reference| {
            main.iter()
                .find(|target| target.reference == *reference || target.device_id == *reference)
                .map(|target| target.device_id.clone())
                .ok_or_else(|| {
                    invalid("A device_ref is not one of this conversation's current devices.")
                })
        })
        .collect()
}

pub fn creation_label(row: &subagent_row::Model) -> Result<DataEnvelope, AgentStoreError> {
    serde_json::from_str(&row.creation_label_json).map_err(|_| corrupt())
}

pub fn quota(row: &subagent_row::Model) -> ActivationQuota {
    ActivationQuota {
        model_calls: row.activation_model_calls.max(0) as u64,
        tool_calls: row.activation_tool_calls.max(0) as u64,
        model_calls_used: row.model_calls_used.max(0) as u64,
        tool_calls_used: row.tool_calls_used.max(0) as u64,
    }
}

pub struct NewSubAgent<'a> {
    pub subagent_id: &'a str,
    pub child_conversation_id: &'a str,
    pub root_conversation_id: &'a str,
    pub actor_id: &'a str,
    pub device_id: &'a str,
    pub origin_key: &'a str,
    pub name: &'a str,
    pub instructions: &'a str,
    pub devices: Option<&'a [String]>,
    pub creation_label: &'a DataEnvelope,
    pub limits: SubAgentLimits,
    pub now_ms: i64,
}

/// Create a subagent once per origin; a replay returns the original row.
/// Returns whether this call created it.
pub async fn create_on<C: ConnectionTrait>(
    db: &C,
    new: NewSubAgent<'_>,
) -> Result<(subagent_row::Model, bool), AgentStoreError> {
    create_kind_on(db, new, false).await
}

async fn create_kind_on<C: ConnectionTrait>(
    db: &C,
    new: NewSubAgent<'_>,
    fork: bool,
) -> Result<(subagent_row::Model, bool), AgentStoreError> {
    if let Some(existing) = subagent_row::Entity::find()
        .filter(subagent_row::Column::OriginKey.eq(new.origin_key))
        .one(db)
        .await?
    {
        if existing.root_conversation_id != new.root_conversation_id
            || existing.actor_id != new.actor_id
        {
            return Err(corrupt());
        }
        return Ok((existing, false));
    }
    if !fork
        && persistent_query(new.root_conversation_id, new.actor_id)
            .count(db)
            .await?
            >= u64::from(new.limits.max_subagents_per_root)
    {
        return Err(invalid(CAPACITY));
    }
    let row = subagent_row::ActiveModel {
        subagent_id: Set(new.subagent_id.into()),
        actor_id: Set(new.actor_id.into()),
        device_id: Set(new.device_id.into()),
        root_conversation_id: Set(new.root_conversation_id.into()),
        child_conversation_id: Set(new.child_conversation_id.into()),
        origin_key: Set(new.origin_key.into()),
        ephemeral_fork: Set(fork),
        name: Set(new.name.into()),
        instructions: Set(new.instructions.into()),
        creation_label_json: Set(serde_json::to_string(new.creation_label).map_err(|_| corrupt())?),
        device_refs_json: Set(new
            .devices
            .map(serde_json::to_string)
            .transpose()
            .map_err(|_| corrupt())?),
        activation: Set(0),
        activation_model_calls: Set(i64::from(new.limits.activation_model_calls)),
        activation_tool_calls: Set(i64::from(new.limits.activation_tool_calls)),
        model_calls_used: Set(0),
        tool_calls_used: Set(0),
        ended_seq: Set(0),
        deleted_at_ms: Set(None),
        version: Set(1),
        created_at: Set(new.now_ms),
        updated_at: Set(new.now_ms),
        ..Default::default()
    }
    .insert(db)
    .await?;
    Ok((row, true))
}

fn live_query(root: &str, actor: &str) -> sea_orm::Select<subagent_row::Entity> {
    subagent_row::Entity::find()
        .filter(subagent_row::Column::RootConversationId.eq(root))
        .filter(subagent_row::Column::ActorId.eq(actor))
        .filter(subagent_row::Column::DeletedAtMs.is_null())
}

fn persistent_query(root: &str, actor: &str) -> sea_orm::Select<subagent_row::Entity> {
    live_query(root, actor).filter(subagent_row::Column::EphemeralFork.eq(false))
}

pub async fn persistent_on<C: ConnectionTrait>(
    db: &C,
    root: &str,
    actor: &str,
) -> Result<Vec<subagent_row::Model>, AgentStoreError> {
    Ok(persistent_query(root, actor)
        .order_by_asc(subagent_row::Column::Id)
        .all(db)
        .await?)
}

/// Persistent subagents' lightweight summary rows, oldest first, without
/// fetching `instructions` or `creation_label_json`.
pub async fn persistent_summaries_on<C: ConnectionTrait>(
    db: &C,
    root: &str,
    actor: &str,
) -> Result<Vec<SubAgentSummaryRow>, AgentStoreError> {
    Ok(persistent_query(root, actor)
        .select_only()
        .column(subagent_row::Column::SubagentId)
        .column(subagent_row::Column::ChildConversationId)
        .column(subagent_row::Column::Name)
        .column(subagent_row::Column::DeviceRefsJson)
        .column(subagent_row::Column::Version)
        .column(subagent_row::Column::CreatedAt)
        .column(subagent_row::Column::UpdatedAt)
        .order_by_asc(subagent_row::Column::Id)
        .into_model::<SubAgentSummaryRow>()
        .all(db)
        .await?)
}

/// The main conversation's live subagents, oldest first.
pub async fn live_on<C: ConnectionTrait>(
    db: &C,
    root: &str,
    actor: &str,
) -> Result<Vec<subagent_row::Model>, AgentStoreError> {
    Ok(live_query(root, actor)
        .order_by_asc(subagent_row::Column::Id)
        .all(db)
        .await?)
}

mod seen;
pub use seen::consume_seen_on;
pub mod skill_fork;
pub mod wake;

/// Model-directed updates, assignments and messages only target persistent agents.
pub async fn find_persistent_on<C: ConnectionTrait>(
    db: &C,
    root: &str,
    actor: &str,
    subagent_id: &str,
) -> Result<subagent_row::Model, AgentStoreError> {
    persistent_query(root, actor)
        .filter(subagent_row::Column::SubagentId.eq(subagent_id))
        .one(db)
        .await?
        .ok_or_else(|| invalid(UNKNOWN_SUBAGENT))
}

/// A live subagent of this main conversation.
pub async fn find_on<C: ConnectionTrait>(
    db: &C,
    root: &str,
    actor: &str,
    subagent_id: &str,
) -> Result<subagent_row::Model, AgentStoreError> {
    live_query(root, actor)
        .filter(subagent_row::Column::SubagentId.eq(subagent_id))
        .one(db)
        .await?
        .ok_or_else(|| invalid(UNKNOWN_SUBAGENT))
}

/// The subagent that owns a child conversation, deleted or not.
pub async fn by_child_on<C: ConnectionTrait>(
    db: &C,
    child_conversation_id: &str,
) -> Result<Option<subagent_row::Model>, AgentStoreError> {
    Ok(subagent_row::Entity::find()
        .filter(subagent_row::Column::ChildConversationId.eq(child_conversation_id))
        .one(db)
        .await?)
}

async fn replace_subagent_on<C: ConnectionTrait>(
    db: &C,
    row: &subagent_row::Model,
    change: impl FnOnce(&mut subagent_row::ActiveModel),
    now_ms: i64,
) -> Result<subagent_row::Model, AgentStoreError> {
    let mut active = subagent_row::ActiveModel {
        version: Set(row.version + 1),
        updated_at: Set(now_ms),
        ..Default::default()
    };
    change(&mut active);
    let changed = subagent_row::Entity::update_many()
        .set(active)
        .filter(subagent_row::Column::Id.eq(row.id))
        .filter(subagent_row::Column::Version.eq(row.version))
        .exec(db)
        .await?;
    if changed.rows_affected != 1 {
        return Err(invalid(VERSION_CONFLICT));
    }
    subagent_row::Entity::find_by_id(row.id)
        .one(db)
        .await?
        .ok_or_else(corrupt)
}

pub struct SubAgentChange<'a> {
    pub expected_version: u64,
    pub name: Option<&'a str>,
    pub instructions: Option<&'a str>,
    /// `Some(None)` follows the main conversation's devices.
    pub devices: Option<Option<&'a [String]>>,
}

pub async fn update_on<C: ConnectionTrait>(
    db: &C,
    row: &subagent_row::Model,
    change: SubAgentChange<'_>,
    now_ms: i64,
) -> Result<subagent_row::Model, AgentStoreError> {
    if row.version as u64 != change.expected_version || row.deleted_at_ms.is_some() {
        return Err(invalid(VERSION_CONFLICT));
    }
    let devices = change
        .devices
        .map(|devices| devices.map(serde_json::to_string).transpose())
        .transpose()
        .map_err(|_| corrupt())?;
    replace_subagent_on(
        db,
        row,
        |active| {
            if let Some(name) = change.name {
                active.name = Set(name.into());
            }
            if let Some(instructions) = change.instructions {
                active.instructions = Set(instructions.into());
            }
            if let Some(devices) = devices {
                active.device_refs_json = Set(devices);
            }
        },
        now_ms,
    )
    .await
}

/// Start a new activation: the entries the main agent sent renew the
/// subagent's quota from the current policy.
pub async fn begin_activation_on<C: ConnectionTrait>(
    db: &C,
    row: &subagent_row::Model,
    limits: SubAgentLimits,
    now_ms: i64,
) -> Result<subagent_row::Model, AgentStoreError> {
    replace_subagent_on(
        db,
        row,
        |active| {
            active.activation = Set(row.activation + 1);
            active.activation_model_calls = Set(i64::from(limits.activation_model_calls));
            active.activation_tool_calls = Set(i64::from(limits.activation_tool_calls));
            active.model_calls_used = Set(0);
            active.tool_calls_used = Set(0);
        },
        now_ms,
    )
    .await
}

/// Count one call of the current activation, or report its exhausted
/// dimension. `activation` must be the one the call belongs to.
pub async fn charge_on<C: ConnectionTrait>(
    db: &C,
    subagent_id: &str,
    activation: u64,
    upper: Usage,
) -> Result<Result<(), BudgetDimension>, AgentStoreError> {
    let row = subagent_row::Entity::find()
        .filter(subagent_row::Column::SubagentId.eq(subagent_id))
        .one(db)
        .await?
        .ok_or_else(corrupt)?;
    if row.activation as u64 != activation || row.deleted_at_ms.is_some() {
        return Err(invalid(VERSION_CONFLICT));
    }
    let mut quota = quota(&row);
    if let Err(dimension) = quota.admit(upper) {
        return Ok(Err(dimension));
    }
    let changed = subagent_row::Entity::update_many()
        .set(subagent_row::ActiveModel {
            model_calls_used: Set(quota.model_calls_used as i64),
            tool_calls_used: Set(quota.tool_calls_used as i64),
            ..Default::default()
        })
        .filter(subagent_row::Column::Id.eq(row.id))
        .filter(subagent_row::Column::Activation.eq(row.activation))
        .filter(subagent_row::Column::ModelCallsUsed.eq(row.model_calls_used))
        .filter(subagent_row::Column::ToolCallsUsed.eq(row.tool_calls_used))
        .exec(db)
        .await?;
    if changed.rows_affected != 1 {
        return Err(invalid(VERSION_CONFLICT));
    }
    Ok(Ok(()))
}

pub fn rfc3339(unix_ms: i64) -> String {
    jiff::Timestamp::from_millisecond(unix_ms)
        .map(|time| time.to_string())
        .unwrap_or_default()
}

pub fn task_view(row: &task_row::Model) -> Result<AiAgentSubAgentTask, AgentStoreError> {
    Ok(AiAgentSubAgentTask {
        task_id: row.task_id.clone(),
        subagent_id: row.subagent_id.clone(),
        title: row.title.clone(),
        details: row.details.clone(),
        acceptance_criteria: serde_json::from_str(&row.acceptance_criteria_json)
            .map_err(|_| corrupt())?,
        state: SubAgentTaskState::parse(&row.state).ok_or_else(corrupt)?,
        result: row
            .result_json
            .as_deref()
            .map(serde_json::from_str)
            .transpose()
            .map_err(|_| corrupt())?,
        revision: row.revision.max(0) as u64,
        ended_seq: row.ended_seq.map(|seq| seq.max(0) as u64),
        owner_read: row.owner_read_at_ms.is_some(),
        created_at: rfc3339(row.created_at),
        updated_at: rfc3339(row.updated_at),
    })
}

/// Append one entry, once per key.
pub async fn enqueue_on<C: ConnectionTrait>(
    db: &C,
    subagent: &subagent_row::Model,
    direction: MailboxDirection,
    entry_key: &str,
    payload: &MailboxPayload,
    now_ms: i64,
) -> Result<mailbox_row::Model, AgentStoreError> {
    if !payload.content.allows(direction) {
        return Err(corrupt());
    }
    if let Some(existing) = mailbox_row::Entity::find()
        .filter(mailbox_row::Column::EntryKey.eq(entry_key))
        .one(db)
        .await?
    {
        if existing.subagent_id != subagent.subagent_id {
            return Err(corrupt());
        }
        return Ok(existing);
    }
    let content = &payload.content;
    Ok(mailbox_row::ActiveModel {
        entry_key: Set(entry_key.into()),
        subagent_id: Set(subagent.subagent_id.clone()),
        root_conversation_id: Set(subagent.root_conversation_id.clone()),
        direction: Set(direction.as_str().into()),
        kind: Set(content.kind().into()),
        task_id: Set(content.task_id().map(str::to_owned)),
        payload_json: Set(payload
            .encode()
            .map_err(|_| invalid("invalid mailbox entry"))?),
        created_at: Set(now_ms),
        consumed_at_ms: Set(None),
        consumer_turn_id: Set(None),
        voided_at_ms: Set(None),
        ..Default::default()
    }
    .insert(db)
    .await?)
}

/// Assign a task, once per origin, and queue it for the subagent.
#[allow(clippy::too_many_arguments)]
pub async fn assign_on<C: ConnectionTrait>(
    db: &C,
    subagent: &subagent_row::Model,
    task_id: &str,
    group_id: &str,
    origin_key: &str,
    request: &AssignRequest,
    label: &DataEnvelope,
    read_context: Option<ReadContextSelection>,
    now_ms: i64,
) -> Result<task_row::Model, AgentStoreError> {
    if subagent.deleted_at_ms.is_some() {
        return Err(invalid(UNKNOWN_SUBAGENT));
    }
    if let Some(existing) = task_row::Entity::find()
        .filter(task_row::Column::OriginKey.eq(origin_key))
        .one(db)
        .await?
    {
        if existing.subagent_id != subagent.subagent_id {
            return Err(corrupt());
        }
        return Ok(existing);
    }
    let task = task_row::ActiveModel {
        task_id: Set(task_id.into()),
        subagent_id: Set(subagent.subagent_id.clone()),
        root_conversation_id: Set(subagent.root_conversation_id.clone()),
        group_id: Set(group_id.into()),
        origin_key: Set(origin_key.into()),
        title: Set(request.title.clone()),
        details: Set(request.details.clone()),
        acceptance_criteria_json: Set(
            serde_json::to_string(&request.acceptance_criteria).map_err(|_| corrupt())?
        ),
        state: Set(SubAgentTaskState::Todo.as_str().into()),
        result_json: Set(None),
        revision: Set(1),
        ended_seq: Set(None),
        owner_read_at_ms: Set(None),
        created_at: Set(now_ms),
        updated_at: Set(now_ms),
        ..Default::default()
    }
    .insert(db)
    .await?;
    enqueue_on(
        db,
        subagent,
        MailboxDirection::ToSubAgent,
        &format!("assign:{}", task.task_id),
        &MailboxPayload {
            content: MailboxContent::TaskAssigned {
                task_id: task.task_id.clone(),
                title: request.title.clone(),
                details: request.details.clone(),
                acceptance_criteria: request.acceptance_criteria.clone(),
            },
            label: label.clone(),
            read_context,
        },
        now_ms,
    )
    .await?;
    Ok(task)
}

/// One of this subagent's tasks.
pub async fn task_on<C: ConnectionTrait>(
    db: &C,
    subagent_id: &str,
    task_id: &str,
) -> Result<task_row::Model, AgentStoreError> {
    task_row::Entity::find()
        .filter(task_row::Column::TaskId.eq(task_id))
        .filter(task_row::Column::SubagentId.eq(subagent_id))
        .one(db)
        .await?
        .ok_or_else(|| invalid(UNKNOWN_TASK))
}

/// A task of any of the main conversation's subagents.
pub async fn root_task_on<C: ConnectionTrait>(
    db: &C,
    root: &str,
    task_id: &str,
) -> Result<task_row::Model, AgentStoreError> {
    task_row::Entity::find()
        .filter(task_row::Column::TaskId.eq(task_id))
        .filter(task_row::Column::RootConversationId.eq(root))
        .one(db)
        .await?
        .ok_or_else(|| invalid(UNKNOWN_TASK))
}

pub enum TaskScope<'a> {
    Root(&'a str),
    SubAgent(&'a str),
}

/// A page of tasks, newest first. The cursor is the last task's row id.
pub async fn tasks_page_on<C: ConnectionTrait>(
    db: &C,
    scope: TaskScope<'_>,
    query: &TaskQuery,
) -> Result<AiAgentSubAgentTaskPage, AgentStoreError> {
    let mut select = task_row::Entity::find();
    select = match scope {
        TaskScope::Root(root) => select.filter(task_row::Column::RootConversationId.eq(root)),
        TaskScope::SubAgent(id) => select.filter(task_row::Column::SubagentId.eq(id)),
    };
    if let Some(id) = &query.subagent_id {
        select = select.filter(task_row::Column::SubagentId.eq(id));
    }
    if !query.states.is_empty() {
        select = select
            .filter(task_row::Column::State.is_in(query.states.iter().map(|state| state.as_str())));
    }
    if let Some(cursor) = &query.cursor {
        let before: i64 = cursor
            .strip_prefix("tc_")
            .and_then(|value| value.parse().ok())
            .ok_or_else(|| invalid("invalid task cursor"))?;
        select = select.filter(task_row::Column::Id.lt(before));
    }
    let limit = u64::from(query.limit);
    let rows = select
        .order_by_desc(task_row::Column::Id)
        .limit(limit + 1)
        .all(db)
        .await?;
    let more = rows.len() as u64 > limit;
    let rows = &rows[..rows.len().min(limit as usize)];
    Ok(AiAgentSubAgentTaskPage {
        items: rows.iter().map(task_view).collect::<Result<_, _>>()?,
        next_cursor: more
            .then(|| rows.last().map(|row| format!("tc_{}", row.id)))
            .flatten(),
    })
}

/// Unfinished tasks of a subagent.
pub async fn unfinished_count_on<C: ConnectionTrait>(
    db: &C,
    subagent_id: &str,
) -> Result<u64, AgentStoreError> {
    Ok(task_row::Entity::find()
        .filter(task_row::Column::SubagentId.eq(subagent_id))
        .filter(task_row::Column::State.is_in(unfinished_states()))
        .count(db)
        .await?)
}

pub fn unfinished_states() -> [&'static str; 3] {
    [
        SubAgentTaskState::Todo.as_str(),
        SubAgentTaskState::InProgress.as_str(),
        SubAgentTaskState::Blocked.as_str(),
    ]
}

/// Unfinished task counts grouped by `subagent_id`. Missing keys mean 0.
pub async fn unfinished_counts_on<C: ConnectionTrait>(
    db: &C,
    subagent_ids: &[String],
) -> Result<std::collections::HashMap<String, u64>, AgentStoreError> {
    if subagent_ids.is_empty() {
        return Ok(std::collections::HashMap::new());
    }
    let rows: Vec<(String, i64)> = task_row::Entity::find()
        .select_only()
        .column(task_row::Column::SubagentId)
        .expr(sea_orm::sea_query::Func::count(
            sea_orm::sea_query::Expr::col(task_row::Column::Id),
        ))
        .filter(task_row::Column::SubagentId.is_in(subagent_ids.iter().cloned()))
        .filter(task_row::Column::State.is_in(unfinished_states()))
        .group_by(task_row::Column::SubagentId)
        .into_tuple()
        .all(db)
        .await?;
    Ok(rows
        .into_iter()
        .map(|(id, count)| (id, count.max(0) as u64))
        .collect())
}

/// Ended tasks the owner has not marked read yet.
pub async fn unread_count_on<C: ConnectionTrait>(
    db: &C,
    subagent: &subagent_row::Model,
) -> Result<u64, AgentStoreError> {
    Ok(task_row::Entity::find()
        .filter(task_row::Column::SubagentId.eq(&subagent.subagent_id))
        .filter(task_row::Column::EndedSeq.is_not_null())
        .filter(task_row::Column::OwnerReadAtMs.is_null())
        .count(db)
        .await?)
}

/// Unread ended task counts grouped by `subagent_id`. Missing keys mean 0.
pub async fn unread_counts_on<C: ConnectionTrait>(
    db: &C,
    subagent_ids: &[String],
) -> Result<std::collections::HashMap<String, u64>, AgentStoreError> {
    if subagent_ids.is_empty() {
        return Ok(std::collections::HashMap::new());
    }
    let rows: Vec<(String, i64)> = task_row::Entity::find()
        .select_only()
        .column(task_row::Column::SubagentId)
        .expr(sea_orm::sea_query::Func::count(
            sea_orm::sea_query::Expr::col(task_row::Column::Id),
        ))
        .filter(task_row::Column::SubagentId.is_in(subagent_ids.iter().cloned()))
        .filter(task_row::Column::EndedSeq.is_not_null())
        .filter(task_row::Column::OwnerReadAtMs.is_null())
        .group_by(task_row::Column::SubagentId)
        .into_tuple()
        .all(db)
        .await?;
    Ok(rows
        .into_iter()
        .map(|(id, count)| (id, count.max(0) as u64))
        .collect())
}

/// Mark the given ended tasks of this subagent read once. Unlisted tasks,
/// unfinished tasks and tasks of other subagents are unaffected.
pub async fn mark_read_on<C: ConnectionTrait>(
    db: &C,
    subagent: &subagent_row::Model,
    task_ids: &[String],
    now_ms: i64,
) -> Result<bool, AgentStoreError> {
    use desk_agent_protocol::ai_agent::subagent::MAX_SUBAGENT_TASK_PAGE_SIZE;
    if task_ids.len() > MAX_SUBAGENT_TASK_PAGE_SIZE as usize
        || task_ids
            .iter()
            .any(|id| !desk_diagnose_core::subagent::valid_id(id))
    {
        return Err(invalid("invalid task_ids for mark_read"));
    }
    let mut unique: Vec<&str> = task_ids.iter().map(String::as_str).collect();
    unique.sort_unstable();
    unique.dedup();
    if unique.is_empty() {
        return Ok(false);
    }
    let updated = task_row::Entity::update_many()
        .set(task_row::ActiveModel {
            owner_read_at_ms: Set(Some(now_ms)),
            ..Default::default()
        })
        .filter(task_row::Column::SubagentId.eq(&subagent.subagent_id))
        .filter(task_row::Column::TaskId.is_in(unique))
        .filter(task_row::Column::EndedSeq.is_not_null())
        .filter(task_row::Column::OwnerReadAtMs.is_null())
        .exec(db)
        .await?;
    Ok(updated.rows_affected > 0)
}

/// Whether this subagent still has an unclaimed, unvoided ordinary message.
/// When zero unfinished tasks remain, queued assignment/cancellation notices
/// alone should not keep the subagent running.
pub async fn has_pending_non_cancel_input_on<C: ConnectionTrait>(
    db: &C,
    subagent_id: &str,
) -> Result<bool, AgentStoreError> {
    Ok(mailbox_row::Entity::find()
        .filter(mailbox_row::Column::SubagentId.eq(subagent_id))
        .filter(mailbox_row::Column::Direction.eq(MailboxDirection::ToSubAgent.as_str()))
        .filter(mailbox_row::Column::ConsumedAtMs.is_null())
        .filter(mailbox_row::Column::VoidedAtMs.is_null())
        .filter(mailbox_row::Column::Kind.eq("message"))
        .one(db)
        .await?
        .is_some())
}

/// Who changes a task and whom the change is delivered to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TaskChange<'a> {
    pub expected_revision: u64,
    pub state: SubAgentTaskState,
    pub result: Option<&'a SubAgentTaskResult>,
    pub by: TaskActor,
}

/// Change a task's state under the subagent's row version, which also
/// numbers ended tasks in commit order. A subagent records its progress and
/// outcome; the main agent, the owner and an ended source only cancel. The
/// change is delivered to the other side: a cancellation to the subagent,
/// and to the main agent unless the main agent made it.
pub async fn change_task_on<C: ConnectionTrait>(
    db: &C,
    subagent: &subagent_row::Model,
    task: &task_row::Model,
    change: TaskChange<'_>,
    label: &DataEnvelope,
    now_ms: i64,
) -> Result<(task_row::Model, subagent_row::Model), AgentStoreError> {
    let current = SubAgentTaskState::parse(&task.state).ok_or_else(corrupt)?;
    if task.subagent_id != subagent.subagent_id {
        return Err(corrupt());
    }
    if current.is_ended() {
        return Err(invalid(TASK_ENDED));
    }
    if task.revision as u64 != change.expected_revision {
        return Err(invalid(REVISION_CONFLICT));
    }
    let allowed = match change.by {
        TaskActor::Subagent => !matches!(
            change.state,
            SubAgentTaskState::Todo | SubAgentTaskState::Cancelled
        ),
        TaskActor::MainAgent | TaskActor::Owner | TaskActor::SourceEnded => {
            change.state == SubAgentTaskState::Cancelled
        }
    };
    if !allowed {
        return Err(invalid("This change is not allowed for the task."));
    }
    let ended = change.state.is_ended();
    // The subagent row's version orders ended tasks across concurrent writers.
    let subagent = if ended {
        replace_subagent_on(
            db,
            subagent,
            |active| active.ended_seq = Set(subagent.ended_seq + 1),
            now_ms,
        )
        .await?
    } else {
        subagent.clone()
    };
    let revision = task.revision + 1;
    let result_json = match change.result {
        Some(result) => Some(serde_json::to_string(result).map_err(|_| corrupt())?),
        None if change.state != current => None,
        None => task.result_json.clone(),
    };
    let changed = task_row::Entity::update_many()
        .set(task_row::ActiveModel {
            state: Set(change.state.as_str().into()),
            result_json: Set(result_json),
            revision: Set(revision),
            ended_seq: Set(ended.then_some(subagent.ended_seq)),
            updated_at: Set(now_ms),
            ..Default::default()
        })
        .filter(task_row::Column::Id.eq(task.id))
        .filter(task_row::Column::Revision.eq(task.revision))
        .exec(db)
        .await?;
    if changed.rows_affected != 1 {
        return Err(invalid(REVISION_CONFLICT));
    }
    let updated = task_row::Entity::find_by_id(task.id)
        .one(db)
        .await?
        .ok_or_else(corrupt)?;
    if ended && subagent.ephemeral_fork {
        // A one-shot assignment must never start a second activation after cancellation.
        void_pending_input_on(db, &subagent.subagent_id, now_ms).await?;
    } else if change.state == SubAgentTaskState::Cancelled {
        enqueue_on(
            db,
            &subagent,
            MailboxDirection::ToSubAgent,
            &format!("state:{}:{revision}:to_subagent", task.task_id),
            &MailboxPayload {
                content: MailboxContent::TaskCancelled {
                    task_id: task.task_id.clone(),
                    by: change.by,
                },
                label: label.clone(),
                read_context: None,
            },
            now_ms,
        )
        .await?;
    }
    if change.by != TaskActor::MainAgent {
        enqueue_on(
            db,
            &subagent,
            MailboxDirection::ToMain,
            &format!("state:{}:{revision}:to_main", task.task_id),
            &MailboxPayload {
                content: MailboxContent::TaskStateChanged {
                    task_id: task.task_id.clone(),
                    title: task.title.clone(),
                    state: change.state,
                    revision: revision as u64,
                    result: change.result.cloned(),
                    by: change.by,
                },
                label: label.clone(),
                read_context: None,
            },
            now_ms,
        )
        .await?;
    }
    Ok((updated, subagent))
}

/// Cancel a subagent's unfinished tasks, optionally only those assigned
/// under the given delegation groups. Returns how many were cancelled.
pub async fn cancel_unfinished_on<C: ConnectionTrait>(
    db: &C,
    subagent: &subagent_row::Model,
    groups: Option<&[String]>,
    by: TaskActor,
    now_ms: i64,
) -> Result<(u32, subagent_row::Model), AgentStoreError> {
    let label = creation_label(subagent)?;
    let mut select = task_row::Entity::find()
        .filter(task_row::Column::SubagentId.eq(&subagent.subagent_id))
        .filter(task_row::Column::State.is_in(unfinished_states()));
    if let Some(groups) = groups {
        select = select.filter(task_row::Column::GroupId.is_in(groups.iter().map(String::as_str)));
    }
    let tasks = select.order_by_asc(task_row::Column::Id).all(db).await?;
    let mut current = subagent.clone();
    for task in &tasks {
        let (_, next) = change_task_on(
            db,
            &current,
            task,
            TaskChange {
                expected_revision: task.revision as u64,
                state: SubAgentTaskState::Cancelled,
                result: None,
                by,
            },
            &label,
            now_ms,
        )
        .await?;
        current = next;
    }
    Ok((tasks.len() as u32, current))
}

/// The subagents with unfinished tasks assigned under any of these groups.
pub async fn subagents_with_group_tasks_on<C: ConnectionTrait>(
    db: &C,
    root: &str,
    groups: &[String],
) -> Result<Vec<subagent_row::Model>, AgentStoreError> {
    if groups.is_empty() {
        return Ok(Vec::new());
    }
    let ids = task_row::Entity::find()
        .select_only()
        .column(task_row::Column::SubagentId)
        .filter(task_row::Column::RootConversationId.eq(root))
        .filter(task_row::Column::GroupId.is_in(groups.iter().map(String::as_str)))
        .filter(task_row::Column::State.is_in(unfinished_states()))
        .distinct()
        .into_tuple::<String>()
        .all(db)
        .await?;
    Ok(subagent_row::Entity::find()
        .filter(subagent_row::Column::SubagentId.is_in(ids))
        .order_by_asc(subagent_row::Column::Id)
        .all(db)
        .await?)
}

/// Whether any task assigned under these groups is unfinished.
pub async fn group_tasks_unfinished_on<C: ConnectionTrait>(
    db: &C,
    root: &str,
    groups: &[String],
) -> Result<bool, AgentStoreError> {
    if groups.is_empty() {
        return Ok(false);
    }
    Ok(task_row::Entity::find()
        .filter(task_row::Column::RootConversationId.eq(root))
        .filter(task_row::Column::GroupId.is_in(groups.iter().map(String::as_str)))
        .filter(task_row::Column::State.is_in(unfinished_states()))
        .count(db)
        .await?
        > 0)
}

/// Which of these tasks of the main conversation are still unfinished.
pub async fn unfinished_of_on<C: ConnectionTrait>(
    db: &C,
    root: &str,
    task_ids: &[String],
) -> Result<Vec<String>, AgentStoreError> {
    if task_ids.is_empty() {
        return Ok(Vec::new());
    }
    Ok(task_row::Entity::find()
        .select_only()
        .column(task_row::Column::TaskId)
        .filter(task_row::Column::RootConversationId.eq(root))
        .filter(task_row::Column::TaskId.is_in(task_ids.iter().map(String::as_str)))
        .filter(task_row::Column::State.is_in(unfinished_states()))
        .into_tuple()
        .all(db)
        .await?)
}

/// Send an ordinary message, once per key.
#[allow(clippy::too_many_arguments)]
pub async fn send_message_on<C: ConnectionTrait>(
    db: &C,
    subagent: &subagent_row::Model,
    direction: MailboxDirection,
    entry_key: &str,
    task_id: Option<&str>,
    text: &str,
    label: &DataEnvelope,
    read_context: Option<ReadContextSelection>,
    now_ms: i64,
) -> Result<mailbox_row::Model, AgentStoreError> {
    if subagent.deleted_at_ms.is_some() {
        return Err(invalid(UNKNOWN_SUBAGENT));
    }
    if let Some(task_id) = task_id {
        task_on(db, &subagent.subagent_id, task_id).await?;
    }
    let payload = MailboxPayload {
        content: MailboxContent::Message {
            task_id: task_id.map(str::to_owned),
            text: text.into(),
        },
        label: label.clone(),
        read_context,
    };
    enqueue_on(db, subagent, direction, entry_key, &payload, now_ms).await
}

/// A host notice for the main agent about this subagent.
pub async fn notify_main_on<C: ConnectionTrait>(
    db: &C,
    subagent: &subagent_row::Model,
    entry_key: &str,
    content: MailboxContent,
    now_ms: i64,
) -> Result<mailbox_row::Model, AgentStoreError> {
    enqueue_on(
        db,
        subagent,
        MailboxDirection::ToMain,
        entry_key,
        &MailboxPayload {
            content,
            label: creation_label(subagent)?,
            read_context: None,
        },
        now_ms,
    )
    .await
}

/// Unclaimed entries, in delivery order. `to_subagent` entries are read for
/// one subagent, `to_main` entries for one main conversation.
pub async fn pending_on<C: ConnectionTrait>(
    db: &C,
    direction: MailboxDirection,
    owner: &str,
    limit: u64,
) -> Result<Vec<mailbox_row::Model>, AgentStoreError> {
    pending_matching_on(db, direction, owner, limit, &[]).await
}

async fn pending_matching_on<C: ConnectionTrait>(
    db: &C,
    direction: MailboxDirection,
    owner: &str,
    limit: u64,
    tasks: &[String],
) -> Result<Vec<mailbox_row::Model>, AgentStoreError> {
    let select = mailbox_row::Entity::find()
        .filter(mailbox_row::Column::Direction.eq(direction.as_str()))
        .filter(mailbox_row::Column::ConsumedAtMs.is_null())
        .filter(mailbox_row::Column::VoidedAtMs.is_null());
    let select = match direction {
        MailboxDirection::ToSubAgent => select.filter(mailbox_row::Column::SubagentId.eq(owner)),
        MailboxDirection::ToMain => {
            select.filter(mailbox_row::Column::RootConversationId.eq(owner))
        }
    };
    // Apply the same predicate as SubAgentWait::matches_update before
    // pagination. An untargeted message ends any ordinary update wait.
    let select = if tasks.is_empty() {
        select
    } else {
        select.filter(
            Condition::any()
                .add(mailbox_row::Column::TaskId.is_null())
                .add(mailbox_row::Column::TaskId.is_in(tasks.iter().map(String::as_str))),
        )
    };
    Ok(select
        .order_by_asc(mailbox_row::Column::Id)
        .limit(limit)
        .all(db)
        .await?)
}

/// Select the actual delivery page while the host holds the root lock.
pub async fn main_page_on<C: ConnectionTrait>(
    db: &C,
    session: &desk_diagnose_core::session::PersistedAgentSession,
) -> Result<(Vec<mailbox_row::Model>, Vec<ClaimedEntry>), AgentStoreError> {
    use desk_diagnose_core::subagent::{AgentRole, wait::WaitTarget};
    let tasks = match session.subagent_wait.as_ref().map(|w| &w.target) {
        Some(WaitTarget::Updates { task_ids })
            if session.agent_role == AgentRole::Main && session.owner_request_turn() =>
        {
            task_ids.as_slice()
        }
        _ => &[],
    };
    let mut rows = pending_matching_on(
        db,
        MailboxDirection::ToMain,
        &session.conversation_id,
        desk_diagnose_core::subagent::MAX_CLAIMED_ENTRIES as u64,
        tasks,
    )
    .await?;
    let mut entries = claimed_entries_on(db, &rows).await?;
    entries.truncate(desk_diagnose_core::subagent::mailbox::page(&entries).len());
    rows.truncate(entries.len());
    Ok((rows, entries))
}

/// A named wait with no future producer and no matching queued update must
/// resolve immediately, even when the mailbox scanner sees no entries.
pub async fn updates_unavailable_on<C: ConnectionTrait>(
    db: &C,
    session: &desk_diagnose_core::session::PersistedAgentSession,
    tasks: &[String],
) -> Result<bool, AgentStoreError> {
    if tasks.is_empty()
        || session.agent_role != desk_diagnose_core::subagent::AgentRole::Main
        || !session.owner_request_turn()
        || !unfinished_of_on(db, &session.conversation_id, tasks)
            .await?
            .is_empty()
    {
        return Ok(false);
    }
    Ok(pending_matching_on(
        db,
        MailboxDirection::ToMain,
        &session.conversation_id,
        1,
        tasks,
    )
    .await?
    .is_empty())
}

/// The read selection a subagent's turn may use: the newest one its main
/// agent sent, among claimed entries only or also the unclaimed ones its
/// next claim takes, with when that entry was sent.
pub async fn latest_read_context_on<C: ConnectionTrait>(
    db: &C,
    subagent_id: &str,
    include_pending: bool,
) -> Result<Option<(ReadContextSelection, i64)>, AgentStoreError> {
    let mut select = mailbox_row::Entity::find()
        .filter(mailbox_row::Column::SubagentId.eq(subagent_id))
        .filter(mailbox_row::Column::Direction.eq(MailboxDirection::ToSubAgent.as_str()))
        .filter(mailbox_row::Column::VoidedAtMs.is_null());
    if !include_pending {
        select = select.filter(mailbox_row::Column::ConsumedAtMs.is_not_null());
    }
    let rows = select
        .order_by_desc(mailbox_row::Column::Id)
        .limit(64)
        .all(db)
        .await?;
    for row in rows {
        let payload = MailboxPayload::decode(&row.payload_json).map_err(|_| corrupt())?;
        if let Some(selection) = payload.read_context {
            return Ok(Some((selection, row.created_at)));
        }
    }
    Ok(None)
}

/// Decode entries for a claim, naming their subagents.
pub async fn claimed_entries_on<C: ConnectionTrait>(
    db: &C,
    rows: &[mailbox_row::Model],
) -> Result<Vec<ClaimedEntry>, AgentStoreError> {
    let mut names = std::collections::BTreeMap::new();
    let mut entries = Vec::with_capacity(rows.len());
    for row in rows {
        if !names.contains_key(&row.subagent_id) {
            let name = subagent_row::Entity::find()
                .filter(subagent_row::Column::SubagentId.eq(&row.subagent_id))
                .one(db)
                .await?
                .map(|subagent| subagent.name)
                .ok_or_else(corrupt)?;
            names.insert(row.subagent_id.clone(), name);
        }
        let payload = MailboxPayload::decode(&row.payload_json).map_err(|_| corrupt())?;
        if payload.content.kind() != row.kind || payload.content.task_id() != row.task_id.as_deref()
        {
            return Err(corrupt());
        }
        entries.push(ClaimedEntry {
            id: row.id,
            direction: MailboxDirection::parse(&row.direction).ok_or_else(corrupt)?,
            subagent_id: row.subagent_id.clone(),
            subagent_name: names[&row.subagent_id].clone(),
            payload,
        });
    }
    Ok(entries)
}

/// Mark the entries consumed by `turn_id`; each entry is claimed once.
pub async fn consume_on<C: ConnectionTrait>(
    db: &C,
    rows: &[mailbox_row::Model],
    turn_id: &str,
    now_ms: i64,
) -> Result<(), AgentStoreError> {
    let ids = rows.iter().map(|row| row.id).collect::<Vec<_>>();
    let changed = mailbox_row::Entity::update_many()
        .set(mailbox_row::ActiveModel {
            consumed_at_ms: Set(Some(now_ms)),
            consumer_turn_id: Set(Some(turn_id.into())),
            ..Default::default()
        })
        .filter(mailbox_row::Column::Id.is_in(ids))
        .filter(mailbox_row::Column::ConsumedAtMs.is_null())
        .filter(mailbox_row::Column::VoidedAtMs.is_null())
        .exec(db)
        .await?;
    if changed.rows_affected != rows.len() as u64 {
        return Err(invalid(VERSION_CONFLICT));
    }
    Ok(())
}

/// Discard a subagent's unclaimed input, for a stop that includes it.
pub async fn void_pending_input_on<C: ConnectionTrait>(
    db: &C,
    subagent_id: &str,
    now_ms: i64,
) -> Result<u64, AgentStoreError> {
    Ok(mailbox_row::Entity::update_many()
        .set(mailbox_row::ActiveModel {
            voided_at_ms: Set(Some(now_ms)),
            ..Default::default()
        })
        .filter(mailbox_row::Column::SubagentId.eq(subagent_id))
        .filter(mailbox_row::Column::Direction.eq(MailboxDirection::ToSubAgent.as_str()))
        .filter(mailbox_row::Column::ConsumedAtMs.is_null())
        .filter(mailbox_row::Column::VoidedAtMs.is_null())
        .exec(db)
        .await?
        .rows_affected)
}

/// Mark the subagent deleted, cancel its unfinished tasks and tell the main
/// agent. The host stops its turn, closes its waits and tombstones its
/// conversation in the same transaction.
pub async fn delete_on<C: ConnectionTrait>(
    db: &C,
    subagent: &subagent_row::Model,
    now_ms: i64,
) -> Result<subagent_row::Model, AgentStoreError> {
    if subagent.deleted_at_ms.is_some() {
        return Ok(subagent.clone());
    }
    let (cancelled, current) =
        cancel_unfinished_on(db, subagent, None, TaskActor::Owner, now_ms).await?;
    void_pending_input_on(db, &subagent.subagent_id, now_ms).await?;
    let deleted = replace_subagent_on(
        db,
        &current,
        |active| active.deleted_at_ms = Set(Some(now_ms)),
        now_ms,
    )
    .await?;
    notify_main_on(
        db,
        &deleted,
        &format!("deleted:{}", deleted.subagent_id),
        MailboxContent::Deleted {
            cancelled_tasks: cancelled,
        },
        now_ms,
    )
    .await?;
    Ok(deleted)
}

/// Remove a deleted subagent's rows once the host's retention allows it.
pub async fn purge_on<C: ConnectionTrait>(
    db: &C,
    subagent_id: &str,
) -> Result<(), AgentStoreError> {
    mailbox_row::Entity::delete_many()
        .filter(mailbox_row::Column::SubagentId.eq(subagent_id))
        .exec(db)
        .await?;
    task_row::Entity::delete_many()
        .filter(task_row::Column::SubagentId.eq(subagent_id))
        .exec(db)
        .await?;
    subagent_row::Entity::delete_many()
        .filter(subagent_row::Column::SubagentId.eq(subagent_id))
        .filter(subagent_row::Column::DeletedAtMs.is_not_null())
        .exec(db)
        .await?;
    Ok(())
}

/// Subagents of these main conversations, deleted or not.
pub async fn of_roots_on<C: ConnectionTrait>(
    db: &C,
    roots: &[String],
) -> Result<Vec<subagent_row::Model>, AgentStoreError> {
    if roots.is_empty() {
        return Ok(Vec::new());
    }
    Ok(subagent_row::Entity::find()
        .filter(
            Condition::any().add(
                subagent_row::Column::RootConversationId.is_in(roots.iter().map(String::as_str)),
            ),
        )
        .all(db)
        .await?)
}

#[cfg(test)]
mod tests;
