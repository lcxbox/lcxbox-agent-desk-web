//! Owner controls of a conversation's subagents. The main conversation's
//! snapshot lists them; ids never provide authority by themselves.
use super::*;

/// Resolve the owner's main conversation of a subagent request.
async fn owner_root(
    connection_map: &web::Data<SharedConnectionMap>,
    actor_id: &str,
    connection: &str,
    session: Option<&str>,
    conversation: Option<&str>,
) -> Result<Option<(String, String)>, DeskSignalError> {
    recovery::resolve(
        &SignalAgentSessionStore::new(crate::db::get_db().clone()),
        connection_map,
        actor_id,
        connection,
        session,
        conversation,
    )
    .await
}

/// A rejected control: its storage text when the model-safe rules wrote
/// one, otherwise a generic precondition failure.
fn control_failed(error: sea_orm::DbErr, fallback: &'static str) -> DeskSignalError {
    match crate::agent_subagent_store::model_error(&error) {
        Some(desk_agent_data_store::subagent_store::UNKNOWN_SUBAGENT) => {
            DeskSignalError::new_custom_error(
                DeskErrorCode::AI_AGENT_SUBAGENT_DELETED,
                "The subagent was deleted",
            )
        }
        Some(message) => {
            DeskSignalError::new_custom_error(DeskErrorCode::PRECONDITION_FAILED, message)
        }
        None => DeskSignalError::new_custom_error(DeskErrorCode::PRECONDITION_FAILED, fallback),
    }
}

#[utoipa::path(tag = TAG, summary = "List a subagent's tasks, newest first",
    params(
        ("connection" = String, Query, description = "Original target connection"),
        ("conversation" = Option<String>, Query, description = "Client conversation intent"),
        ("session" = Option<String>, Query, description = "Opaque original main session"),
        ("subagent_id" = String, Query),
        ("cursor" = Option<String>, Query, description = "Exclusive opaque page cursor"),
        ("limit" = Option<u32>, Query, description = "Page size, 1 through 50"),
    ), responses((status = 200, body = RestResponse<AiAgentSubAgentTaskPage>)))]
#[get("/my/ai-agent-session/subagents/tasks")]
pub async fn list_ai_agent_subagent_tasks(
    connection_map: web::Data<SharedConnectionMap>,
    query: web::Query<AiAgentSubAgentTasksQuery>,
) -> Result<HttpResponse, DeskSignalError> {
    let actor_id = SINGLE_ACCOUNT_USER_ID.to_string();
    let Some((root, device_id)) = owner_root(
        &connection_map,
        &actor_id,
        &query.connection,
        query.session.as_deref(),
        query.conversation.as_deref(),
    )
    .await?
    else {
        return Ok(not_accessible());
    };
    let page = crate::agent_subagent_store::SubAgentStore::new(crate::db::get_db().clone())
        .tasks_for_owner(
            &root,
            &actor_id,
            &device_id,
            &query.subagent_id,
            query.cursor.clone(),
            query.limit,
        )
        .await
        .map_err(|error| {
            control_failed(error, "Subagent tasks are unavailable; refresh and retry")
        })?;
    Ok(HttpResponse::Ok().json(RestResponse::succeed_with_data(page)))
}

#[utoipa::path(tag = TAG, summary = "Cancel one of a subagent's tasks",
    request_body = AiAgentSubAgentTaskCancelBody,
    responses((status = 200, body = RestResponse<AiAgentSubAgentTask>)))]
#[post("/my/ai-agent-session/subagents/tasks/cancel")]
pub async fn cancel_ai_agent_subagent_task(
    connection_map: web::Data<SharedConnectionMap>,
    body: web::Json<AiAgentSubAgentTaskCancelBody>,
) -> Result<HttpResponse, DeskSignalError> {
    let actor_id = SINGLE_ACCOUNT_USER_ID.to_string();
    let Some((root, device_id)) = owner_root(
        &connection_map,
        &actor_id,
        &body.connection,
        body.session.as_deref(),
        body.conversation.as_deref(),
    )
    .await?
    else {
        return Ok(not_accessible());
    };
    let task = crate::agent_subagent_store::SubAgentStore::new(crate::db::get_db().clone())
        .cancel_task_for_owner(
            &root,
            &actor_id,
            &device_id,
            &body.subagent_id,
            &body.task_id,
            body.expected_revision,
        )
        .await
        .map_err(|error| control_failed(error, "The task changed; refresh and retry"))?;
    Ok(HttpResponse::Ok().json(RestResponse::succeed_with_data(task)))
}

#[utoipa::path(tag = TAG, summary = "Delete a subagent",
    request_body = AiAgentSubAgentDeleteBody,
    responses((status = 200, body = RestResponse<bool>)))]
#[post("/my/ai-agent-session/subagents/delete")]
pub async fn delete_ai_agent_subagent(
    connection_map: web::Data<SharedConnectionMap>,
    body: web::Json<AiAgentSubAgentDeleteBody>,
) -> Result<HttpResponse, DeskSignalError> {
    let actor_id = SINGLE_ACCOUNT_USER_ID.to_string();
    let Some((root, device_id)) = owner_root(
        &connection_map,
        &actor_id,
        &body.connection,
        body.session.as_deref(),
        body.conversation.as_deref(),
    )
    .await?
    else {
        return Ok(not_accessible());
    };
    crate::agent_subagent_store::SubAgentStore::new(crate::db::get_db().clone())
        .delete_for_owner(
            &root,
            &actor_id,
            &device_id,
            &body.subagent_id,
            body.expected_version,
        )
        .await
        .map_err(|error| control_failed(error, "The subagent changed; refresh and retry"))?;
    Ok(HttpResponse::Ok().json(RestResponse::succeed_with_data(true)))
}

#[utoipa::path(tag = TAG, summary = "Mark a subagent's ended tasks read up to what was displayed",
    request_body = AiAgentSubAgentReadBody,
    responses((status = 200, body = RestResponse<AiAgentSubAgentSummary>)))]
#[post("/my/ai-agent-session/subagents/read")]
pub async fn mark_ai_agent_subagent_read(
    connection_map: web::Data<SharedConnectionMap>,
    body: web::Json<AiAgentSubAgentReadBody>,
) -> Result<HttpResponse, DeskSignalError> {
    let actor_id = SINGLE_ACCOUNT_USER_ID.to_string();
    let Some((root, device_id)) = owner_root(
        &connection_map,
        &actor_id,
        &body.connection,
        body.session.as_deref(),
        body.conversation.as_deref(),
    )
    .await?
    else {
        return Ok(not_accessible());
    };
    let summary = crate::agent_subagent_store::SubAgentStore::new(crate::db::get_db().clone())
        .mark_read_for_owner(
            &root,
            &actor_id,
            &device_id,
            &body.subagent_id,
            body.through_seq,
        )
        .await
        .map_err(|error| control_failed(error, "Subagent not found or not accessible"))?;
    Ok(HttpResponse::Ok().json(RestResponse::succeed_with_data(summary)))
}
