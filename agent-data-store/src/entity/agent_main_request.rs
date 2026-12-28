use sea_orm::entity::prelude::*;

/// Intake is durable before the request joins the native agent session.
#[sea_orm::model]
#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "agent_main_request")]
pub struct Model {
    #[sea_orm(primary_key)]
    pub id: i64,
    #[sea_orm(unique_key = "request_id")]
    pub request_id: String,
    #[sea_orm(indexed)]
    pub conversation_id: String,
    #[sea_orm(indexed)]
    pub actor_id: String,
    pub client_message_id: String,
    pub submission_sha256: String,
    #[sea_orm(indexed)]
    pub state: String,
    pub failure: Option<String>,
    /// Retained until native claim, or until the first planning dispatch for adjustments.
    pub pending_input_json: Option<String>,
    /// The authenticated connection that submitted this input, for live output.
    pub reply_connection_id: Option<String>,
    pub coordinated: bool,
    pub first_dispatch_json: Option<String>,
    pub first_worker_request_id: Option<String>,
    pub coordination_attempts: i32,
    pub retry_at_ms: Option<i64>,
    /// Activation attempts that ended before native admission.
    #[sea_orm(default_value = 0)]
    pub activation_attempts: i32,
    /// Backoff after a failed activation; separate from the coordination and
    /// paused-source deferral in `retry_at_ms`.
    pub activation_retry_at_ms: Option<i64>,
    /// Fencing token of the latest activation attempt that took over this
    /// row. Only that attempt can record a failed activation.
    #[sea_orm(default_value = 0)]
    pub activation_claim: i64,
    /// The `DeskErrorCode` recorded when activation failed for good.
    pub failure_error_code: Option<i32>,
    pub input_revision: Option<i64>,
    /// Set only for accepted revisions, including a promoted independent input.
    pub steer_target_json: Option<String>,
    pub steering_head_id: Option<String>,
    pub steering_lease: Option<i64>,
    #[sea_orm(default_value = false)]
    pub deferred_input_review: bool,
    pub accepted_at_ms: i64,
    pub updated_at_ms: i64,
}

impl ActiveModelBehavior for ActiveModel {}
