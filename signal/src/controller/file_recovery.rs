//! Cookie-owner management of edge backups; no backup bytes enter the database.
use crate::{
    control_authorizer::SINGLE_ACCOUNT_USER_ID, entity::agent_session, error::DeskSignalError,
};
use actix_web::{HttpResponse, get, http::header, post, web};
use desk_agent_protocol::file_recovery::*;
use desk_signal_facade::{
    controller::file_recovery::*,
    model::{auth_context::AuthKind, connection::SharedConnectionMap, signal::RemoteDeskTypeEnum},
    service::file_recovery::{
        ExportError, FetchChunk, StillAllowed, request_authorized, start_export,
    },
};
use desk_utils::{error::DeskErrorCode, rest::RestResponse};
use futures_util::StreamExt as _;
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
fn unavailable() -> DeskSignalError {
    DeskSignalError::new_custom_error(
        DeskErrorCode::PRECONDITION_FAILED,
        "File recovery is unavailable; refresh the device and conversation state",
    )
}

#[utoipa::path(tag = "FileRecovery", summary = "List pending backup cleanup after conversation deletion",
    params(("after" = Option<String>, Query)), responses((status = 200, body = RestResponse<FileRecoveryCleanupPage>)))]
#[get("/my/device-file-recovery/cleanup-status")]
pub async fn list_file_recovery_cleanup(
    query: web::Query<FileRecoveryCleanupQuery>,
) -> Result<HttpResponse, DeskSignalError> {
    if query.after.as_ref().is_some_and(|v| v.len() > 512) {
        return Err(unavailable());
    }
    let mut rows = crate::file_recovery_cleanup_store::FileRecoveryCleanupStore::new(
        crate::db::get_db().clone(),
    )
    .pending_for_actor(&SINGLE_ACCOUNT_USER_ID.to_string(), query.after.as_deref())
    .await?;
    let more = rows.len() > 100;
    rows.truncate(100);
    let next_cursor = more.then(|| rows.last().unwrap().conversation_id.clone());
    let records = rows
        .into_iter()
        .map(|row| FileRecoveryCleanupStatus {
            conversation_id: row.conversation_id,
            created_at_unix_ms: row.created_at_unix_ms,
            next_attempt_at_unix_ms: row.next_attempt_at_unix_ms,
            attempts: row.attempts,
            reason: cleanup_reason(row.last_error.as_deref()),
        })
        .collect();
    Ok(HttpResponse::Ok()
        .insert_header((header::CACHE_CONTROL, "no-store"))
        .json(RestResponse::succeed_with_data(FileRecoveryCleanupPage {
            records,
            next_cursor,
        })))
}
/// The device id behind an authenticated device connection, if it is still connected.
async fn audience(connections: &SharedConnectionMap, id: &str) -> Option<String> {
    let map = connections.read().await;
    let target = map.get(id)?;
    if target.auth_context.auth_kind != AuthKind::TokenAuth
        || target.auth_context.remote_desk_type != RemoteDeskTypeEnum::Server
    {
        return None;
    }
    target.client_id.clone().filter(|v| !v.is_empty())
}

#[utoipa::path(tag = "FileRecovery", summary = "Retry pending backup cleanup",
    request_body = FileRecoveryCleanupRetryBody, responses((status = 200, body = RestResponse<FileRecoveryCleanupRetryResult>)))]
#[post("/my/device-file-recovery/cleanup-retry")]
pub async fn retry_file_recovery_cleanup(
    body: web::Json<FileRecoveryCleanupRetryBody>,
) -> Result<HttpResponse, DeskSignalError> {
    if body.conversation_id.is_empty() || body.conversation_id.len() > 512 {
        return Err(unavailable());
    }
    let scheduled = crate::file_recovery_cleanup_store::FileRecoveryCleanupStore::new(
        crate::db::get_db().clone(),
    )
    .request_retry(
        &SINGLE_ACCOUNT_USER_ID.to_string(),
        &body.conversation_id,
        jiff::Timestamp::now().as_millisecond(),
    )
    .await?;
    if scheduled {
        crate::file_recovery_dispatch::notify();
    }
    Ok(HttpResponse::Ok()
        .insert_header((header::CACHE_CONTROL, "no-store"))
        .json(RestResponse::succeed_with_data(
            FileRecoveryCleanupRetryResult { scheduled },
        )))
}
/// The owner's existing conversations among `ids` that may hold backups on
/// `device`, with their titles: the ones bound to it and multi-device
/// conversations (no bound device), matching the conversations the recovery
/// scope registration admits.
async fn live_conversations(
    db: &crate::config::connection::DatabaseConnection,
    device: &str,
    ids: Vec<String>,
) -> Result<std::collections::HashMap<String, Option<String>>, DeskSignalError> {
    use sea_orm::QuerySelect;
    if ids.is_empty() {
        return Ok(Default::default());
    }
    Ok(agent_session::Entity::find()
        .select_only()
        .columns([
            agent_session::Column::ConversationId,
            agent_session::Column::Title,
        ])
        .filter(agent_session::Column::ActorId.eq(SINGLE_ACCOUNT_USER_ID.to_string()))
        .filter(
            sea_orm::Condition::any()
                .add(agent_session::Column::DeviceId.eq(device))
                .add(agent_session::Column::DeviceId.eq("")),
        )
        .filter(agent_session::Column::ConversationId.is_in(ids))
        .into_tuple::<(String, Option<String>)>()
        .all(&db.read())
        .await?
        .into_iter()
        .collect())
}
#[utoipa::path(tag = "FileRecovery", summary = "Manage the owner's device file backups",
    request_body = FileRecoveryManagementBody, responses((status = 200, body = RestResponse<FileRecoveryManageData>)))]
#[post("/my/device-file-recovery/manage")]
pub async fn manage_device_file_recovery(
    connections: web::Data<SharedConnectionMap>,
    body: web::Json<FileRecoveryManagementBody>,
) -> HttpResponse {
    manage_response(manage(crate::db::get_db(), &connections, body.into_inner()).await)
}

/// The conversation store could not be read; the request may be retried.
fn store_failure(error: DeskSignalError) -> ManageFailure {
    log::warn!("File recovery conversation check failed: {error}");
    ManageFailure::new(DeskErrorCode::SYSTEM_ERROR, FileRecoveryFailure::Busy)
}

async fn manage(
    db: &crate::config::connection::DatabaseConnection,
    connections: &SharedConnectionMap,
    body: FileRecoveryManagementBody,
) -> Result<FileRecoveryReply, ManageFailure> {
    if matches!(
        body.request.command,
        FileRecoveryCommand::InputSnapshot { .. }
            | FileRecoveryCommand::DeleteConversation { .. }
            | FileRecoveryCommand::Export { .. }
    ) {
        return Err(ManageFailure::precondition(
            FileRecoveryFailure::InvalidRequest,
        ));
    }
    let device =
        audience(connections, &body.connection)
            .await
            .ok_or(ManageFailure::precondition(
                FileRecoveryFailure::WorkerUnavailable,
            ))?;
    let conversation = body.request.command.conversation_id().map(str::to_owned);
    if let Some(id) = &conversation {
        ensure_live(db, &device, id).await?;
    }
    let mut reply = ManageFailure::check_reply(
        request_authorized(
            connections,
            &body.connection,
            SINGLE_ACCOUNT_USER_ID,
            None,
            body.request,
        )
        .await?,
    )?;
    match &mut reply.outcome {
        FileRecoveryOutcome::Page { page } => {
            let live = live_conversations(
                db,
                &device,
                page.records
                    .iter()
                    .chain(page.oldest_pending_record.iter())
                    .map(|r| r.conversation_id.clone())
                    .collect(),
            )
            .await
            .map_err(store_failure)?;
            page.records
                .retain(|r| live.contains_key(&r.conversation_id));
            if page
                .oldest_pending_record
                .as_ref()
                .is_some_and(|record| !live.contains_key(&record.conversation_id))
            {
                page.oldest_pending_record = None;
                page.oldest_pending_at_unix_ms = None;
            }
            for record in page
                .records
                .iter_mut()
                .chain(page.oldest_pending_record.iter_mut())
            {
                record.conversation_title = live[&record.conversation_id].clone();
            }
        }
        // File lists and contents leave only while their conversation exists;
        // it may have been deleted while the device read them.
        FileRecoveryOutcome::Entries { .. } | FileRecoveryOutcome::EntryDiff { .. } => {
            if let Some(id) = &conversation {
                ensure_live(db, &device, id).await?;
            }
        }
        _ => (),
    }
    Ok(reply)
}

/// Refuse a request or reply for a conversation that no longer exists.
async fn ensure_live(
    db: &crate::config::connection::DatabaseConnection,
    device: &str,
    conversation: &str,
) -> Result<(), ManageFailure> {
    if live_conversations(db, device, vec![conversation.to_owned()])
        .await
        .map_err(store_failure)?
        .contains_key(conversation)
    {
        Ok(())
    } else {
        Err(ManageFailure::precondition(
            FileRecoveryFailure::MaterialUnavailable,
        ))
    }
}
#[utoipa::path(tag = "FileRecovery", summary = "Export an existing conversation's file backup",
    request_body = FileRecoveryDownloadBody,
    responses((status = 200, content_type = "application/zip", body = Vec<u8>)))]
#[post("/my/device-file-recovery/export")]
pub async fn export_device_file_recovery(
    connections: web::Data<SharedConnectionMap>,
    body: web::Json<FileRecoveryDownloadBody>,
) -> Result<HttpResponse, DeskSignalError> {
    let body = body.into_inner();
    let device = audience(&connections, &body.connection)
        .await
        .ok_or_else(unavailable)?;
    if !live_conversations(
        crate::db::get_db(),
        &device,
        vec![body.conversation_id.clone()],
    )
    .await?
    .contains_key(&body.conversation_id)
    {
        return Err(unavailable());
    }
    let connections = connections.into_inner();
    let fetch: FetchChunk = {
        let connections = connections.clone();
        let body = body.clone();
        Box::new(move |offset| {
            let connections = connections.clone();
            let body = body.clone();
            Box::pin(async move {
                request_authorized(
                    &connections,
                    &body.connection,
                    SINGLE_ACCOUNT_USER_ID,
                    None,
                    FileRecoveryRequest {
                        expected_authority: body.expected_authority,
                        expected_os_user: body.expected_os_user,
                        command: FileRecoveryCommand::Export {
                            recovery_id: body.recovery_id,
                            conversation_id: body.conversation_id,
                            entry: body.entry,
                            offset,
                        },
                    },
                )
                .await
            })
        })
    };
    // Deletion may race the download: every chunk is released only while the
    // conversation still exists.
    let allowed: StillAllowed = {
        let conversation = body.conversation_id.clone();
        Box::new(move || {
            let device = device.clone();
            let conversation = conversation.clone();
            Box::pin(async move {
                live_conversations(crate::db::get_db(), &device, vec![conversation.clone()])
                    .await
                    .is_ok_and(|live| live.contains_key(&conversation))
            })
        })
    };
    let stream = match start_export(fetch, allowed).await {
        Ok(stream) => stream,
        Err(ExportError::Request(error)) => return Ok(download_request_failure(error)),
        Err(ExportError::Unavailable(reason)) => return Ok(download_failure(reason)),
        Err(ExportError::Rejected) => return Err(unavailable()),
    };
    Ok(HttpResponse::Ok()
        .insert_header((header::CACHE_CONTROL, "no-store"))
        .insert_header((header::CONTENT_TYPE, "application/zip"))
        .insert_header((
            header::CONTENT_DISPOSITION,
            "attachment; filename=\"file-recovery.zip\"",
        ))
        .insert_header((
            header::HeaderName::from_static("x-content-type-options"),
            "nosniff",
        ))
        // A declared length makes a stopped stream an incomplete download.
        .no_chunking(stream.total_size)
        .streaming(stream.body.map(|chunk| {
            chunk.map_err(|_| actix_web::error::ErrorServiceUnavailable("export stopped"))
        })))
}

#[cfg(test)]
mod tests {
    use super::*;
    use desk_agent_data_store::entity_table::EntityTableExt;
    use desk_signal_facade::model::signal::{SignalingModel, SignalingType};
    use futures_util::SinkExt as _;
    use sea_orm::{ActiveModelTrait, ConnectionTrait, Set};
    use std::sync::Arc;

    /// A store holding the owner's conversation `live` bound to `device`.
    async fn store(with_sessions: bool) -> crate::config::connection::DatabaseConnection {
        let db = crate::config::test_support::Database::connect("sqlite::memory:")
            .await
            .unwrap();
        if with_sessions {
            let schema = sea_orm::Schema::new(db.get_database_backend());
            db.execute(&schema.entity_table(agent_session::Entity).to_owned())
                .await
                .unwrap();
            let now = desk_agent_data_store::datetime::utc_now();
            agent_session::ActiveModel {
                conversation_id: Set("live".into()),
                actor_id: Set(SINGLE_ACCOUNT_USER_ID.to_string()),
                device_id: Set("device".into()),
                title: Set(Some("Live title".into())),
                state_json: Set("{}".into()),
                version: Set(1),
                lease_token: Set(0),
                created_at: Set(now),
                updated_at: Set(now),
                ..Default::default()
            }
            .insert(&db)
            .await
            .unwrap();
        }
        db
    }

    /// The device connection `connection` of `device`, its frames discarded.
    async fn silent_device() -> SharedConnectionMap {
        let connections = SharedConnectionMap::new();
        let host =
            crate::command_policy::tests::owner_host("connection", "device", &[], None).await;
        connections.write().await.insert("connection".into(), host);
        connections
    }

    /// The device connection `connection` of `device` over a real WebSocket:
    /// requests arrive at the returned URL's client and its replies reach the
    /// recovery hub.
    async fn device_link() -> (
        Arc<SharedConnectionMap>,
        String,
        actix_web::dev::ServerHandle,
    ) {
        let connections = Arc::new(SharedConnectionMap::new());
        let map = connections.clone();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/socket", listener.local_addr().unwrap());
        let server = actix_web::HttpServer::new(move || {
            let map = map.clone();
            actix_web::App::new().route(
                "/socket",
                web::get().to(move |req: actix_web::HttpRequest, payload: web::Payload| {
                    let map = map.clone();
                    async move {
                        let (response, socket, mut stream) = actix_ws::handle(&req, payload)?;
                        let state = desk_signal_facade::model::connection::ConnectionState {
                            session: Arc::new(tokio::sync::RwLock::new(socket)),
                            ..crate::command_policy::tests::owner_host(
                                "connection",
                                "device",
                                &[],
                                None,
                            )
                            .await
                        };
                        map.write().await.insert("connection".into(), state.clone());
                        actix_web::rt::spawn(async move {
                            use desk_signal_facade::service::FileRecoveryObserver as _;
                            while let Some(Ok(message)) = stream.next().await {
                                if let actix_ws::Message::Text(text) = message {
                                    let frame: SignalingModel =
                                        serde_json::from_str(&text).unwrap();
                                    desk_signal_facade::service::file_recovery::global_hub()
                                        .on_file_recovery_reply(&state, &frame)
                                        .await;
                                }
                            }
                        });
                        Ok::<_, actix_web::Error>(response)
                    }
                }),
            )
        })
        .workers(1)
        .disable_signals()
        .listen(listener)
        .unwrap()
        .run();
        let handle = server.handle();
        actix_web::rt::spawn(server);
        (connections, url, handle)
    }

    /// Answers the next management request on `socket` with `outcome`.
    async fn answer<S>(socket: &mut S, outcome: FileRecoveryOutcome)
    where
        S: futures_util::Stream<Item = Result<awc::ws::Frame, awc::error::WsProtocolError>>
            + futures_util::Sink<awc::ws::Message>
            + Unpin,
    {
        answer_after(socket, outcome, async {}).await
    }

    /// Answers the next management request on `socket` with `outcome` once
    /// `before` ran, after the request arrived.
    async fn answer_after<S>(
        socket: &mut S,
        outcome: FileRecoveryOutcome,
        before: impl std::future::Future<Output = ()>,
    ) where
        S: futures_util::Stream<Item = Result<awc::ws::Frame, awc::error::WsProtocolError>>
            + futures_util::Sink<awc::ws::Message>
            + Unpin,
    {
        let Some(Ok(awc::ws::Frame::Text(text))) = socket.next().await else {
            panic!("expected a management request")
        };
        let request: SignalingModel = serde_json::from_slice(&text).unwrap();
        assert_eq!(request.signaling_type, SignalingType::ManageFileRecovery);
        before.await;
        let reply = FileRecoveryReply {
            authority: "a".repeat(64),
            os_user: "501".into(),
            outcome,
        };
        let frame = SignalingModel::success_response(
            &request.request_id,
            SignalingType::FileRecoveryManaged,
            None,
            None,
            Some(&reply),
        )
        .unwrap();
        let _ = socket
            .send(awc::ws::Message::Text(
                serde_json::to_string(&frame).unwrap().into(),
            ))
            .await;
    }

    fn body(command: FileRecoveryCommand) -> FileRecoveryManagementBody {
        FileRecoveryManagementBody {
            connection: "connection".into(),
            device_id: None,
            request: FileRecoveryRequest {
                expected_authority: None,
                expected_os_user: None,
                command,
            },
        }
    }

    /// The written HTTP response: status, Cache-Control and JSON body.
    async fn respond(
        db: &crate::config::connection::DatabaseConnection,
        connections: &SharedConnectionMap,
        command: FileRecoveryCommand,
    ) -> (u16, String, String) {
        let response = manage_response(manage(db, connections, body(command)).await);
        let status = response.status().as_u16();
        let cache = response
            .headers()
            .get(header::CACHE_CONTROL)
            .unwrap()
            .to_str()
            .unwrap()
            .to_owned();
        let bytes = actix_web::body::to_bytes(response.into_body())
            .await
            .unwrap();
        (status, cache, String::from_utf8(bytes.to_vec()).unwrap())
    }

    fn assert_failure(
        (status, cache, text): &(u16, String, String),
        code: DeskErrorCode,
        reason: &str,
    ) {
        assert_eq!((*status, cache.as_str()), (200, "no-store"), "{text}");
        let value: serde_json::Value = serde_json::from_str(text).unwrap();
        assert_eq!(value["success"], false, "{text}");
        assert_eq!(value["code"], code.code(), "{text}");
        assert_eq!(value["data"], reason, "{text}");
        assert!(!text.contains("private.txt"), "{text}");
    }

    const RECORD: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    fn set_policy() -> FileRecoveryCommand {
        FileRecoveryCommand::SetPolicy {
            retention_days: 7,
            max_bytes: 104_857_600,
        }
    }

    fn diff_entry(conversation: &str) -> FileRecoveryCommand {
        FileRecoveryCommand::DiffEntry {
            recovery_id: RECORD.into(),
            conversation_id: conversation.into(),
            entry: 0,
        }
    }

    fn discard(conversation: &str) -> FileRecoveryCommand {
        FileRecoveryCommand::Discard {
            recovery_id: RECORD.into(),
            conversation_id: conversation.into(),
            confirmed: true,
        }
    }

    #[tokio::test]
    async fn host_refusals_before_dispatch_carry_their_reason() {
        let db = store(true).await;
        let connections = silent_device().await;
        // Commands the manage route never forwards.
        for command in [
            FileRecoveryCommand::DeleteConversation {
                conversation_id: "live".into(),
            },
            FileRecoveryCommand::Export {
                recovery_id: RECORD.into(),
                conversation_id: "live".into(),
                entry: 0,
                offset: 0,
            },
        ] {
            assert_failure(
                &respond(&db, &connections, command).await,
                DeskErrorCode::PRECONDITION_FAILED,
                "invalid_request",
            );
        }
        // Malformed fields are refused before any frame is sent.
        assert_failure(
            &respond(
                &db,
                &connections,
                FileRecoveryCommand::SetPolicy {
                    retention_days: 0,
                    max_bytes: 104_857_600,
                },
            )
            .await,
            DeskErrorCode::PRECONDITION_FAILED,
            "invalid_request",
        );
        // A deleted conversation, for each command naming one.
        for command in [
            FileRecoveryCommand::Query {
                conversation_id: Some("deleted".into()),
                after: None,
            },
            discard("deleted"),
            FileRecoveryCommand::QueryEntries {
                recovery_id: RECORD.into(),
                conversation_id: "deleted".into(),
                offset: 0,
            },
            diff_entry("deleted"),
        ] {
            assert_failure(
                &respond(&db, &connections, command).await,
                DeskErrorCode::PRECONDITION_FAILED,
                "material_unavailable",
            );
        }
        // The device connection is gone.
        let gone = SharedConnectionMap::new();
        for command in [
            FileRecoveryCommand::Query {
                conversation_id: None,
                after: None,
            },
            set_policy(),
            discard("live"),
        ] {
            assert_failure(
                &respond(&db, &gone, command).await,
                DeskErrorCode::PRECONDITION_FAILED,
                "worker_unavailable",
            );
        }
        // The conversation store cannot be read.
        assert_failure(
            &respond(&store(false).await, &connections, discard("live")).await,
            DeskErrorCode::SYSTEM_ERROR,
            "busy",
        );
    }

    #[tokio::test]
    async fn an_unanswered_request_times_out_as_worker_unavailable() {
        let db = store(false).await;
        let connections = silent_device().await;
        // The store connects on real time; the wait for the device does not.
        tokio::time::pause();
        assert_failure(
            &respond(&db, &connections, set_policy()).await,
            DeskErrorCode::PRECONDITION_FAILED,
            "worker_unavailable",
        );
    }

    #[actix_web::test]
    async fn device_replies_succeed_or_fail_with_the_device_reason() {
        let db = store(true).await;
        let (connections, url, server) = device_link().await;
        let (_, mut socket) = awc::Client::default().ws(&url).connect().await.unwrap();
        let record = |conversation: &str| FileRecoveryRecordDto {
            recovery_id: RECORD.into(),
            conversation_id: conversation.into(),
            kind: "text_edit".into(),
            command: None,
            conversation_title: None,
            file_name: format!("{conversation}-private.txt"),
            created_at_unix_ms: 1,
            expires_at_unix_ms: 2,
            size_bytes: 3,
            entry_count: 1,
            change_state: "succeeded".into(),
            material_state: "saved".into(),
            cleanup_pending: false,
            cleanup_reason: None,
            export_available: true,
        };
        let page = FileRecoveryOutcome::Page {
            page: FileRecoveryPageDto {
                execution_epoch: 1,
                policy: FileRecoveryPolicyDto {
                    retention_days: 7,
                    max_bytes: 104_857_600,
                },
                used_bytes: 3,
                reserved_bytes: 0,
                records: vec![record("live"), record("deleted")],
                next_cursor: None,
                cleanup_warning: None,
                clock_confirmation_time_unix_ms: None,
                oldest_pending_at_unix_ms: Some(1),
                oldest_pending_record: Some(record("live")),
            },
        };
        let query = FileRecoveryCommand::Query {
            conversation_id: None,
            after: None,
        };
        let (response, ()) = tokio::join!(respond(&db, &connections, query.clone()), async {
            answer(&mut socket, page).await
        });
        assert_eq!((response.0, response.1.as_str()), (200, "no-store"));
        let value: serde_json::Value = serde_json::from_str(&response.2).unwrap();
        assert_eq!(value["success"], true);
        let records = value["data"]["outcome"]["page"]["records"]
            .as_array()
            .unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0]["conversation_id"], "live");
        assert_eq!(records[0]["conversation_title"], "Live title");
        assert_eq!(
            value["data"]["outcome"]["page"]["oldest_pending_record"]["conversation_title"],
            "Live title"
        );
        assert!(!response.2.contains("deleted-private.txt"));

        let cleanup = || FileRecoveryOutcome::Cleanup {
            report: FileRecoveryCleanupDto {
                pending_files: 0,
                unknown_outcomes: 0,
            },
        };
        let policy = FileRecoveryOutcome::Policy {
            policy: FileRecoveryPolicyDto {
                retention_days: 7,
                max_bytes: 104_857_600,
            },
        };
        for (command, outcome, kind) in [
            (discard("live"), cleanup(), "cleanup"),
            (set_policy(), policy, "policy"),
        ] {
            let (response, ()) = tokio::join!(respond(&db, &connections, command), async {
                answer(&mut socket, outcome).await
            });
            let value: serde_json::Value = serde_json::from_str(&response.2).unwrap();
            assert_eq!((response.0, response.1.as_str()), (200, "no-store"));
            assert_eq!(value["success"], true);
            assert_eq!(value["data"]["outcome"]["kind"], kind);
        }

        for (command, reason, expected) in [
            (
                query,
                FileRecoveryFailure::StorageUnavailable,
                "storage_unavailable",
            ),
            (
                discard("live"),
                FileRecoveryFailure::MaterialCleaning,
                "material_cleaning",
            ),
            (
                set_policy(),
                FileRecoveryFailure::WorkerUnavailable,
                "worker_unavailable",
            ),
        ] {
            let (response, ()) = tokio::join!(respond(&db, &connections, command), async {
                answer(&mut socket, FileRecoveryOutcome::Unavailable { reason }).await
            });
            assert_failure(&response, DeskErrorCode::PRECONDITION_FAILED, expected);
        }
        drop(socket);
        server.stop(false).await;
    }

    #[actix_web::test]
    async fn entries_and_diffs_leave_only_while_their_conversation_exists() {
        let db = store(true).await;
        let (connections, url, server) = device_link().await;
        let (_, mut socket) = awc::Client::default().ws(&url).connect().await.unwrap();
        let entries = || FileRecoveryOutcome::Entries {
            page: FileRecoveryEntryPageDto {
                entries: vec![FileRecoveryEntryDto {
                    entry: 0,
                    root: 0,
                    path: "private.txt".into(),
                    change: Some(FileRecoveryChangeKind::Modified),
                    protected: true,
                    size_bytes: None,
                    diff_available: true,
                    export_available: true,
                }],
                next_offset: None,
                root_paths: vec![Some("/srv/private".into())],
                record_state: "succeeded".into(),
            },
        };
        let diff = || FileRecoveryOutcome::EntryDiff {
            diff: FileRecoveryEntryDiffDto {
                entry: 0,
                root: 0,
                path: "private.txt".into(),
                change: FileRecoveryChangeKind::Modified,
                result: FileRecoveryDiffResult::TooLarge,
            },
        };
        let query_entries = || FileRecoveryCommand::QueryEntries {
            recovery_id: RECORD.into(),
            conversation_id: "live".into(),
            offset: 0,
        };
        for (command, outcome, kind) in [
            (query_entries(), entries(), "entries"),
            (diff_entry("live"), diff(), "entry_diff"),
        ] {
            let (response, ()) = tokio::join!(respond(&db, &connections, command), async {
                answer(&mut socket, outcome).await
            });
            let value: serde_json::Value = serde_json::from_str(&response.2).unwrap();
            assert_eq!((response.0, response.1.as_str()), (200, "no-store"));
            assert_eq!(value["success"], true);
            assert_eq!(value["data"]["outcome"]["kind"], kind);
            assert!(response.2.contains("private.txt"));
        }
        // The conversation is deleted while the device reads.
        let delete = async {
            agent_session::Entity::delete_many()
                .filter(agent_session::Column::ConversationId.eq("live"))
                .exec(&db)
                .await
                .unwrap();
        };
        let (response, ()) = tokio::join!(
            respond(&db, &connections, query_entries()),
            answer_after(&mut socket, entries(), delete)
        );
        assert_failure(
            &response,
            DeskErrorCode::PRECONDITION_FAILED,
            "material_unavailable",
        );
        assert!(!response.2.contains("/srv/private"));
        drop(socket);
        server.stop(false).await;
    }

    #[tokio::test]
    async fn listed_conversations_include_multi_device_conversations_of_the_owner() {
        let db = crate::config::test_support::Database::connect("sqlite::memory:")
            .await
            .unwrap();
        let schema = sea_orm::Schema::new(db.get_database_backend());
        db.execute(&schema.entity_table(agent_session::Entity).to_owned())
            .await
            .unwrap();
        let now = desk_agent_data_store::datetime::utc_now();
        let owner = SINGLE_ACCOUNT_USER_ID.to_string();
        for (conversation, actor, device) in [
            ("bound", owner.as_str(), "device"),
            ("multi", owner.as_str(), ""),
            ("other-device", owner.as_str(), "other"),
            ("other-actor", "2", ""),
        ] {
            agent_session::ActiveModel {
                conversation_id: Set(conversation.into()),
                actor_id: Set(actor.into()),
                device_id: Set(device.into()),
                state_json: Set("{}".into()),
                version: Set(1),
                lease_token: Set(0),
                created_at: Set(now),
                updated_at: Set(now),
                ..Default::default()
            }
            .insert(&db)
            .await
            .unwrap();
        }
        let ids = ["bound", "multi", "other-device", "other-actor", "deleted"]
            .map(String::from)
            .to_vec();
        let live = live_conversations(&db, "device", ids).await.unwrap();
        let mut found: Vec<_> = live.keys().map(String::as_str).collect();
        found.sort();
        assert_eq!(found, ["bound", "multi"]);
    }
}
