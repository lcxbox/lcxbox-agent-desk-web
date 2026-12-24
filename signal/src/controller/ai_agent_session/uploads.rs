use super::*;
use crate::config::connection::DatabaseConnection;
use desk_agent_data_store::upload_store::{self, UploadStoreError};
use desk_signal_facade::controller::ai_agent_upload::{
    AgentUploadDto, DeleteAgentUploads, UploadAgentFile, decode_and_prepare_upload,
    validate_delete_uploads,
};

fn upload_failure(code: DeskErrorCode, message: String) -> HttpResponse {
    HttpResponse::Ok()
        .insert_header(("Cache-Control", "no-store"))
        .json(RestResponse::<()>::failed(code, message))
}

async fn stage_on(db: &DatabaseConnection, actor: &str, body: &UploadAgentFile) -> HttpResponse {
    let prepared = match decode_and_prepare_upload(body) {
        Ok(prepared) => prepared,
        Err((code, message)) => return upload_failure(code, message),
    };
    let now_ms = jiff::Timestamp::now().as_millisecond();
    match upload_store::stage(db, actor, &prepared, now_ms).await {
        Ok(staged) => {
            log::info!(
                "staged owner upload {} bytes={}",
                staged.id,
                staged.size_bytes
            );
            HttpResponse::Ok()
                .insert_header(("Cache-Control", "no-store"))
                .json(RestResponse::succeed_with_data(AgentUploadDto {
                    upload_id: staged.id,
                    kind: match staged.kind {
                        desk_diagnose_core::conversation_attachment::ContentKind::Image => "image",
                        desk_diagnose_core::conversation_attachment::ContentKind::Text => "text",
                        desk_diagnose_core::conversation_attachment::ContentKind::Json => "json",
                    }
                    .to_owned(),
                    file_name: staged.file_name,
                    media_type: staged.media_type,
                    size_bytes: staged.size_bytes,
                    line_count: staged.line_count,
                    width: staged.width,
                    height: staged.height,
                }))
        }
        Err(UploadStoreError::TooManyImages) => upload_failure(
            DeskErrorCode::AI_UPLOAD_TOO_LARGE,
            "At most 4 images may be attached to one message".into(),
        ),
        Err(UploadStoreError::LimitReached) => upload_failure(
            DeskErrorCode::AI_UPLOAD_LIMIT_REACHED,
            "Too many pending uploaded files; send or remove existing files first".into(),
        ),
        Err(UploadStoreError::Invalid | UploadStoreError::Unavailable) => upload_failure(
            DeskErrorCode::INVALID_PARAMS,
            "Invalid upload payload".into(),
        ),
        Err(UploadStoreError::Database(_)) => upload_failure(
            DeskErrorCode::SYSTEM_ERROR,
            "Upload storage is unavailable".into(),
        ),
    }
}

async fn delete_on(
    db: &DatabaseConnection,
    actor: &str,
    body: &DeleteAgentUploads,
) -> HttpResponse {
    if let Err((code, message)) = validate_delete_uploads(body) {
        return upload_failure(code, message);
    }
    match upload_store::delete_staged(db, actor, &body.upload_ids).await {
        Ok(_) => HttpResponse::Ok()
            .insert_header(("Cache-Control", "no-store"))
            .json(RestResponse::succeed_with_data(true)),
        Err(_) => upload_failure(
            DeskErrorCode::SYSTEM_ERROR,
            "Upload storage is unavailable".into(),
        ),
    }
}

#[utoipa::path(
    tag = TAG,
    request_body = UploadAgentFile,
    responses((status = 200, body = RestResponse<AgentUploadDto>))
)]
#[post("/my/ai-agent-uploads")]
pub async fn upload_agent_file(
    body: web::Json<UploadAgentFile>,
) -> Result<HttpResponse, DeskSignalError> {
    let db = crate::db::get_db();
    let actor = SINGLE_ACCOUNT_USER_ID.to_string();
    Ok(stage_on(db, &actor, &body).await)
}

#[utoipa::path(
    tag = TAG,
    request_body = DeleteAgentUploads,
    responses((status = 200, body = RestResponse<bool>))
)]
#[post("/my/ai-agent-uploads/delete")]
pub async fn delete_agent_uploads(
    body: web::Json<DeleteAgentUploads>,
) -> Result<HttpResponse, DeskSignalError> {
    let db = crate::db::get_db();
    let actor = SINGLE_ACCOUNT_USER_ID.to_string();
    Ok(delete_on(db, &actor, &body).await)
}

#[cfg(test)]
mod tests {
    use super::*;
    use actix_web::{App, test};
    use base64::{Engine as _, engine::general_purpose::STANDARD};

    async fn setup_db() -> DatabaseConnection {
        let db = crate::config::test_support::Database::connect("sqlite::memory:")
            .await
            .unwrap();
        crate::db::initialize_schema(&db).await.unwrap();
        db
    }

    async fn read_json(resp: HttpResponse) -> serde_json::Value {
        let bytes = actix_web::body::to_bytes(resp.into_body()).await.unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    #[actix_web::test]
    async fn upload_controller_handles_5_6_mb_payload_errors_and_delete() {
        let db = setup_db().await;
        let db_upload = db.clone();
        let db_del = db.clone();
        let app = test::init_service(
            App::new()
                .app_data(web::JsonConfig::default().limit(16 * 1024 * 1024))
                .route(
                    "/api/my/ai-agent-uploads",
                    web::post().to(move |body: web::Json<UploadAgentFile>| {
                        let db = db_upload.clone();
                        async move { stage_on(&db, "1", &body).await }
                    }),
                )
                .route(
                    "/api/my/ai-agent-uploads/delete",
                    web::post().to(move |body: web::Json<DeleteAgentUploads>| {
                        let db = db_del.clone();
                        async move { delete_on(&db, "1", &body).await }
                    }),
                ),
        )
        .await;

        // 4 MiB UTF-16LE BOM raw (~5.6 MB base64 JSON) -> 2 MiB normalized UTF-8 passes.
        let mut raw_utf16 = vec![0xFF_u8, 0xFE];
        for _ in 0..((2 * 1024 * 1024) - 2) {
            raw_utf16.extend_from_slice(&u16::from(b'a').to_le_bytes());
        }
        let req = test::TestRequest::post()
            .uri("/api/my/ai-agent-uploads")
            .set_json(serde_json::json!({
                "file_name": "../dir/logs/big.log",
                "content_base64": STANDARD.encode(&raw_utf16),
            }))
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert_eq!(resp.status(), actix_web::http::StatusCode::OK);
        let json: serde_json::Value = test::read_body_json(resp).await;
        assert_eq!(json["success"], true);
        let first_id = json["data"]["upload_id"].as_str().unwrap().to_owned();
        assert_eq!(json["data"]["file_name"], "big.log");
        assert_eq!(json["data"]["media_type"], "text/plain");
        assert_eq!(json["data"]["size_bytes"], (2 * 1024 * 1024) - 2);

        // Empty / oversized -> AI_UPLOAD_TOO_LARGE (122).
        let empty = read_json(
            stage_on(
                &db,
                "1",
                &UploadAgentFile {
                    file_name: "empty.txt".into(),
                    content_base64: STANDARD.encode(b""),
                },
            )
            .await,
        )
        .await;
        assert_eq!(empty["code"], DeskErrorCode::AI_UPLOAD_TOO_LARGE.code());

        // Binary / invalid UTF-8 -> AI_UPLOAD_UNSUPPORTED (123).
        let binary = read_json(
            stage_on(
                &db,
                "1",
                &UploadAgentFile {
                    file_name: "bin.dat".into(),
                    content_base64: STANDARD.encode([0_u8, 1, 2, 3]),
                },
            )
            .await,
        )
        .await;
        assert_eq!(binary["code"], DeskErrorCode::AI_UPLOAD_UNSUPPORTED.code());

        // Reach 16 staged cap -> 17th fails with AI_UPLOAD_LIMIT_REACHED (124).
        for i in 1..16 {
            let ok = read_json(
                stage_on(
                    &db,
                    "1",
                    &UploadAgentFile {
                        file_name: format!("f{i}.txt"),
                        content_base64: STANDARD.encode(b"ok\n"),
                    },
                )
                .await,
            )
            .await;
            assert_eq!(ok["success"], true);
        }
        let capped = read_json(
            stage_on(
                &db,
                "1",
                &UploadAgentFile {
                    file_name: "f17.txt".into(),
                    content_base64: STANDARD.encode(b"ok\n"),
                },
            )
            .await,
        )
        .await;
        assert_eq!(
            capped["code"],
            DeskErrorCode::AI_UPLOAD_LIMIT_REACHED.code()
        );

        // Deleting first_id frees a staged slot.
        let del_req = test::TestRequest::post()
            .uri("/api/my/ai-agent-uploads/delete")
            .set_json(serde_json::json!({ "upload_ids": [first_id] }))
            .to_request();
        let del_resp: serde_json::Value =
            test::read_body_json(test::call_service(&app, del_req).await).await;
        assert_eq!(del_resp["success"], true);
        let after_del = read_json(
            stage_on(
                &db,
                "1",
                &UploadAgentFile {
                    file_name: "f18.txt".into(),
                    content_base64: STANDARD.encode(b"ok\n"),
                },
            )
            .await,
        )
        .await;
        assert_eq!(after_del["success"], true);
    }

    #[actix_web::test]
    async fn upload_controller_stages_png_image_and_serves_only_images_from_image_route() {
        use desk_diagnose_core::conversation_attachment::upload::{
            PreparedUpload, attachment_record,
        };
        use sea_orm::{ActiveModelTrait, Set};

        let dir = std::env::temp_dir().join(format!("upload-img-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let url = format!("sqlite://{}?mode=rwc", dir.join("test.db").display());
        let db = crate::config::test_support::Database::connect(&url)
            .await
            .unwrap();
        crate::db::initialize_schema(&db).await.unwrap();

        let mut png = vec![
            0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, // PNG signature
            0x00, 0x00, 0x00, 0x0D, b'I', b'H', b'D', b'R', // IHDR length + type
            0x00, 0x00, 0x00, 0x02, // width = 2
            0x00, 0x00, 0x00, 0x01, // height = 1
            0x08, 0x02, 0x00, 0x00, 0x00, // bit depth, color type, comp, filter, interlace
            0x00, 0x00, 0x00, 0x00, // CRC placeholder
        ];
        let staged = read_json(
            stage_on(
                &db,
                "1",
                &UploadAgentFile {
                    file_name: "shot.txt".into(),
                    content_base64: STANDARD.encode(&png),
                },
            )
            .await,
        )
        .await;
        assert_eq!(staged["success"], true);
        assert_eq!(staged["data"]["kind"], "image");
        assert_eq!(staged["data"]["media_type"], "image/png");
        assert_eq!(staged["data"]["width"], 2);
        assert_eq!(staged["data"]["height"], 1);
        assert!(staged["data"]["line_count"].is_null());

        let scope = desk_agent_protocol::AgentScope {
            granted: vec![],
            expires_at: None,
            policy_name: None,
        };
        let mut session = desk_diagnose_core::session::PersistedAgentSession::new(
            "conv-img-route",
            "1",
            "",
            1,
            scope,
            "now",
        );
        session.adopt_client_metadata(
            Some("client-img-route"),
            desk_diagnose_core::session::AgentSessionSurface::AiAgent,
        );
        crate::entity::agent_session::ActiveModel {
            conversation_id: Set(session.conversation_id.clone()),
            actor_id: Set(session.actor_id.clone()),
            device_id: Set(session.device_id.clone()),
            state_json: Set(session.encode_json_for_storage().unwrap()),
            version: Set(session.version),
            lease_token: Set(session.lease_token as i64),
            created_at: Set(desk_agent_data_store::datetime::utc_now()),
            updated_at: Set(desk_agent_data_store::datetime::utc_now()),
            ..Default::default()
        }
        .insert(&db)
        .await
        .unwrap();

        let img_prepared = PreparedUpload {
            file_name: "photo.png".into(),
            kind: desk_diagnose_core::conversation_attachment::ContentKind::Image,
            media_type: "image/png".into(),
            size_bytes: png.len() as u64,
            content: std::mem::take(&mut png),
            line_count: None,
            width: Some(2),
            height: Some(1),
        };
        let img_record = attachment_record(
            "owner-img-1",
            &session.conversation_id,
            "1",
            "",
            "msg-1",
            None,
            &img_prepared,
            1000,
        )
        .unwrap();
        let txt_prepared = PreparedUpload {
            file_name: "note.txt".into(),
            kind: desk_diagnose_core::conversation_attachment::ContentKind::Text,
            media_type: "text/plain".into(),
            content: b"hello".to_vec(),
            size_bytes: 5,
            line_count: Some(1),
            width: None,
            height: None,
        };
        let txt_record = attachment_record(
            "owner-txt-1",
            &session.conversation_id,
            "1",
            "",
            "msg-1",
            None,
            &txt_prepared,
            1001,
        )
        .unwrap();
        let txn = crate::db::begin_write(&db, crate::entity::agent_session::Entity)
            .await
            .unwrap();
        crate::agent_attachment_store::insert_in(&txn, &session, &[img_record, txt_record])
            .await
            .unwrap();
        txn.commit().await.unwrap();

        let img_resp =
            super::super::images::read_image_on(&db, "1", "conv-img-route", "owner-img-1").await;
        assert_eq!(img_resp.status(), actix_web::http::StatusCode::OK);
        assert_eq!(
            img_resp
                .headers()
                .get(actix_web::http::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
            Some("image/png")
        );

        let txt_resp =
            super::super::images::read_image_on(&db, "1", "conv-img-route", "owner-txt-1").await;
        assert_eq!(txt_resp.status(), actix_web::http::StatusCode::NOT_FOUND);

        db.close().await.unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }
}
