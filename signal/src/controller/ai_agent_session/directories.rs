//! Original-session directory decisions; parent input changes cannot retarget a child.
use super::*;

#[utoipa::path(tag = TAG, summary = "Select, approve, deny or revoke an original session directory",
    request_body = AiAgentDirectoryControlBody, responses((status = 200, body = RestResponse<bool>)))]
#[post("/my/ai-agent-session/directory-control")]
pub async fn control_ai_agent_directory(
    connection_map: web::Data<SharedConnectionMap>,
    body: web::Json<AiAgentDirectoryControlBody>,
) -> Result<HttpResponse, DeskSignalError> {
    let actor = SINGLE_ACCOUNT_USER_ID.to_string();
    let db = crate::db::get_db();
    let store = SignalAgentSessionStore::new(db.clone());
    let body = body.into_inner();
    let Some((run, device)) = recovery::resolve(
        &store,
        &connection_map,
        &actor,
        &body.connection,
        Some(&body.session),
        None,
    )
    .await?
    else {
        return Ok(not_accessible());
    };
    let snapshot = store
        .read_agent_snapshot_for_subject(&run, &actor, &device)
        .await
        .map_err(|_| {
            DeskSignalError::new_custom_error(
                DeskErrorCode::PERMISSION_ERROR,
                "Directory request not found or not accessible",
            )
        })?
        .ok_or_else(|| {
            DeskSignalError::new_custom_error(
                DeskErrorCode::PERMISSION_ERROR,
                "Directory request not found or not accessible",
            )
        })?
        .session;
    let selector = if snapshot.subagents.subagent_id.is_some() {
        run.clone()
    } else {
        snapshot.client_conversation_id.ok_or_else(|| {
            DeskSignalError::new_custom_error(
                DeskErrorCode::PRECONDITION_FAILED,
                "Directory request has no owner context",
            )
        })?
    };
    let update = desk_agent_protocol::ai_agent::AiAgentObjectContextUpdate {
        conversation_target: desk_agent_protocol::ai_agent::AiAgentConversationTarget::FixedDevice,
        conversation_id: selector.clone(),
        client_request_id: body.client_request_id,
        operation: body.operation.into(),
    };
    update.validate().map_err(|_| {
        DeskSignalError::new_custom_error(
            DeskErrorCode::PRECONDITION_FAILED,
            "Invalid directory control",
        )
    })?;
    let subject = desk_diagnose_core::file_scope::FileScopeSubject {
        actor_id: actor,
        device_id: device,
        conversation_id: run,
    };
    let event_store = SignalAgentSessionStore::new(db.clone()).with_client_metadata(
        Some(selector),
        desk_diagnose_core::session::AgentSessionSurface::AiAgent,
    );
    let mutation =
        if let desk_agent_protocol::ai_agent::AiAgentObjectContextOperation::SelectDirectory {
            path,
            ..
        } = &update.operation
        {
            use desk_diagnose_core::file_scope::transaction;
            if let Some(receipt) = event_store
                .read_file_scope_receipt(
                    &subject,
                    &update.conversation_id,
                    &update.client_request_id,
                )
                .await
                .map_err(|_| {
                    DeskSignalError::new_custom_error(
                        DeskErrorCode::PRECONDITION_FAILED,
                        "Directory request changed",
                    )
                })?
            {
                transaction::match_owner_selection(&receipt, &update, &subject).map_err(|_| {
                    DeskSignalError::new_custom_error(
                        DeskErrorCode::PRECONDITION_FAILED,
                        "Directory selection conflicts with its original request",
                    )
                })?;
                return Ok(
                    HttpResponse::Ok().json(RestResponse::succeed_with_data(receipt.changed))
                );
            }
            let resolved = match crate::remote_tool_edge::directory::resolve_candidate(
                &connection_map,
                &body.connection,
                &subject.actor_id,
                &subject.device_id,
                &path.as_str().into(),
            )
            .await
            {
                Ok(value) => value,
                Err(error) => return directory_resolution_failure(error),
            };
            transaction::owner_selection(&update, subject, resolved).map_err(|_| {
                DeskSignalError::new_custom_error(
                    DeskErrorCode::PRECONDITION_FAILED,
                    "Invalid directory selection",
                )
            })?
        } else {
            desk_diagnose_core::file_scope::transaction::from_owner_decision(&update, subject)
                .ok_or_else(|| {
                    DeskSignalError::new_custom_error(
                        DeskErrorCode::PRECONDITION_FAILED,
                        "Invalid directory control",
                    )
                })?
        };
    let receipt = event_store
        .update_file_scope(&mutation, desk_agent_data_store::datetime::utc_now())
        .await
        .map_err(|_| {
            DeskSignalError::new_custom_error(
                DeskErrorCode::PRECONDITION_FAILED,
                "Directory request or source changed; refresh and retry",
            )
        })?;
    Ok(HttpResponse::Ok().json(RestResponse::succeed_with_data(receipt.changed)))
}

fn directory_resolution_failure(
    error: desk_agent_protocol::AgentError,
) -> Result<HttpResponse, DeskSignalError> {
    match desk_diagnose_core::device_privacy_prompt::directory_message(error.error_code) {
        Some(message) => Ok(HttpResponse::Ok().json(RestResponse::failed(
            DeskErrorCode::PRECONDITION_FAILED,
            message.owner.into(),
        ))),
        None => Err(DeskSignalError::new_custom_error(
            DeskErrorCode::PRECONDITION_FAILED,
            "Directory target unavailable or candidate changed",
        )),
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use actix_web::ResponseError;

    #[actix_web::test]
    async fn directory_privacy_rest_response_has_the_fixed_owner_message() {
        for code in [
            DeskErrorCode::MAC_PRIVACY_PROMPT_PENDING,
            DeskErrorCode::MAC_PRIVACY_ACCESS_DENIED,
        ] {
            let error = desk_agent_protocol::AgentError {
                kind: desk_agent_protocol::AgentErrorKind::PermissionDenied,
                message: "device detail".into(),
                retryable: false,
                safe_for_model: true,
                error_code: Some(code.code()),
            };
            let response =
                directory_resolution_failure(error).unwrap_or_else(|e| e.error_response());
            assert_eq!(response.status(), actix_web::http::StatusCode::OK);
            let bytes = actix_web::body::to_bytes(response.into_body())
                .await
                .unwrap();
            let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(body["success"], false);
            assert_eq!(body["code"], DeskErrorCode::PRECONDITION_FAILED.code());
            assert_eq!(
                body["message"],
                desk_diagnose_core::device_privacy_prompt::directory_message(Some(code.code()))
                    .unwrap()
                    .owner
            );
        }
    }
}
