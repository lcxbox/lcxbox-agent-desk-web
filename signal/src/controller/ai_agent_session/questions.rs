//! Owner responses target the exact wait in the original conversation.
use super::*;
use desk_agent_protocol::ai_agent::owner_question::{RespondToOwnerQuestion, valid_answer_text};

/// Decode a response body. The error names only the category and position:
/// the body may carry secrets, so neither the response nor a log repeats it.
fn decode_response(body: &[u8]) -> Result<RespondToOwnerQuestion, String> {
    serde_json::from_slice(body).map_err(|error| {
        format!(
            "Invalid question response ({:?} at line {} column {})",
            error.classify(),
            error.line(),
            error.column()
        )
    })
}

#[utoipa::path(tag = TAG, summary = "Interact with, answer or close the open question in this conversation",
    request_body = RespondToOwnerQuestion,
    responses((status=200, body=RestResponse<String>)))]
#[post("/my/ai-agent-session/questions/respond")]
pub async fn respond_to_owner_question(body: web::Bytes) -> Result<HttpResponse, DeskSignalError> {
    let body = match decode_response(&body) {
        Ok(body) => body,
        Err(message) => {
            return Ok(HttpResponse::Ok().json(RestResponse::<()>::failed(
                DeskErrorCode::INVALID_PARAMS,
                message,
            )));
        }
    };
    if [&body.session, &body.wait_id, &body.client_request_id]
        .into_iter()
        .any(|id| desk_agent_data_store::schedule::key(id).is_err())
    {
        return Ok(HttpResponse::Ok().json(RestResponse::failed(
            DeskErrorCode::INVALID_PARAMS,
            "Invalid question identifier".to_owned(),
        )));
    }
    // The typed texts must already satisfy the answer rule before any secret
    // in them is stored.
    if body
        .action
        .texts()
        .into_iter()
        .any(|text| !valid_answer_text(text))
    {
        return Ok(HttpResponse::Ok().json(RestResponse::failed(
            DeskErrorCode::INVALID_PARAMS,
            "provide a nonblank answer of at most 1024 characters".to_owned(),
        )));
    }
    let actor = SINGLE_ACCOUNT_USER_ID.to_string();
    let db = crate::db::get_db();
    let (action, entered_secret_refs) = match crate::agent_secrets::prepare_answer(
        db,
        &actor,
        &body.wait_id,
        &body.client_request_id,
        body.action,
    )
    .await
    {
        Ok(prepared) => prepared,
        Err(refused) => {
            return Ok(HttpResponse::Ok().json(RestResponse::failed(
                refused.code,
                refused.message.to_owned(),
            )));
        }
    };
    let outcome = crate::decision_resume::settle_answer(
        db,
        &actor,
        &body.session,
        &body.wait_id,
        Some((&body.client_request_id, &action)),
        &entered_secret_refs,
    )
    .await;
    Ok(HttpResponse::Ok().json(match outcome {
        Ok(status) => RestResponse::succeed_with_data(status),
        Err(_) => RestResponse::failed_with_data(
            DeskErrorCode::PRECONDITION_FAILED,
            Some("This question changed. Refresh the conversation.".to_owned()),
            None,
        ),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_malformed_body_never_echoes_its_values() {
        let body = br#"{"session":"s","waitId":"w","clientRequestId":"c","action":{"kind":"reply","text":"x","secret_inputs":"sk-private-value"}}"#;
        let error = decode_response(body).unwrap_err();
        assert!(!error.contains("sk-private-value"), "{error}");
        assert!(error.contains("line 1"));
        let error = decode_response(br#"{"session": "sk-private-value""#).unwrap_err();
        assert!(!error.contains("sk-private-value"), "{error}");
    }
}
