//! Mounted under the same owner-authenticated scope as model settings.
use crate::{
    error::DeskSignalError,
    redaction_rules_config::{self, WriteError},
};
use actix_web::{HttpResponse, get, put, web};
use desk_signal_facade::redaction_rules::{
    RedactionRulesDto, RedactionRulesUpdateDto, UpdateRedactionRulesRequest,
};
use desk_utils::{error::DeskErrorCode, rest::RestResponse};

fn db() -> Result<&'static crate::config::connection::DatabaseConnection, DeskSignalError> {
    crate::db::try_get_db().ok_or_else(|| {
        DeskSignalError::new_custom_error(
            DeskErrorCode::PRECONDITION_FAILED,
            "central configuration is unavailable",
        )
    })
}

fn respond<T: serde::Serialize + utoipa::ToSchema>(body: RestResponse<T>) -> HttpResponse {
    HttpResponse::Ok()
        .insert_header(("Cache-Control", "no-store"))
        .json(body)
}

#[utoipa::path(tag = "RedactionRulesAdmin", responses((status = 200, body = RestResponse<RedactionRulesDto>)))]
#[get("/admin/system/redaction-rules")]
pub async fn get_redaction_rules() -> Result<HttpResponse, DeskSignalError> {
    let config = redaction_rules_config::read(db()?).await;
    Ok(respond(RestResponse::succeed_with_data(
        RedactionRulesDto::from(&config),
    )))
}

#[utoipa::path(tag = "RedactionRulesAdmin", request_body = UpdateRedactionRulesRequest, responses((status = 200, body = RestResponse<RedactionRulesUpdateDto>)))]
#[put("/admin/system/redaction-rules")]
pub async fn update_redaction_rules(
    body: web::Json<UpdateRedactionRulesRequest>,
) -> Result<HttpResponse, DeskSignalError> {
    Ok(respond(
        match redaction_rules_config::update(db()?, &body).await {
            Ok((config, compiled)) => {
                desk_diagnose_core::redaction::custom::INSTALLED.install(compiled);
                RestResponse::succeed_with_data(RedactionRulesUpdateDto {
                    rules: Some(RedactionRulesDto::from(&config)),
                    invalid_rule: None,
                })
            }
            Err(WriteError::Invalid(error)) => RestResponse::failed_with_data(
                DeskErrorCode::INVALID_PARAMS,
                Some("A credential rule is invalid".into()),
                Some(RedactionRulesUpdateDto {
                    rules: None,
                    invalid_rule: Some(error.into()),
                }),
            ),
            Err(WriteError::Conflict) => RestResponse::failed_with_data(
                DeskErrorCode::REVISION_CONFLICT,
                Some("Credential rules changed; reload before retrying".into()),
                None,
            ),
            Err(WriteError::Storage(_)) => RestResponse::failed_with_data(
                DeskErrorCode::SYSTEM_ERROR,
                Some("Credential rules could not be saved".into()),
                None,
            ),
        },
    ))
}
