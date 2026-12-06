//! Identical owner HTTP request shapes for OSS and Manager.
use desk_agent_protocol::file_recovery::{
    FileRecoveryFailure, FileRecoveryOutcome, FileRecoveryReply, FileRecoveryRequest,
};
use desk_utils::{error::DeskErrorCode, rest::RestResponse};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

/// Download errors remain typed JSON, never an empty or mislabeled ZIP.
pub fn download_failure(
    reason: desk_agent_protocol::file_recovery::FileRecoveryFailure,
) -> actix_web::HttpResponse {
    actix_web::HttpResponse::Ok()
        .insert_header((actix_web::http::header::CACHE_CONTROL, "no-store"))
        .insert_header(("x-content-type-options", "nosniff"))
        .json(RestResponse::failed_with_data(
            DeskErrorCode::PRECONDITION_FAILED,
            Some("File backup export failed".into()),
            Some(reason),
        ))
}

/// Preserve transport failure categories without exposing connection internals.
pub fn download_request_failure(
    error: crate::service::file_recovery::RecoveryRequestError,
) -> actix_web::HttpResponse {
    download_failure(error.reason())
}

/// A business failure of a manage request: the business code and the stable
/// reason clients show. Each failure site decides both while it still knows why.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ManageFailure {
    pub code: DeskErrorCode,
    pub reason: FileRecoveryFailure,
}

impl ManageFailure {
    pub fn new(code: DeskErrorCode, reason: FileRecoveryFailure) -> Self {
        Self { code, reason }
    }

    pub fn precondition(reason: FileRecoveryFailure) -> Self {
        Self::new(DeskErrorCode::PRECONDITION_FAILED, reason)
    }

    /// A device reply; a device `Unavailable` is a failure with the device's reason.
    pub fn check_reply(reply: FileRecoveryReply) -> Result<FileRecoveryReply, Self> {
        match reply.outcome {
            FileRecoveryOutcome::Unavailable { reason } => Err(Self::precondition(reason)),
            _ => Ok(reply),
        }
    }
}

impl From<crate::service::file_recovery::RecoveryRequestError> for ManageFailure {
    fn from(error: crate::service::file_recovery::RecoveryRequestError) -> Self {
        Self::precondition(error.reason())
    }
}

/// HTTP 200 + `success=false` + the failure reason as `data`, never cached.
pub fn manage_failure(failure: ManageFailure) -> actix_web::HttpResponse {
    actix_web::HttpResponse::Ok()
        .insert_header((actix_web::http::header::CACHE_CONTROL, "no-store"))
        .json(RestResponse::failed_with_data(
            failure.code,
            Some("File recovery is unavailable; refresh the device and conversation state".into()),
            Some(failure.reason),
        ))
}

/// Writes the result of a manage request.
pub fn manage_response(
    result: Result<FileRecoveryReply, ManageFailure>,
) -> actix_web::HttpResponse {
    match result {
        Ok(reply) => actix_web::HttpResponse::Ok()
            .insert_header((actix_web::http::header::CACHE_CONTROL, "no-store"))
            .json(RestResponse::succeed_with_data(reply)),
        Err(failure) => manage_failure(failure),
    }
}

// Describes the response schema only; handlers write the two shapes directly.
/// The `data` of a manage response: the device reply on success, the failure
/// reason otherwise.
#[derive(Serialize, ToSchema)]
#[serde(untagged)]
pub enum FileRecoveryManageData {
    Reply(Box<FileRecoveryReply>),
    Failure(FileRecoveryFailure),
}

#[cfg(test)]
mod tests {
    #[actix_web::test]
    async fn download_transport_errors_are_typed_and_never_zip() {
        use crate::service::file_recovery::RecoveryRequestError::*;
        for (error, expected) in [
            (Offline, "worker_unavailable"),
            (Timeout, "worker_unavailable"),
            (Capacity, "busy"),
            (InvalidRequest, "invalid_request"),
            (InvalidReply, "storage_unavailable"),
        ] {
            let response = super::download_request_failure(error);
            assert!(response.headers().get("content-disposition").is_none());
            let bytes = actix_web::body::to_bytes(response.into_body())
                .await
                .unwrap();
            let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(body["success"], false);
            assert_eq!(body["data"], expected);
        }
    }
    async fn body(response: actix_web::HttpResponse) -> (u16, String, serde_json::Value) {
        let status = response.status().as_u16();
        let cache = response
            .headers()
            .get("cache-control")
            .unwrap()
            .to_str()
            .unwrap()
            .to_owned();
        let bytes = actix_web::body::to_bytes(response.into_body())
            .await
            .unwrap();
        (status, cache, serde_json::from_slice(&bytes).unwrap())
    }

    #[actix_web::test]
    async fn manage_failures_are_business_failures_with_a_stable_reason() {
        use super::*;
        let (status, cache, value) = body(manage_failure(ManageFailure::new(
            DeskErrorCode::DEVICE_NOT_FOUND,
            FileRecoveryFailure::Unauthorized,
        )))
        .await;
        assert_eq!((status, cache.as_str()), (200, "no-store"));
        assert_eq!(value["success"], false);
        assert_eq!(value["code"], DeskErrorCode::DEVICE_NOT_FOUND.code());
        assert_eq!(value["data"], "unauthorized");
        // A device refusal keeps the device's reason.
        let refused = FileRecoveryReply {
            authority: "a".repeat(64),
            os_user: "501".into(),
            outcome: FileRecoveryOutcome::Unavailable {
                reason: FileRecoveryFailure::MaterialExpired,
            },
        };
        let (status, cache, value) =
            body(manage_response(ManageFailure::check_reply(refused))).await;
        assert_eq!((status, cache.as_str()), (200, "no-store"));
        assert_eq!(value["success"], false);
        assert_eq!(value["code"], DeskErrorCode::PRECONDITION_FAILED.code());
        assert_eq!(value["data"], "material_expired");
        // Transport failures keep their categories.
        use crate::service::file_recovery::RecoveryRequestError::*;
        for (error, expected) in [
            (Offline, FileRecoveryFailure::WorkerUnavailable),
            (Timeout, FileRecoveryFailure::WorkerUnavailable),
            (Capacity, FileRecoveryFailure::Busy),
            (InvalidRequest, FileRecoveryFailure::InvalidRequest),
            (InvalidReply, FileRecoveryFailure::StorageUnavailable),
        ] {
            assert_eq!(
                ManageFailure::from(error),
                ManageFailure::precondition(expected)
            );
        }
        let policy = FileRecoveryReply {
            authority: "a".repeat(64),
            os_user: "501".into(),
            outcome: FileRecoveryOutcome::Cleanup {
                report: desk_agent_protocol::file_recovery::FileRecoveryCleanupDto {
                    pending_files: 0,
                    unknown_outcomes: 0,
                },
            },
        };
        let (status, cache, value) =
            body(manage_response(ManageFailure::check_reply(policy))).await;
        assert_eq!((status, cache.as_str()), (200, "no-store"));
        assert_eq!(value["success"], true);
        assert_eq!(value["data"]["outcome"]["kind"], "cleanup");
    }

    #[actix_web::test]
    async fn download_failure_preserves_category_without_zip_headers() {
        let response = super::download_failure(
            desk_agent_protocol::file_recovery::FileRecoveryFailure::ClockChanged,
        );
        assert_eq!(response.headers().get("cache-control").unwrap(), "no-store");
        assert_eq!(
            response.headers().get("content-type").unwrap(),
            "application/json"
        );
        assert!(response.headers().get("content-disposition").is_none());
        let bytes = actix_web::body::to_bytes(response.into_body())
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["success"], false);
        assert_eq!(body["data"], "clock_changed");
    }
}
#[derive(Clone, Debug, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct FileRecoveryManagementBody {
    pub connection: String,
    /// Manager public device handle. OSS resolves the authenticated connection.
    pub device_id: Option<String>,
    pub request: FileRecoveryRequest,
}
#[derive(Clone, Debug, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct FileRecoveryDownloadBody {
    pub connection: String,
    pub device_id: Option<String>,
    pub conversation_id: String,
    pub recovery_id: String,
    /// Which file of the record; records of one file have only entry 0.
    #[serde(default)]
    pub entry: u32,
    pub expected_authority: Option<String>,
    pub expected_os_user: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct FileRecoveryCleanupQuery {
    pub after: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, ToSchema)]
pub struct FileRecoveryCleanupStatus {
    pub conversation_id: String,
    pub created_at_unix_ms: i64,
    pub next_attempt_at_unix_ms: i64,
    pub attempts: i64,
    /// A fixed, user-readable category; never a remote raw error or filesystem path.
    pub reason: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, ToSchema)]
pub struct FileRecoveryCleanupPage {
    pub records: Vec<FileRecoveryCleanupStatus>,
    pub next_cursor: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct FileRecoveryCleanupRetryBody {
    pub conversation_id: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, ToSchema)]
pub struct FileRecoveryCleanupRetryResult {
    /// The queue was made due. This is not confirmation of filesystem cleanup.
    pub scheduled: bool,
}

pub fn cleanup_reason(value: Option<&str>) -> String {
    match value {
        Some("offline" | "timeout" | "identity_changed" | "cleanup_pending" | "unavailable") => {
            value.unwrap().to_owned()
        }
        _ => "waiting".to_owned(),
    }
}
