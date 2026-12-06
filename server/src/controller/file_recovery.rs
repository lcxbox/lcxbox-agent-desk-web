//! Local OS owner recovery, including backups from a replaced upstream credential.
//! These routes are deliberately unavailable through manager/remote proxies.
use super::host_readiness::validate_local_mutation;
use crate::{error::DeskError, file_recovery_service::local, model::settings::SharedSettings};
use actix_web::{HttpRequest, HttpResponse, http::header, post, web};
pub use desk_agent_protocol::file_recovery::{
    FileRecoveryCleanupDto, FileRecoveryEntryDiffDto, FileRecoveryEntryPageDto,
    FileRecoveryPageDto, FileRecoveryPolicyDto, FileRecoveryRecordDto,
};
use desk_ipc_protocol::local_file_recovery::{
    LocalFileRecoveryCommand as Command, LocalFileRecoveryOutcome as Outcome,
};
use desk_utils::rest::RestResponse;
use serde::Deserialize;
use utoipa::ToSchema;

#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct FileRecoveryPageBody {
    pub after: Option<String>,
}
#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct FileRecoveryExportBody {
    pub recovery_id: String,
    /// Entry of a multi-file record; defaults to the first.
    #[serde(default)]
    pub entry: u32,
}
#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct FileRecoveryEntriesBody {
    pub recovery_id: String,
    /// Entry index the page starts at; the previous page's `next_offset`.
    #[serde(default)]
    pub offset: u32,
}
#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct FileRecoveryDiffBody {
    pub recovery_id: String,
    pub entry: u32,
}
#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct FileRecoveryDiscardBody {
    pub recovery_id: String,
    pub conversation_id: String,
    pub confirmed: bool,
}
#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct FileRecoveryClockBody {
    pub displayed_time_unix_ms: u64,
    pub confirmed: bool,
}
/// Who passed `local_owner_guard`.
pub(crate) struct LocalOwner {
    #[cfg(windows)]
    user: crate::windows_local_user::LocalUser,
    /// The Windows ServiceDaemon's session workers; the owner's own worker
    /// serves the request.
    #[cfg(windows)]
    workers: Option<crate::daemon::worker_manager::WorkerManager>,
}

/// Replaces the run mode and the connection owner `local_owner_guard` sees.
#[cfg(all(test, unix))]
#[derive(Clone, Copy)]
pub(crate) struct LocalOwnerOverride {
    pub service_mode: bool,
    /// `None`: the owner of the connection cannot be determined.
    pub peer_uid: Option<u32>,
}

fn unauthorized() -> DeskError {
    DeskError::FileRecoveryFailure(
        desk_agent_protocol::file_recovery::FileRecoveryFailure::Unauthorized,
    )
}

/// The check every local backup route passes before it opens a vault or the
/// device quota: an owner session (middleware), a same-origin loopback
/// request, and a connection opened by a process of the vault's OS user.
/// Unix ServiceDaemons serve no local page; a Windows ServiceDaemon serves
/// each OS user from that user's worker.
async fn local_owner_guard(req: &HttpRequest) -> Result<LocalOwner, DeskError> {
    validate_local_mutation(req)?;
    #[cfg(unix)]
    {
        let current = crate::file_recovery_service::platform_user::current().ok();
        let (service_mode, peer_uid) = connection_owner(req).await;
        if service_mode || current.is_none() || peer_uid.map(|uid| uid.to_string()) != current {
            return Err(unauthorized());
        }
        Ok(LocalOwner {})
    }
    #[cfg(windows)]
    {
        let user = crate::windows_local_user::authenticate(req).map_err(|_| unauthorized())?;
        let workers = req
            .app_data::<web::Data<crate::model::settings_coordinator::SettingsCoordinator>>()
            .and_then(|coordinator| coordinator.worker_manager())
            .filter(|manager| manager.uses_session_targeting());
        if workers.is_none()
            && !(user.is_alive()
                && crate::file_recovery_service::platform_user::current()
                    .is_ok_and(|sid| sid == user.sid))
        {
            return Err(unauthorized());
        }
        Ok(LocalOwner { user, workers })
    }
    #[cfg(not(any(unix, windows)))]
    {
        Err(unauthorized())
    }
}

/// Whether this process is a Unix ServiceDaemon, and the UID of the process
/// that opened the request's connection.
#[cfg(unix)]
async fn connection_owner(req: &HttpRequest) -> (bool, Option<u32>) {
    use crate::local_peer_user::{Endpoints, normalize, peer_uid};
    #[cfg(test)]
    if let Some(fixed) = req.app_data::<web::Data<LocalOwnerOverride>>() {
        return (fixed.service_mode, fixed.peer_uid);
    }
    if crate::file_recovery_service::runs_as_service() {
        return (true, None);
    }
    let Some(endpoints) = req
        .conn_data::<Endpoints>()
        .copied()
        .filter(|endpoints| req.peer_addr().map(normalize) == Some(endpoints.peer))
    else {
        return (false, None);
    };
    let uid = tokio::task::spawn_blocking(move || peer_uid(endpoints)).await;
    (false, uid.ok().and_then(Result::ok))
}

async fn local_operation<T: Send + 'static>(
    req: &HttpRequest,
    settings: &SharedSettings,
    command: Command,
    project: fn(Outcome) -> Result<T, &'static str>,
) -> Result<T, DeskError> {
    let _owner = local_owner_guard(req).await?;
    #[cfg(windows)]
    if let Some(manager) = &_owner.workers {
        let outcome = manager
            .request_local_file_recovery(&_owner.user, command)
            .await
            .map_err(DeskError::FileRecoveryFailure)?;
        return project(outcome).map_err(|_| {
            DeskError::FileRecoveryFailure(
                desk_agent_protocol::file_recovery::FileRecoveryFailure::StorageUnavailable,
            )
        });
    }
    let root = settings.read().await.paths().data_root().to_path_buf();
    tokio::task::spawn_blocking(move || {
        local::execute(
            &root,
            || crate::file_recovery_service::open_device_quota(&root)?.lock(),
            command,
        )
        .and_then(|outcome| {
            project(outcome)
                .map_err(|message| std::io::Error::new(std::io::ErrorKind::InvalidData, message))
        })
    })
    .await?
    .map_err(|error| {
        DeskError::FileRecoveryFailure(crate::file_recovery_service::storage_failure(error))
    })
}

fn no_store<T: serde::Serialize + utoipa::ToSchema>(data: T) -> HttpResponse {
    HttpResponse::Ok()
        .insert_header((header::CACHE_CONTROL, "no-store"))
        .json(RestResponse::succeed_with_data(data))
}

#[utoipa::path(tag = "FileRecovery", summary = "List local OS user file backups",
    request_body = FileRecoveryPageBody,
    responses((status = 200, body = RestResponse<FileRecoveryPageDto>)))]
#[post("/file-recovery/query")]
pub async fn query_local_file_recovery(
    req: HttpRequest,
    settings: web::Data<SharedSettings>,
    body: web::Json<FileRecoveryPageBody>,
) -> Result<HttpResponse, DeskError> {
    let body = body.into_inner();
    let page = local_operation(
        &req,
        &settings,
        Command::Query { after: body.after },
        Outcome::into_page,
    )
    .await?;
    Ok(no_store(page))
}
#[utoipa::path(tag = "FileRecovery", summary = "List the files of a local OS user file backup",
    request_body = FileRecoveryEntriesBody,
    responses((status = 200, body = RestResponse<FileRecoveryEntryPageDto>)))]
#[post("/file-recovery/entries")]
pub async fn query_local_file_recovery_entries(
    req: HttpRequest,
    settings: web::Data<SharedSettings>,
    body: web::Json<FileRecoveryEntriesBody>,
) -> Result<HttpResponse, DeskError> {
    let FileRecoveryEntriesBody {
        recovery_id,
        offset,
    } = body.into_inner();
    let page = local_operation(
        &req,
        &settings,
        Command::QueryEntries {
            recovery_id,
            offset,
        },
        Outcome::into_entries,
    )
    .await?;
    Ok(no_store(page))
}
#[utoipa::path(tag = "FileRecovery", summary = "Show the line diff of one file of a local OS user file backup",
    request_body = FileRecoveryDiffBody,
    responses((status = 200, body = RestResponse<FileRecoveryEntryDiffDto>)))]
#[post("/file-recovery/diff")]
pub async fn diff_local_file_recovery_entry(
    req: HttpRequest,
    settings: web::Data<SharedSettings>,
    body: web::Json<FileRecoveryDiffBody>,
) -> Result<HttpResponse, DeskError> {
    let FileRecoveryDiffBody { recovery_id, entry } = body.into_inner();
    let diff = local_operation(
        &req,
        &settings,
        Command::DiffEntry { recovery_id, entry },
        Outcome::into_entry_diff,
    )
    .await?;
    Ok(no_store(diff))
}
#[utoipa::path(tag = "FileRecovery", summary = "Update local file backup retention and capacity",
    request_body = FileRecoveryPolicyDto,
    responses((status = 200, body = RestResponse<FileRecoveryPolicyDto>)))]
#[post("/file-recovery/policy")]
pub async fn update_local_file_recovery_policy(
    req: HttpRequest,
    settings: web::Data<SharedSettings>,
    body: web::Json<FileRecoveryPolicyDto>,
) -> Result<HttpResponse, DeskError> {
    // The policy is device-wide; it is written through the device quota
    // after the same owner check as the vault routes.
    local_owner_guard(&req).await?;
    let body = body.into_inner();
    let root = settings.read().await.paths().data_root().to_path_buf();
    let value = tokio::task::spawn_blocking(move || -> std::io::Result<FileRecoveryPolicyDto> {
        let mut quota = crate::file_recovery_service::open_device_quota(&root)?.lock()?;
        quota.set_policy(desk_file_recovery::Policy {
            retention_days: body.retention_days,
            max_bytes: body.max_bytes,
        })?;
        let policy = quota.policy();
        Ok(FileRecoveryPolicyDto {
            retention_days: policy.retention_days,
            max_bytes: policy.max_bytes,
        })
    })
    .await?
    .map_err(|error| {
        DeskError::FileRecoveryFailure(crate::file_recovery_service::storage_failure(error))
    })?;
    Ok(no_store(value))
}
#[utoipa::path(tag = "FileRecovery", summary = "Retry local file backup cleanup",
    responses((status = 200, body = RestResponse<FileRecoveryCleanupDto>)))]
#[post("/file-recovery/cleanup")]
pub async fn retry_local_file_recovery_cleanup(
    req: HttpRequest,
    settings: web::Data<SharedSettings>,
) -> Result<HttpResponse, DeskError> {
    let report = local_operation(
        &req,
        &settings,
        Command::RetryCleanup,
        Outcome::into_cleanup,
    )
    .await?;
    Ok(no_store(report))
}
#[utoipa::path(tag = "FileRecovery", summary = "Discard a confirmed local OS user backup",
    request_body = FileRecoveryDiscardBody,
    responses((status = 200, body = RestResponse<FileRecoveryCleanupDto>)))]
#[post("/file-recovery/discard")]
pub async fn discard_local_file_recovery(
    req: HttpRequest,
    settings: web::Data<SharedSettings>,
    body: web::Json<FileRecoveryDiscardBody>,
) -> Result<HttpResponse, DeskError> {
    let body = body.into_inner();
    let report = local_operation(
        &req,
        &settings,
        Command::Discard {
            recovery_id: body.recovery_id,
            conversation_id: body.conversation_id,
            confirmed: body.confirmed,
        },
        Outcome::into_cleanup,
    )
    .await?;
    Ok(no_store(report))
}

#[utoipa::path(tag = "FileRecovery", summary = "Confirm corrected device time for backup cleanup",
    request_body = FileRecoveryClockBody,
    responses((status = 200, body = RestResponse<FileRecoveryCleanupDto>)))]
#[post("/file-recovery/clock")]
pub async fn confirm_local_file_recovery_clock(
    req: HttpRequest,
    settings: web::Data<SharedSettings>,
    body: web::Json<FileRecoveryClockBody>,
) -> Result<HttpResponse, DeskError> {
    let body = body.into_inner();
    let report = local_operation(
        &req,
        &settings,
        Command::ConfirmClock {
            displayed_time_unix_ms: body.displayed_time_unix_ms,
            confirmed: body.confirmed,
        },
        Outcome::into_cleanup,
    )
    .await?;
    Ok(no_store(report))
}

#[utoipa::path(tag = "FileRecovery", summary = "Export a local OS user file recovery package",
    request_body = FileRecoveryExportBody,
    responses((status = 200, description = "ZIP with before.txt and metadata.json", content_type = "application/zip", body = Vec<u8>)))]
#[post("/file-recovery/export")]
pub async fn export_local_file_recovery(
    req: HttpRequest,
    settings: web::Data<SharedSettings>,
    body: web::Json<FileRecoveryExportBody>,
) -> Result<HttpResponse, DeskError> {
    let FileRecoveryExportBody { recovery_id, entry } = body.into_inner();
    let export = move |req: HttpRequest, settings: web::Data<SharedSettings>, offset: u64| {
        let recovery_id = recovery_id.clone();
        async move {
            local_operation(
                &req,
                &settings,
                Command::Export {
                    recovery_id,
                    entry,
                    offset,
                },
                Outcome::into_export_chunk,
            )
            .await
        }
    };
    // The first chunk is validated before the headers, so a failure still
    // returns a typed error. Later chunks repeat the owner and storage checks;
    // a changed package or a failure aborts the stream, and the declared
    // length makes the download visibly incomplete.
    let first = export(req.clone(), settings.clone(), 0).await?;
    let (revision, total) = (first.package_revision, first.total_size);
    let chunks = futures::stream::unfold(Some(first), move |chunk| {
        let (req, settings, export) = (req.clone(), settings.clone(), export.clone());
        async move {
            let chunk = chunk?;
            let next_offset = chunk.offset + chunk.data.len() as u64;
            let data = web::Bytes::from(chunk.data);
            if next_offset >= total {
                return Some((Ok(data), None));
            }
            let next = match export(req, settings, next_offset).await {
                Ok(next)
                    if next.package_revision == revision
                        && next.total_size == total
                        && next.offset == next_offset
                        && !next.data.is_empty() =>
                {
                    next
                }
                _ => {
                    return Some((
                        Err(std::io::Error::other(
                            "file recovery package changed or became unavailable",
                        )),
                        None,
                    ));
                }
            };
            Some((Ok(data), Some(next)))
        }
    });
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
        .body(actix_web::body::SizedStream::new(total, chunks)))
}

#[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
mod tests {
    use super::*;
    use crate::model::settings::Settings;
    use actix_session::{Session, SessionMiddleware, storage::CookieSessionStore};
    use actix_web::{App, cookie::Key, middleware::from_fn, test};
    use desk_server_user::{model::CurrentUser, service::UserSessionAccessor};
    #[actix_web::test]
    async fn local_file_recovery_errors_are_typed_and_do_not_expose_internal_paths() {
        use actix_web::ResponseError;
        for (kind, expected) in [
            (std::io::ErrorKind::WouldBlock, "busy"),
            (std::io::ErrorKind::NotFound, "material_unavailable"),
            (std::io::ErrorKind::InvalidInput, "invalid_request"),
            (std::io::ErrorKind::PermissionDenied, "storage_unavailable"),
        ] {
            let error =
                DeskError::FileRecoveryFailure(crate::file_recovery_service::storage_failure(
                    std::io::Error::new(kind, "private filesystem path and trace"),
                ));
            let response = error.error_response();
            assert_eq!(
                response.headers().get(header::CACHE_CONTROL).unwrap(),
                "no-store"
            );
            let bytes = actix_web::body::to_bytes(response.into_body())
                .await
                .unwrap();
            let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(body["success"], false);
            assert_eq!(body["data"], expected);
            assert!(!String::from_utf8_lossy(&bytes).contains("private filesystem"));
        }
    }
    /// The connection is this process's own OS user.
    pub(super) fn same_user() -> LocalOwnerOverride {
        LocalOwnerOverride {
            service_mode: false,
            peer_uid: Some(unsafe { libc::geteuid() }),
        }
    }
    async fn login(session: Session) -> HttpResponse {
        session
            .set_current_user(&CurrentUser::new_admin("owner"))
            .unwrap();
        HttpResponse::Ok().finish()
    }
    #[actix_web::test]
    async fn local_recovery_requires_owner_and_same_origin_loopback() {
        let dir = tempfile::tempdir().unwrap();
        let shared = web::Data::new(SharedSettings::from(Settings::for_test_config(
            &dir.path().join("config"),
        )));
        let app = test::init_service(
            App::new()
                .wrap(SessionMiddleware::new(
                    CookieSessionStore::default(),
                    Key::generate(),
                ))
                .app_data(shared.clone())
                .app_data(web::Data::new(same_user()))
                .route("/login", web::post().to(login))
                .service(
                    web::scope("/api/desk")
                        .wrap(from_fn(crate::controller::user::enforce_device_scope))
                        .service(query_local_file_recovery)
                        .service(update_local_file_recovery_policy)
                        .service(retry_local_file_recovery_cleanup)
                        .service(discard_local_file_recovery)
                        .service(confirm_local_file_recovery_clock)
                        .service(export_local_file_recovery),
                ),
        )
        .await;
        let logged_in =
            test::call_service(&app, test::TestRequest::post().uri("/login").to_request()).await;
        let cookie = logged_in.response().cookies().next().unwrap().into_owned();
        for (path, body) in [
            ("query", serde_json::json!({})),
            (
                "policy",
                serde_json::json!({"retention_days": 7, "max_bytes": 104857600}),
            ),
            ("cleanup", serde_json::json!({})),
            (
                "clock",
                serde_json::json!({"displayed_time_unix_ms": 1000, "confirmed": true}),
            ),
            (
                "discard",
                serde_json::json!({"recovery_id": "a".repeat(64), "conversation_id": "conversation", "confirmed": true}),
            ),
            ("export", serde_json::json!({"recovery_id": "a".repeat(64)})),
        ] {
            let uri = format!("/api/desk/file-recovery/{path}");
            let denied = test::try_call_service(
                &app,
                test::TestRequest::post()
                    .uri(&uri)
                    .peer_addr("127.0.0.1:1234".parse().unwrap())
                    .insert_header((header::HOST, "localhost"))
                    .insert_header((header::ORIGIN, "http://localhost"))
                    .set_json(&body)
                    .to_request(),
            )
            .await
            .expect_err("owner login is required");
            assert_eq!(
                denied.error_response().status(),
                actix_web::http::StatusCode::UNAUTHORIZED
            );
            for (peer, origin) in [
                ("192.0.2.1:1234", "http://localhost"),
                ("127.0.0.1:1234", "http://other.example"),
            ] {
                let response = test::call_service(
                    &app,
                    test::TestRequest::post()
                        .uri(&uri)
                        .cookie(cookie.clone())
                        .peer_addr(peer.parse().unwrap())
                        .insert_header((header::HOST, "localhost"))
                        .insert_header((header::ORIGIN, origin))
                        .set_json(&body)
                        .to_request(),
                )
                .await;
                let response: serde_json::Value = test::read_body_json(response).await;
                assert_ne!(
                    response["code"],
                    serde_json::json!(desk_utils::error::DeskErrorCode::SUCCESS)
                );
            }
        }
        let response = test::call_service(
            &app,
            test::TestRequest::post()
                .uri("/api/desk/file-recovery/query")
                .cookie(cookie.clone())
                .peer_addr("127.0.0.1:1234".parse().unwrap())
                .insert_header((header::HOST, "localhost"))
                .insert_header((header::ORIGIN, "http://localhost"))
                .set_json(serde_json::json!({}))
                .to_request(),
        )
        .await;
        assert_eq!(
            response.headers().get(header::CACHE_CONTROL).unwrap(),
            "no-store"
        );
        let response: serde_json::Value = test::read_body_json(response).await;
        assert_eq!(
            response["code"],
            serde_json::json!(desk_utils::error::DeskErrorCode::SUCCESS)
        );
        assert_eq!(response["data"]["policy"]["retention_days"], 7);
        assert_eq!(response["data"]["records"], serde_json::json!([]));
        let saved = test::call_service(
            &app,
            test::TestRequest::post()
                .uri("/api/desk/file-recovery/policy")
                .cookie(cookie.clone())
                .peer_addr("127.0.0.1:1234".parse().unwrap())
                .insert_header((header::HOST, "localhost"))
                .insert_header((header::ORIGIN, "http://localhost"))
                .set_json(serde_json::json!({"retention_days": 12, "max_bytes": 1048576}))
                .to_request(),
        )
        .await;
        let saved: serde_json::Value = test::read_body_json(saved).await;
        assert_eq!(saved["data"]["retention_days"], 12);
        let root = shared.read().await.paths().data_root().to_path_buf();
        let mut quota = crate::file_recovery_service::open_device_quota(&root)
            .unwrap()
            .lock()
            .unwrap();
        assert_eq!(quota.policy().retention_days, 12);
        let scope = desk_file_recovery::Scope {
            authority: "other-authority".into(),
            device: "device".into(),
            os_user: "other-user".into(),
            owner: "owner".into(),
        };
        let key =
            desk_file_recovery::quota::QuotaKey::new(&scope, "other-conversation", "operation", 0)
                .unwrap();
        quota.reserve(&key, 1200).unwrap();
        let used = quota.used_bytes();
        drop(quota);
        let queried = test::call_service(
            &app,
            test::TestRequest::post()
                .uri("/api/desk/file-recovery/query")
                .cookie(cookie)
                .peer_addr("127.0.0.1:1234".parse().unwrap())
                .insert_header((header::HOST, "localhost"))
                .insert_header((header::ORIGIN, "http://localhost"))
                .set_json(serde_json::json!({}))
                .to_request(),
        )
        .await;
        let queried: serde_json::Value = test::read_body_json(queried).await;
        assert_eq!(queried["data"]["policy"]["retention_days"], 12);
        assert_eq!(queried["data"]["used_bytes"], used);
        assert_eq!(queried["data"]["records"], serde_json::json!([]));
    }
    /// Every file under `root`, for proving a refused request wrote nothing.
    fn tree(root: &std::path::Path) -> Vec<std::path::PathBuf> {
        let mut found = Vec::new();
        let mut pending = vec![root.to_path_buf()];
        while let Some(directory) = pending.pop() {
            let Ok(entries) = std::fs::read_dir(&directory) else {
                continue;
            };
            for entry in entries.flatten() {
                pending.push(entry.path());
                found.push(entry.path());
            }
        }
        found.sort();
        found
    }
    #[actix_web::test]
    async fn every_local_route_refuses_other_or_unknown_users_and_unix_services() {
        let uid = unsafe { libc::geteuid() };
        let routes = [
            ("query", serde_json::json!({})),
            (
                "policy",
                serde_json::json!({"retention_days": 30, "max_bytes": 1048576}),
            ),
            ("cleanup", serde_json::json!({})),
            (
                "clock",
                serde_json::json!({"displayed_time_unix_ms": 1000, "confirmed": true}),
            ),
            (
                "discard",
                serde_json::json!({"recovery_id": "a".repeat(64), "conversation_id": "conversation", "confirmed": true}),
            ),
            ("export", serde_json::json!({"recovery_id": "a".repeat(64)})),
            (
                "entries",
                serde_json::json!({"recovery_id": "a".repeat(64)}),
            ),
            (
                "diff",
                serde_json::json!({"recovery_id": "a".repeat(64), "entry": 0}),
            ),
        ];
        for refused in [
            LocalOwnerOverride {
                service_mode: false,
                peer_uid: Some(uid + 1),
            },
            LocalOwnerOverride {
                service_mode: false,
                peer_uid: None,
            },
            LocalOwnerOverride {
                service_mode: true,
                peer_uid: Some(uid),
            },
        ] {
            let dir = tempfile::tempdir().unwrap();
            let shared = web::Data::new(SharedSettings::from(Settings::for_test_config(
                &dir.path().join("config"),
            )));
            let root = shared.read().await.paths().data_root().to_path_buf();
            let app = test::init_service(
                App::new()
                    .wrap(SessionMiddleware::new(
                        CookieSessionStore::default(),
                        Key::generate(),
                    ))
                    .app_data(shared.clone())
                    .app_data(web::Data::new(refused))
                    .route("/login", web::post().to(login))
                    .service(
                        web::scope("/api/desk")
                            .wrap(from_fn(crate::controller::user::enforce_device_scope))
                            .service(query_local_file_recovery)
                            .service(update_local_file_recovery_policy)
                            .service(retry_local_file_recovery_cleanup)
                            .service(discard_local_file_recovery)
                            .service(confirm_local_file_recovery_clock)
                            .service(export_local_file_recovery)
                            .service(query_local_file_recovery_entries)
                            .service(diff_local_file_recovery_entry),
                    ),
            )
            .await;
            let logged_in =
                test::call_service(&app, test::TestRequest::post().uri("/login").to_request())
                    .await;
            let cookie = logged_in.response().cookies().next().unwrap().into_owned();
            let before = tree(&root);
            for (path, body) in &routes {
                let response = test::call_service(
                    &app,
                    test::TestRequest::post()
                        .uri(&format!("/api/desk/file-recovery/{path}"))
                        .cookie(cookie.clone())
                        .peer_addr("127.0.0.1:1234".parse().unwrap())
                        .insert_header((header::HOST, "localhost"))
                        .insert_header((header::ORIGIN, "http://localhost"))
                        .set_json(body)
                        .to_request(),
                )
                .await;
                assert_eq!(response.status(), actix_web::http::StatusCode::OK, "{path}");
                assert_eq!(
                    response.headers().get(header::CACHE_CONTROL).unwrap(),
                    "no-store"
                );
                let response: serde_json::Value = test::read_body_json(response).await;
                assert_eq!(response["success"], false, "{path}");
                assert_eq!(response["data"], "unauthorized", "{path}");
            }
            // Neither a vault nor the device quota was opened or written.
            assert_eq!(tree(&root), before);
            let quota = crate::file_recovery_service::open_device_quota(&root)
                .unwrap()
                .lock()
                .unwrap();
            assert_eq!(
                quota.policy().retention_days,
                desk_file_recovery::Policy::default().retention_days
            );
        }
    }
    #[actix_web::test]
    async fn the_local_page_lists_entries_and_diffs_of_the_os_users_backups() {
        let dir = tempfile::tempdir().unwrap();
        let shared = web::Data::new(SharedSettings::from(Settings::for_test_config(
            &dir.path().join("config"),
        )));
        let root = shared.read().await.paths().data_root().to_path_buf();
        // A backup made under a replaced upstream credential.
        let scope = desk_file_recovery::Scope {
            authority: "b".repeat(64),
            device: "device".into(),
            owner: "owner".into(),
            os_user: crate::file_recovery_service::platform_user::current().unwrap(),
        };
        let record = crate::file_recovery_service::test_support::backup(
            &mut desk_file_recovery::Vault::open(&root)
                .unwrap()
                .lock()
                .unwrap(),
            &scope,
            "conversation",
            "operation",
            b"gone\n",
        );
        let app = test::init_service(
            App::new()
                .wrap(SessionMiddleware::new(
                    CookieSessionStore::default(),
                    Key::generate(),
                ))
                .app_data(shared.clone())
                .app_data(web::Data::new(same_user()))
                .route("/login", web::post().to(login))
                .service(
                    web::scope("/api/desk")
                        .wrap(from_fn(crate::controller::user::enforce_device_scope))
                        .service(query_local_file_recovery_entries)
                        .service(diff_local_file_recovery_entry),
                ),
        )
        .await;
        let logged_in =
            test::call_service(&app, test::TestRequest::post().uri("/login").to_request()).await;
        let cookie = logged_in.response().cookies().next().unwrap().into_owned();
        let call = |path: &str, body: serde_json::Value| {
            test::TestRequest::post()
                .uri(&format!("/api/desk/file-recovery/{path}"))
                .cookie(cookie.clone())
                .peer_addr("127.0.0.1:1234".parse().unwrap())
                .insert_header((header::HOST, "localhost"))
                .insert_header((header::ORIGIN, "http://localhost"))
                .set_json(body)
                .to_request()
        };
        let page = test::call_service(
            &app,
            call("entries", serde_json::json!({"recovery_id": record.id})),
        )
        .await;
        assert_eq!(
            page.headers().get(header::CACHE_CONTROL).unwrap(),
            "no-store"
        );
        let page: serde_json::Value = test::read_body_json(page).await;
        assert_eq!(page["success"], true);
        assert_eq!(page["data"]["entries"][0]["path"], "notes.txt");
        assert_eq!(page["data"]["entries"][0]["change"], "deleted");
        assert_eq!(page["data"]["record_state"], "succeeded");
        let diff: serde_json::Value = test::read_body_json(
            test::call_service(
                &app,
                call(
                    "diff",
                    serde_json::json!({"recovery_id": record.id, "entry": 0}),
                ),
            )
            .await,
        )
        .await;
        assert_eq!(diff["success"], true);
        assert_eq!(
            diff["data"]["result"],
            serde_json::json!({"kind": "hunks", "hunks": [{"old_start": 1, "new_start": 0,
                "lines": [{"op": "remove", "text": "gone", "ending": "lf"}]}]})
        );
    }
}

#[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
#[path = "file_recovery/export_tests.rs"]
mod export_tests;
