//! The owner's view of the secrets entered in one conversation: kinds and
//! times only, never values.
use super::*;
use crate::entity::agent_session;
use sea_orm::{ColumnTrait, EntityTrait, PaginatorTrait, QueryFilter};

/// Whether `actor` owns the conversation `session_id`.
async fn owns(
    db: &crate::config::connection::DatabaseConnection,
    actor: &str,
    session_id: &str,
) -> Result<bool, sea_orm::DbErr> {
    Ok(agent_session::Entity::find()
        .filter(agent_session::Column::ConversationId.eq(session_id))
        .filter(agent_session::Column::ActorId.eq(actor))
        .count(db)
        .await?
        == 1)
}

fn unavailable() -> HttpResponse {
    HttpResponse::Ok().json(RestResponse::<()>::failed(
        DeskErrorCode::SYSTEM_ERROR,
        "Conversation secrets are unavailable".to_owned(),
    ))
}

/// The bound secrets of a conversation `actor` owns.
async fn list(
    db: &crate::config::connection::DatabaseConnection,
    actor: &str,
    session_id: &str,
) -> HttpResponse {
    match owns(db, actor, session_id).await {
        Ok(true) => {}
        Ok(false) => return not_accessible(),
        Err(_) => return unavailable(),
    }
    match desk_agent_data_store::secret_store::list_for_scope(db, actor, session_id).await {
        Ok(secrets) => HttpResponse::Ok()
            .insert_header(("Cache-Control", "no-store"))
            .json(RestResponse::succeed_with_data(
                secrets
                    .into_iter()
                    .map(|secret| AgentSecretView {
                        secret_ref: secret.secret_ref,
                        kind: secret.kind,
                        created_at: secret.created_at,
                    })
                    .collect::<Vec<_>>(),
            )),
        Err(_) => unavailable(),
    }
}

/// Delete one secret of a conversation `actor` owns.
async fn delete(
    db: &crate::config::connection::DatabaseConnection,
    actor: &str,
    body: &DeleteAgentSecret,
) -> HttpResponse {
    match owns(db, actor, &body.session_id).await {
        Ok(true) => {}
        Ok(false) => return not_accessible(),
        Err(_) => return unavailable(),
    }
    match desk_agent_data_store::secret_store::delete_secret(
        db,
        actor,
        &body.session_id,
        &body.secret_ref,
    )
    .await
    {
        Ok(true) => HttpResponse::Ok().json(RestResponse::succeed_with_data(true)),
        Ok(false) => HttpResponse::Ok().json(RestResponse::<()>::failed(
            DeskErrorCode::AI_SECRET_NOT_FOUND,
            "The secret does not exist or was already deleted".to_owned(),
        )),
        Err(_) => unavailable(),
    }
}

#[utoipa::path(tag = TAG, summary = "List the secrets entered in one owner conversation",
    params(AgentSecretQuery),
    responses((status = 200, body = RestResponse<Vec<AgentSecretView>>)))]
#[get("/my/ai-agent-session/secrets")]
pub async fn list_ai_agent_secrets(
    query: web::Query<AgentSecretQuery>,
) -> Result<HttpResponse, DeskSignalError> {
    let actor = SINGLE_ACCOUNT_USER_ID.to_string();
    Ok(list(crate::db::get_db(), &actor, &query.session_id).await)
}

#[utoipa::path(tag = TAG, summary = "Delete one secret entered in an owner conversation",
    request_body = DeleteAgentSecret,
    responses((status = 200, body = RestResponse<bool>)))]
#[post("/my/ai-agent-session/secrets/delete")]
pub async fn delete_ai_agent_secret(
    body: web::Json<DeleteAgentSecret>,
) -> Result<HttpResponse, DeskSignalError> {
    let actor = SINGLE_ACCOUNT_USER_ID.to_string();
    Ok(delete(crate::db::get_db(), &actor, &body).await)
}

#[cfg(test)]
mod tests;
