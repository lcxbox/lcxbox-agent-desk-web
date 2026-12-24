use super::*;
use desk_agent_data_store::{AgentStoreError, main_request};
use desk_diagnose_core::subagent::valid_id;

#[utoipa::path(
    tag = TAG,
    summary = "Read agent queue entries or an individual durable receipt",
    params(
        ("connection" = Option<String>, Query, description = "Device connection for an original conversation intent"),
        ("conversation" = Option<String>, Query, description = "Client conversation intent"),
        ("session" = Option<String>, Query, description = "Opaque agent session id"),
        ("clientMessageId" = Option<String>, Query, description = "Original owner message id, mutually exclusive with request"),
        ("request" = Option<String>, Query, description = "Durable request id"),
    ),
    responses((status = 200, body = RestResponse<AiAgentMainRequestsDto>)),
)]
#[get("/my/ai-agent-session/requests")]
pub async fn list_ai_agent_main_requests(
    connection_map: web::Data<SharedConnectionMap>,
    query: web::Query<AiAgentMainRequestQuery>,
) -> Result<HttpResponse, DeskSignalError> {
    if !query.valid_request_selector() {
        return Ok(not_accessible());
    }
    let db = crate::db::get_db();
    let actor = SINGLE_ACCOUNT_USER_ID.to_string();
    use AiAgentSnapshotSelection::{DeviceIntent, PersonalIntent, Saved};
    let session_id = match query.session_selector() {
        Some(Saved { session }) => session.to_owned(),
        Some(PersonalIntent { conversation }) => {
            derive_agent_conversation_key(&actor, AgentConversationScope::Personal, conversation)
        }
        Some(DeviceIntent {
            connection,
            conversation,
        }) => {
            let Some((id, _)) = recovery::resolve(
                &SignalAgentSessionStore::new(db.clone()),
                &connection_map,
                &actor,
                connection,
                None,
                Some(conversation),
            )
            .await?
            else {
                return Ok(not_accessible());
            };
            id
        }
        _ => return Ok(not_accessible()),
    };
    let original = query
        .client_message_id
        .as_deref()
        .map(|id| main_request::owner_request_id(&actor, &session_id, id));
    response(
        main_request::receipts(
            db,
            &actor,
            &session_id,
            query.request.as_deref().or(original.as_deref()),
        )
        .await
        .map(|items| AiAgentMainRequestsDto { session_id, items }),
    )
}

#[utoipa::path(
    tag = TAG,
    summary = "Apply a queued owner message to the current work",
    request_body = AiAgentMainRequestSteerBody,
    responses((status = 200, body = RestResponse<MainRequestReceipt>)),
)]
#[post("/my/ai-agent-session/requests/steer")]
pub async fn steer_ai_agent_main_request(
    connection_map: web::Data<SharedConnectionMap>,
    body: web::Json<AiAgentMainRequestSteerBody>,
) -> Result<HttpResponse, DeskSignalError> {
    if !valid_id(&body.session) || !valid_id(&body.request_id) {
        return Ok(not_accessible());
    }
    let actor = SINGLE_ACCOUNT_USER_ID.to_string();
    let db = crate::db::get_db().clone();
    use crate::agent_run_event_store::{AppendUserFollowupParams, SignalAgentRunEventStore};
    use desk_diagnose_core::model_message_labels::model_bound_user_message;
    let rejected = |reason: &str| {
        log::warn!(
            "agent promotion request={} rejected reason={reason} expected_phase={}",
            body.request_id,
            body.expected.phase_version
        );
    };
    let stale = || AgentStoreError::Stale {
        current_revision: body.expected.input_revision,
    };
    let read_receipt = || async {
        let receipt = main_request::receipts(&db, &actor, &body.session, Some(&body.request_id))
            .await?
            .pop()
            .ok_or(AgentStoreError::Inaccessible)?;
        if receipt.steer_target.as_ref() != Some(&body.expected) {
            if receipt.steer_target.is_some() {
                rejected("receipt_target_changed");
            }
            return Err(stale());
        }
        log::info!(
            "agent promotion request={} confirmed expected_phase={} input_revision={:?}",
            body.request_id,
            body.expected.phase_version,
            receipt.input_revision
        );
        Ok(receipt)
    };
    let row = match main_request::load(&db, &actor, &body.session, &body.request_id).await {
        Ok(Some(row)) => row,
        Ok(None) => {
            rejected("unavailable");
            return Ok(not_accessible());
        }
        Err(e) => {
            rejected("load_failed");
            return response::<MainRequestReceipt>(Err(e));
        }
    };
    if row.steer_target_json.is_some() {
        return response(read_receipt().await);
    }
    if !main_request::steering::can_promote(&row, jiff::Timestamp::now().as_millisecond()) {
        rejected("not_queued_or_due");
        return response::<MainRequestReceipt>(Err(stale()));
    }
    let Ok(frozen) = main_request::FrozenRequestInput::decode(&row) else {
        rejected("input_unavailable");
        return Ok(not_accessible());
    };
    if frozen.issue_source.is_some()
        || SignalAgentSessionStore::new(db.clone())
            .recovery_device(&body.session, &actor)
            .await
            .ok()
            .flatten()
            .as_ref()
            != Some(&frozen.device_id)
    {
        rejected("source_or_device_changed");
        return Ok(not_accessible());
    }
    let Ok(Some(snapshot)) = SignalAgentSessionStore::new(db.clone())
        .read_snapshot_for_subject(&body.session, &actor, &frozen.device_id)
        .await
    else {
        rejected("session_unavailable");
        return Ok(not_accessible());
    };
    let ask = frozen.ask;
    if !ask.upload_ids.is_empty() {
        let has_images = desk_agent_data_store::upload_store::has_image_uploads(
            &db,
            &actor,
            &ask.upload_ids,
            Some(&body.request_id),
        )
        .await
        .map_err(|error| {
            DeskSignalError::new_custom_error(DeskErrorCode::SYSTEM_ERROR, &error.to_string())
        })?;
        if has_images {
            let config = crate::model_provider::load(&db).await.map_err(|error| {
                DeskSignalError::new_custom_error(DeskErrorCode::SYSTEM_ERROR, &error.to_string())
            })?;
            if !config.supports_image_input {
                return Ok(HttpResponse::Ok().json(RestResponse::<()>::failed(
                    DeskErrorCode::AI_MODEL_IMAGE_INPUT_UNSUPPORTED,
                    "The selected AI model does not support image input.".into(),
                )));
            }
        }
    }
    let verified_device_uploads = if !ask.device_uploads.is_empty() {
        match crate::agent_run_event_store::device_uploads::verify_device_uploads(
            &db,
            connection_map.as_ref(),
            &actor,
            &frozen.device_id,
            &ask.target_refs,
            ask.conversation_id.as_deref(),
            &ask.device_uploads,
        )
        .await
        {
            Ok(verified) => verified,
            Err(error) => {
                let code = error
                    .error_code
                    .map(DeskErrorCode::from_wire)
                    .unwrap_or(DeskErrorCode::PRECONDITION_FAILED);
                return Ok(HttpResponse::Ok().json(RestResponse::<()>::failed(code, error.message)));
            }
        }
    } else {
        Vec::new()
    };
    let Ok(message) = model_bound_user_message(
        ask.client_message_id.clone(),
        ask.question,
        frozen.destination,
    ) else {
        rejected("invalid_message");
        return Ok(not_accessible());
    };
    let input = Box::new(AppendUserFollowupParams {
        event_id: ask.client_message_id,
        surface: desk_diagnose_core::session::AgentSessionSurface::AiAgent,
        client_timezone: ask.client_timezone,
        temporary_conversation: ask.temporary_conversation,
        run_id: body.session.clone(),
        actor_id: actor.clone(),
        device_id: frozen.device_id,
        target_refs: ask.target_refs,
        client_conversation_id: ask.conversation_id,
        policy_revision: desk_diagnose_core::agent_policy::PERSONAL_AGENT_POLICY_REVISION,
        current_scope: snapshot.scope_snapshot,
        read_context: Some(frozen.reads),
        message,
        created_at: jiff::Timestamp::now().to_string(),
        entered_secret_refs: Vec::new(),
        upload_ids: ask.upload_ids,
        explicit_skills: ask.explicit_skills,
        device_upload_inputs: ask.device_uploads,
        verified_device_uploads,
    });
    let store = SignalAgentRunEventStore::new(db.clone());
    let admission = main_request::OwnerAdmission::Promote {
        request_id: &body.request_id,
        expected: &body.expected,
    };
    let applied =
        desk_diagnose_core::future::boxed(|| store.admit_user_input(&input, None, admission)).await;
    if let Err(error) = applied {
        if let Ok(receipt) = read_receipt().await {
            return response(Ok(receipt));
        }
        log::warn!(
            "agent promotion request={} rejected reason=admission kind={:?} expected_phase={} snapshot_phase={:?}",
            body.request_id,
            error.kind,
            body.expected.phase_version,
            snapshot
                .steer_target
                .as_ref()
                .map(|target| target.phase_version)
        );
        return Ok(HttpResponse::Ok().json(RestResponse::<()>::failed(
            DeskErrorCode::PRECONDITION_FAILED,
            error.message,
        )));
    }
    response(read_receipt().await)
}

#[utoipa::path(
    tag = TAG,
    summary = "Cancel a queued agent request",
    request_body = AiAgentMainRequestCancelBody,
    responses((status = 200, body = RestResponse<MainRequestReceipt>)),
)]
#[post("/my/ai-agent-session/requests/cancel")]
pub async fn cancel_ai_agent_main_request(
    connection_map: web::Data<SharedConnectionMap>,
    body: web::Json<AiAgentMainRequestCancelBody>,
) -> Result<HttpResponse, DeskSignalError> {
    if !valid_id(&body.session) || !valid_id(&body.request_id) {
        return Ok(not_accessible());
    }
    let actor = SINGLE_ACCOUNT_USER_ID.to_string();
    let txn = crate::db::begin_write(
        crate::db::get_db(),
        crate::entity::agent_main_request::Entity,
    )
    .await?;
    let release =
        main_request::queued_terminal_selection(&txn, &actor, &body.session, &body.request_id)
            .await;
    let result = main_request::cancel_owner_request(
        &txn,
        &actor,
        &body.session,
        &body.request_id,
        jiff::Timestamp::now().as_millisecond(),
    )
    .await;
    if result.is_ok() {
        txn.commit().await?;
    } else {
        txn.rollback().await?;
    }
    if result.is_ok()
        && let Some((device, selection)) = release
    {
        let connection = connection_map
            .read()
            .await
            .current_oss_server(&device)
            .map(|state| state.model.connection_id.clone());
        if let Some(connection) = connection {
            let _ = crate::remote_tool_edge::directory::terminal_selection(
                &connection_map,
                &connection,
                &actor,
                &device,
                selection,
            )
            .await;
        }
    }
    response(result)
}

#[utoipa::path(
    tag = TAG,
    summary = "Resume agent queue processing after a main stop",
    request_body = AiAgentMainRequestResumeBody,
    responses((status = 200, body = RestResponse<AiAgentMainRequestResumeDto>)),
)]
#[post("/my/ai-agent-session/requests/resume")]
pub async fn resume_ai_agent_main_requests(
    body: web::Json<AiAgentMainRequestResumeBody>,
) -> Result<HttpResponse, DeskSignalError> {
    if !valid_id(&body.session) {
        return Ok(not_accessible());
    }
    let actor = SINGLE_ACCOUNT_USER_ID.to_string();
    let db = crate::db::get_db().clone();
    let Some(device) = SignalAgentSessionStore::new(db.clone())
        .recovery_device(&body.session, &actor)
        .await
        .ok()
        .flatten()
    else {
        return Ok(not_accessible());
    };
    let control_revision = crate::agent_subagent_store::SubAgentStore::new(db)
        .resume_main_queue_for_owner(
            &body.session,
            &actor,
            &device,
            body.expected_control_revision,
        )
        .await
        .map_err(|_| {
            DeskSignalError::new_custom_error(
                DeskErrorCode::PRECONDITION_FAILED,
                "Conversation changed; refresh before resuming",
            )
        })?;
    response(Ok(AiAgentMainRequestResumeDto { control_revision }))
}

fn response<T: serde::Serialize + utoipa::ToSchema>(
    result: Result<T, AgentStoreError>,
) -> Result<HttpResponse, DeskSignalError> {
    Ok(match result {
        Ok(value) => HttpResponse::Ok().json(RestResponse::succeed_with_data(value)),
        Err(AgentStoreError::Backend(error)) => return Err(error.into()),
        Err(AgentStoreError::Stale { .. }) => HttpResponse::Ok().json(RestResponse::<()>::failed(
            DeskErrorCode::PRECONDITION_FAILED,
            "The agent request has already left the queue".into(),
        )),
        Err(_) => not_accessible(),
    })
}
