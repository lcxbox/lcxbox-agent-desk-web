use super::*;
use desk_agent_protocol::visual_evidence::VisualEvidenceFrame;
#[utoipa::path(tag = TAG, params(
    ("session" = String, Query), ("before" = Option<String>, Query)),
    responses((status = 200, body = RestResponse<Vec<VisualEvidenceFrame>>)))]
#[get(
    "/my/ai-agent-session/images",
    wrap = "actix_web::middleware::Compress::default()"
)]
pub async fn list_agent_images(
    query: web::Query<AgentImageQuery>,
) -> Result<HttpResponse, DeskSignalError> {
    let db = crate::db::get_db();
    let actor = SINGLE_ACCOUNT_USER_ID.to_string();
    match crate::agent_image_store::list(db, &query.session, &actor, query.before.as_deref()).await
    {
        Ok(frames) => Ok(HttpResponse::Ok()
            .insert_header(("Cache-Control", "no-store"))
            .json(RestResponse::succeed_with_data(frames))),
        Err(_) => Ok(not_accessible()),
    }
}
pub(super) async fn read_image_on(
    db: &crate::config::connection::DatabaseConnection,
    actor: &str,
    session: &str,
    id: &str,
) -> HttpResponse {
    match crate::agent_attachment_store::read(db, session, actor, id, true).await {
        Ok(part)
            if part.metadata.kind
                == desk_diagnose_core::conversation_attachment::ContentKind::Image
                && part.metadata.availability
                    == desk_diagnose_core::conversation_attachment::Availability::Available =>
        {
            HttpResponse::Ok()
                .insert_header(("Cache-Control", "private, no-store"))
                .insert_header(("X-Content-Type-Options", "nosniff"))
                .content_type(part.metadata.media_type)
                .body(part.content)
        }
        _ => HttpResponse::NotFound().finish(),
    }
}

#[utoipa::path(tag = TAG, params(
    ("session" = String, Query), ("attachment" = String, Query)),
    responses((status = 200, description = "Stored image bytes", content_type = "image/png", body = AgentImageBytes), (status = 404)))]
#[get("/my/ai-agent-session/image")]
pub async fn get_agent_image(
    query: web::Query<AgentImageQuery>,
) -> Result<HttpResponse, DeskSignalError> {
    let db = crate::db::get_db();
    let actor = SINGLE_ACCOUNT_USER_ID.to_string();
    let Some(id) = query.attachment.as_deref() else {
        return Ok(HttpResponse::NotFound().finish());
    };
    Ok(read_image_on(db, &actor, &query.session, id).await)
}
#[utoipa::path(tag = TAG, params(
    ("session" = String, Query), ("attachment" = String, Query)),
    responses((status = 200, body = RestResponse<bool>)))]
#[post("/my/ai-agent-session/image/delete")]
pub async fn delete_agent_image(
    query: web::Query<AgentImageQuery>,
) -> Result<HttpResponse, DeskSignalError> {
    let db = crate::db::get_db();
    let actor = SINGLE_ACCOUNT_USER_ID.to_string();
    let Some(id) = query.attachment.as_deref() else {
        return Ok(not_accessible());
    };
    match crate::agent_image_store::delete(db, &query.session, &actor, id).await {
        Ok(()) => Ok(HttpResponse::Ok().json(RestResponse::succeed_with_data(true))),
        Err(_) => Ok(not_accessible()),
    }
}
