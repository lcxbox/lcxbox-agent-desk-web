//! Local-owner configuration and behavioral probe for the independent OSS
//! permission reviewer. The secret is write-only; no device tool is available
//! during a review or its probe.

use std::time::Instant;

use actix_web::{HttpResponse, delete, get, post, put, web};
use desk_diagnose_core::approval_review::{
    APPROVAL_REVIEW_SYSTEM_PROMPT, ApprovalProbeError, approval_probe_cases, review_user_prompt,
    validate_approval_probe_observed,
};
use desk_diagnose_core::chat::{ChatMessage, ChatRole, ModelTurn, StopReason};
use desk_diagnose_core::model_profile::{
    DEFAULT_RUNTIME_MAX_OUTPUT_TOKENS, MODEL_PROFILE_SCHEMA_VERSION, ModelUseCase,
    OutputLimitField, ReasoningContract, WireProtocol,
};
use desk_diagnose_core::prompt::ResponseFormatSpec;
use desk_diagnose_core::seam::{ModelRequest, ModelSeam, NullTurnSink};
use desk_utils::error::DeskErrorCode;
use desk_utils::rest::RestResponse;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use crate::approval_model_provider::{
    self, ApprovalGatewaySnapshotPublic, ApprovalModelConfig, ApprovalModelReuseParams,
    ApprovalModelUpdate, validate_provider_url,
};
use crate::config::ConfigConnection;
use crate::controller::model_provider::DeleteGatewayProfileQuery;
use crate::error::DeskSignalError;
use crate::gateway_profiles::{
    ApiKeyInput, ApprovalGatewayProfilesConfig, MAX_SAVED_PROFILES, NormalizedBaseUrl,
    ProbeObservationStatus, SavedApprovalGatewayProfile, check_normalized_provider_url,
    endpoint_binding_key, normalized_name_key, parse_canonical_i64, parse_canonical_u64,
    replace_approval_gateway_from_profile, sync_approval_profile_from_gateway,
    validate_active_gateway, validate_api_key_value, validate_model_name, validate_profile_name,
    validate_request_options_size,
};
use crate::model_dial::{SignalModelSeam, configured_enforce_public_tls, configured_ssrf_mode};
use crate::model_provider::{ModelProbeObservation, ResponseFormatMode};

pub const TAG: &str = "ApprovalModelProvider";

fn default_runtime_max_output_tokens() -> i64 {
    DEFAULT_RUNTIME_MAX_OUTPUT_TOKENS
}

fn no_store_ok<T: Serialize + ToSchema>(value: T) -> HttpResponse {
    HttpResponse::Ok()
        .insert_header(("Cache-Control", "no-store"))
        .json(RestResponse::succeed_with_data(value))
}

fn reject_invalid(error: impl std::fmt::Display) -> DeskSignalError {
    DeskSignalError::new_custom_error(DeskErrorCode::INVALID_PARAMS, &error.to_string())
}

fn precondition_failed(message: impl AsRef<str>) -> DeskSignalError {
    DeskSignalError::new_custom_error(DeskErrorCode::PRECONDITION_FAILED, message.as_ref())
}

#[derive(Deserialize, ToSchema)]
#[serde(tag = "target", rename_all = "snake_case", deny_unknown_fields)]
pub enum ApprovalModelProbeParams {
    SavedProfile {
        profile_id: String,
        #[schema(value_type = String)]
        expected_profiles_revision: String,
        model: String,
        #[schema(value_type = Object)]
        request_options: serde_json::Value,
        #[schema(value_type = String)]
        reasoning_contract: ReasoningContract,
        anthropic_prefix_binding: bool,
        #[schema(value_type = String)]
        output_limit_field: OutputLimitField,
        runtime_max_output_tokens: i64,
        #[schema(minimum = 4096, maximum = 16777216)]
        max_context_tokens: i64,
    },
    Draft {
        #[schema(value_type = String)]
        wire_protocol: WireProtocol,
        model: String,
        base_url: String,
        api_key: Option<String>,
        #[schema(value_type = Object)]
        request_options: serde_json::Value,
        #[schema(value_type = String)]
        reasoning_contract: ReasoningContract,
        anthropic_prefix_binding: bool,
        #[schema(value_type = String)]
        output_limit_field: OutputLimitField,
        runtime_max_output_tokens: i64,
        #[schema(minimum = 4096, maximum = 16777216)]
        max_context_tokens: i64,
    },
}

#[derive(Serialize, ToSchema)]
pub struct ApprovalModelProbeDto {
    pub attempts: u64,
    pub format_retries: u64,
    pub latency_ms: u64,
    pub validated_capabilities: Vec<String>,
    pub reasoning_observed: bool,
    pub reasoning_tokens: Option<i64>,
    pub observation_status: ProbeObservationStatus,
}

#[derive(Clone, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct CreateApprovalGatewayProfileRequest {
    #[schema(value_type = String)]
    pub expected_profiles_revision: String,
    #[serde(default)]
    #[schema(value_type = Option<String>)]
    pub expected_configuration_revision: Option<String>,
    #[serde(default)]
    #[schema(value_type = Option<String>)]
    pub expected_connection_revision: Option<String>,
    #[serde(default)]
    #[schema(value_type = Option<String>)]
    pub expected_profile_revision: Option<String>,
    #[serde(default)]
    pub activate: bool,
    pub name: String,
    #[schema(value_type = String)]
    pub wire_protocol: WireProtocol,
    pub model: String,
    pub base_url: String,
    pub api_key: ApiKeyInput,
    #[serde(default)]
    #[schema(value_type = Option<Object>)]
    pub request_options: Option<serde_json::Value>,
    #[serde(default)]
    #[schema(value_type = Option<String>)]
    pub reasoning_contract: Option<ReasoningContract>,
    #[serde(default)]
    pub anthropic_prefix_binding: Option<bool>,
    #[schema(value_type = String)]
    pub output_limit_field: OutputLimitField,
    #[serde(default = "default_runtime_max_output_tokens")]
    pub runtime_max_output_tokens: i64,
    #[schema(minimum = 4096, maximum = 16777216)]
    pub max_context_tokens: i64,
}

#[derive(Clone, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct UpdateApprovalGatewayProfileRequest {
    #[schema(value_type = String)]
    pub expected_profiles_revision: String,
    #[serde(default)]
    #[schema(value_type = Option<String>)]
    pub expected_configuration_revision: Option<String>,
    #[serde(default)]
    #[schema(value_type = Option<String>)]
    pub expected_connection_revision: Option<String>,
    #[serde(default)]
    #[schema(value_type = Option<String>)]
    pub expected_profile_revision: Option<String>,
    pub name: String,
    #[schema(value_type = String)]
    pub wire_protocol: WireProtocol,
    pub model: String,
    pub base_url: String,
    #[serde(default)]
    pub api_key: Option<String>,
    #[schema(value_type = Object)]
    pub request_options: serde_json::Value,
    #[schema(value_type = String)]
    pub reasoning_contract: ReasoningContract,
    pub anthropic_prefix_binding: bool,
    #[schema(value_type = String)]
    pub output_limit_field: OutputLimitField,
    pub runtime_max_output_tokens: i64,
    #[schema(minimum = 4096, maximum = 16777216)]
    pub max_context_tokens: i64,
}

#[derive(Clone, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ActivateApprovalGatewayProfileRequest {
    #[schema(value_type = String)]
    pub expected_profiles_revision: String,
    #[schema(value_type = String)]
    pub expected_configuration_revision: String,
    #[schema(value_type = String)]
    pub expected_connection_revision: String,
    #[schema(value_type = String)]
    pub expected_profile_revision: String,
}

fn validate_ssrf_url(base_url: &NormalizedBaseUrl) -> Result<(), DeskSignalError> {
    check_normalized_provider_url(
        base_url,
        configured_ssrf_mode(),
        configured_enforce_public_tls(),
    )
    .map_err(|_| reject_invalid("approval model base_url is not permitted"))
}

fn require_active_revisions(
    configuration: Option<&str>,
    connection: Option<&str>,
    profile: Option<&str>,
) -> Result<(i64, i64, i64), DeskSignalError> {
    let conf = configuration
        .ok_or_else(|| precondition_failed("approval model configuration revision is required"))?;
    let conn = connection
        .ok_or_else(|| precondition_failed("approval model connection revision is required"))?;
    let prof = profile
        .ok_or_else(|| precondition_failed("approval model profile revision is required"))?;
    Ok((
        parse_canonical_i64(conf).map_err(reject_invalid)?,
        parse_canonical_i64(conn).map_err(reject_invalid)?,
        parse_canonical_i64(prof).map_err(reject_invalid)?,
    ))
}

fn probe_failure(error: ApprovalProbeError, turn: &ModelTurn, limit: i64) -> DeskSignalError {
    let (code, message) = match error {
        ApprovalProbeError::Protocol if turn.stop_reason == StopReason::MaxTokens => (
            DeskErrorCode::AI_APPROVAL_PROBE_OUTPUT_TRUNCATED,
            format!(
                "approval model probe output was truncated at the configured limit of {limit} tokens; increase runtime_max_output_tokens, save and retry"
            ),
        ),
        ApprovalProbeError::Protocol => (
            DeskErrorCode::SYSTEM_ERROR,
            format!(
                "approval model probe did not finish with one text decision: stop_reason={:?}, tool_call_count={}",
                turn.stop_reason,
                turn.tool_calls.len()
            ),
        ),
        ApprovalProbeError::Decision(error) => (
            DeskErrorCode::SYSTEM_ERROR,
            format!("approval model returned an invalid probe decision: {error:?}"),
        ),
        ApprovalProbeError::Verdict => (
            DeskErrorCode::SYSTEM_ERROR,
            "approval model returned the wrong probe verdict".into(),
        ),
    };
    DeskSignalError::new_custom_error(code, &message)
}

async fn finalize_committed_snapshot(
    db: &crate::config::connection::DatabaseConnection,
    mut active: ApprovalModelConfig,
    profiles: ApprovalGatewayProfilesConfig,
) -> Result<ApprovalGatewaySnapshotPublic, DeskSignalError> {
    approval_model_provider::attach_probe_observation(db, &mut active).await?;
    Ok(ApprovalGatewaySnapshotPublic {
        active: active.public_view(),
        profiles: profiles.public_view(),
    })
}

pub(crate) async fn get_approval_model_provider_on(
    db: &crate::config::connection::DatabaseConnection,
) -> Result<ApprovalGatewaySnapshotPublic, DeskSignalError> {
    let (active, profiles) = approval_model_provider::load_snapshot(&db.read()).await?;
    Ok(ApprovalGatewaySnapshotPublic {
        active: active.public_view(),
        profiles: profiles.public_view(),
    })
}

#[utoipa::path(
    tag = TAG,
    summary = "Query masked independent approval model configuration and saved profiles",
    responses((status = 200, body = RestResponse<ApprovalGatewaySnapshotPublic>)),
)]
#[get("/approval-provider")]
pub async fn get_approval_model_provider() -> Result<HttpResponse, DeskSignalError> {
    Ok(no_store_ok(
        get_approval_model_provider_on(crate::db::get_db()).await?,
    ))
}

#[utoipa::path(
    tag = TAG,
    summary = "List saved approval model gateway profiles and active configuration snapshot",
    responses((status = 200, body = RestResponse<ApprovalGatewaySnapshotPublic>)),
)]
#[get("/approval-provider/profiles")]
pub async fn list_approval_model_provider_profiles() -> Result<HttpResponse, DeskSignalError> {
    Ok(no_store_ok(
        get_approval_model_provider_on(crate::db::get_db()).await?,
    ))
}

pub(crate) async fn update_approval_model_provider_on(
    db: &crate::config::connection::DatabaseConnection,
    update: ApprovalModelUpdate,
) -> Result<ApprovalGatewaySnapshotPublic, DeskSignalError> {
    let expected_configuration =
        parse_canonical_i64(&update.expected_configuration_revision).map_err(reject_invalid)?;
    let expected_connection =
        parse_canonical_i64(&update.expected_connection_revision).map_err(reject_invalid)?;
    let expected_profile =
        parse_canonical_i64(&update.expected_profile_revision).map_err(reject_invalid)?;
    let expected_profiles_revision =
        parse_canonical_u64(&update.expected_profiles_revision).map_err(reject_invalid)?;

    let (committed_active, committed_profiles) = db
        .config_context()
        .update::<_, DeskSignalError, _>(|candidate| {
            let current = &candidate.approval_gateway;
            if (
                current.configuration_revision,
                current.gateway.connection_revision,
                current.gateway.profile_revision,
                candidate.approval_gateway_profiles.revision,
            ) != (
                expected_configuration,
                expected_connection,
                expected_profile,
                expected_profiles_revision,
            ) {
                return Err(precondition_failed(
                    "approval model configuration revision conflict",
                ));
            }
            if current.gateway.api_key_set() && update.api_key.is_none() {
                let proto_changed = update
                    .wire_protocol
                    .is_some_and(|p| Some(p) != current.gateway.wire_protocol);
                let url_changed = match (&update.base_url, current.gateway.base_url.as_deref()) {
                    (Some(next_raw), Some(curr_raw)) => {
                        let next_url =
                            NormalizedBaseUrl::parse(next_raw).map_err(reject_invalid)?;
                        let curr_url =
                            NormalizedBaseUrl::parse(curr_raw).map_err(reject_invalid)?;
                        next_url != curr_url
                    }
                    (Some(_), None) => true,
                    (None, _) => false,
                };
                if proto_changed || url_changed {
                    return Err(reject_invalid(
                        "changing wire_protocol or base_url requires explicitly providing a new api_key or clearing it",
                    ));
                }
            }

            let mut next = current.clone();
            next.try_apply_update(update).map_err(reject_invalid)?;
            validate_active_gateway(&next.gateway, None, true)
                .map_err(|e| reject_invalid(e.to_string()))?;
            validate_provider_url(&next)?;

            if let Some(active_id) = candidate.approval_gateway_profiles.active_profile_id.clone()
            {
                let mut list_changed = false;
                if next.gateway.api_key.is_none() {
                    if let Some(profile) = candidate
                        .approval_gateway_profiles
                        .profiles
                        .iter_mut()
                        .find(|p| p.id == active_id)
                    {
                        profile.api_key = None;
                    }
                    candidate.approval_gateway_profiles.active_profile_id = None;
                    list_changed = true;
                } else if let Some(profile) = candidate
                    .approval_gateway_profiles
                    .profiles
                    .iter_mut()
                    .find(|p| p.id == active_id)
                {
                    list_changed = sync_approval_profile_from_gateway(profile, &next.gateway)
                        .map_err(reject_invalid)?;
                }
                if list_changed {
                    candidate.approval_gateway_profiles.revision = candidate
                        .approval_gateway_profiles
                        .revision
                        .checked_add(1)
                        .ok_or_else(|| {
                            reject_invalid("approval_gateway_profiles revision overflow")
                        })?;
                }
            }

            candidate.approval_gateway = next;
            Ok(Some((
                approval_model_provider::project_from_snapshot(candidate),
                candidate.approval_gateway_profiles.clone(),
            )))
        })
        .await?
        .ok_or_else(|| precondition_failed("approval model configuration revision conflict"))?;

    finalize_committed_snapshot(db, committed_active, committed_profiles).await
}

#[utoipa::path(
    tag = TAG,
    summary = "Update independent approval model configuration",
    request_body = ApprovalModelUpdate,
    responses((status = 200, body = RestResponse<ApprovalGatewaySnapshotPublic>)),
)]
#[post("/approval-provider")]
pub async fn update_approval_model_provider(
    body: web::Json<ApprovalModelUpdate>,
) -> Result<HttpResponse, DeskSignalError> {
    Ok(no_store_ok(
        update_approval_model_provider_on(crate::db::get_db(), body.into_inner()).await?,
    ))
}

#[utoipa::path(
    tag = TAG,
    summary = "Copy the saved AI gateway into the independent approval model",
    request_body = ApprovalModelReuseParams,
    responses((status = 200, body = RestResponse<ApprovalGatewaySnapshotPublic>)),
)]
#[post("/approval-provider/reuse-ai-gateway")]
pub async fn reuse_ai_gateway_for_approval(
    body: web::Json<ApprovalModelReuseParams>,
) -> Result<HttpResponse, DeskSignalError> {
    let (active, profiles) =
        approval_model_provider::reuse_ai_gateway(crate::db::get_db(), &body).await?;
    Ok(no_store_ok(ApprovalGatewaySnapshotPublic {
        active: active.public_view(),
        profiles: profiles.public_view(),
    }))
}

pub(crate) async fn create_approval_model_provider_profile_on(
    db: &crate::config::connection::DatabaseConnection,
    req: CreateApprovalGatewayProfileRequest,
) -> Result<ApprovalGatewaySnapshotPublic, DeskSignalError> {
    let expected_profiles_revision =
        parse_canonical_u64(&req.expected_profiles_revision).map_err(reject_invalid)?;
    let needs_active_revisions =
        req.activate || matches!(req.api_key, ApiKeyInput::CopyFromActive {});
    let active_revisions = if needs_active_revisions {
        Some(require_active_revisions(
            req.expected_configuration_revision.as_deref(),
            req.expected_connection_revision.as_deref(),
            req.expected_profile_revision.as_deref(),
        )?)
    } else {
        None
    };

    let name = validate_profile_name(&req.name).map_err(reject_invalid)?;
    let model = validate_model_name(&req.model).map_err(reject_invalid)?;
    let normalized_url = NormalizedBaseUrl::parse(&req.base_url).map_err(reject_invalid)?;
    validate_ssrf_url(&normalized_url)?;
    let request_options = req.request_options.unwrap_or_else(|| serde_json::json!({}));
    validate_request_options_size(&request_options).map_err(reject_invalid)?;

    let (committed_active, committed_profiles) = db
        .config_context()
        .update::<_, DeskSignalError, _>(|candidate| {
            if candidate.approval_gateway_profiles.revision != expected_profiles_revision {
                return Err(precondition_failed(
                    "approval model profiles revision conflict",
                ));
            }
            if let Some((exp_conf, exp_conn, exp_prof)) = active_revisions {
                let current = &candidate.approval_gateway;
                if (
                    current.configuration_revision,
                    current.gateway.connection_revision,
                    current.gateway.profile_revision,
                ) != (exp_conf, exp_conn, exp_prof)
                {
                    return Err(precondition_failed(
                        "approval model configuration revision conflict",
                    ));
                }
            }
            if candidate.approval_gateway_profiles.profiles.len() >= MAX_SAVED_PROFILES {
                return Err(reject_invalid(format!(
                    "cannot save more than {MAX_SAVED_PROFILES} profiles"
                )));
            }
            let name_key = normalized_name_key(&name);
            if candidate
                .approval_gateway_profiles
                .profiles
                .iter()
                .any(|existing| normalized_name_key(&existing.name) == name_key)
            {
                return Err(reject_invalid("profile name already exists"));
            }

            let resolved_api_key = match req.api_key {
                ApiKeyInput::Set { value } => {
                    Some(validate_api_key_value(&value).map_err(reject_invalid)?)
                }
                ApiKeyInput::Empty {} => None,
                ApiKeyInput::CopyFromActive {} => {
                    let current = &candidate.approval_gateway.gateway;
                    if !current.api_key_set() {
                        return Err(precondition_failed(
                            "active approval gateway does not have an api_key to copy",
                        ));
                    }
                    let curr_url = current
                        .base_url
                        .as_deref()
                        .and_then(|u| NormalizedBaseUrl::parse(u).ok())
                        .ok_or_else(|| {
                            precondition_failed("active approval gateway base_url is missing")
                        })?;
                    if current.wire_protocol != Some(req.wire_protocol)
                        || endpoint_binding_key(req.wire_protocol, &curr_url)
                            != endpoint_binding_key(req.wire_protocol, &normalized_url)
                    {
                        return Err(reject_invalid(
                            "CopyFromActive requires matching wire_protocol and base_url",
                        ));
                    }
                    current.api_key.clone()
                }
                ApiKeyInput::CopyFromProfile { profile_id } => {
                    let source = candidate
                        .approval_gateway_profiles
                        .profiles
                        .iter()
                        .find(|p| p.id == profile_id)
                        .ok_or_else(|| reject_invalid("source profile not found"))?;
                    if !source.api_key_set() {
                        return Err(precondition_failed(
                            "source profile does not have an api_key to copy",
                        ));
                    }
                    let source_url = source.normalized_base_url().map_err(reject_invalid)?;
                    if source.wire_protocol != req.wire_protocol
                        || endpoint_binding_key(req.wire_protocol, &source_url)
                            != endpoint_binding_key(req.wire_protocol, &normalized_url)
                    {
                        return Err(reject_invalid(
                            "CopyFromProfile requires matching wire_protocol and base_url",
                        ));
                    }
                    source.api_key.clone()
                }
            };

            if req.activate && resolved_api_key.is_none() {
                return Err(reject_invalid(
                    "cannot activate a profile without an api_key",
                ));
            }

            let mut profile = SavedApprovalGatewayProfile {
                id: uuid::Uuid::new_v4().to_string(),
                name,
                wire_protocol: req.wire_protocol,
                model,
                base_url: normalized_url.as_str().to_string(),
                api_key: resolved_api_key,
                reasoning_contract: req.reasoning_contract.unwrap_or_default(),
                anthropic_prefix_binding: req.anthropic_prefix_binding.unwrap_or(false),
                profile_schema_version: MODEL_PROFILE_SCHEMA_VERSION,
                request_options,
                output_limit_field: req.output_limit_field,
                runtime_max_output_tokens: req.runtime_max_output_tokens,
                max_context_tokens: req.max_context_tokens,
            };
            profile.validate().map_err(reject_invalid)?;

            if req.activate {
                let (next_gateway, transition) = replace_approval_gateway_from_profile(
                    &candidate.approval_gateway.gateway,
                    &profile,
                )
                .map_err(reject_invalid)?;
                sync_approval_profile_from_gateway(&mut profile, &next_gateway)
                    .map_err(reject_invalid)?;
                if transition.connection_changed || transition.profile_changed {
                    candidate.approval_gateway.configuration_revision = candidate
                        .approval_gateway
                        .configuration_revision
                        .checked_add(1)
                        .ok_or_else(|| {
                            reject_invalid("approval configuration_revision overflow")
                        })?;
                }
                candidate.approval_gateway.gateway = next_gateway;
                candidate.approval_gateway_profiles.active_profile_id = Some(profile.id.clone());
            }

            candidate.approval_gateway_profiles.profiles.push(profile);
            candidate.approval_gateway_profiles.revision = candidate
                .approval_gateway_profiles
                .revision
                .checked_add(1)
                .ok_or_else(|| reject_invalid("approval_gateway_profiles revision overflow"))?;

            Ok(Some((
                approval_model_provider::project_from_snapshot(candidate),
                candidate.approval_gateway_profiles.clone(),
            )))
        })
        .await?
        .ok_or_else(|| precondition_failed("approval model profiles revision conflict"))?;

    finalize_committed_snapshot(db, committed_active, committed_profiles).await
}

#[utoipa::path(
    tag = TAG,
    summary = "Create a saved approval model gateway profile",
    request_body = CreateApprovalGatewayProfileRequest,
    responses((status = 200, body = RestResponse<ApprovalGatewaySnapshotPublic>)),
)]
#[post("/approval-provider/profiles")]
pub async fn create_approval_model_provider_profile(
    body: web::Json<CreateApprovalGatewayProfileRequest>,
) -> Result<HttpResponse, DeskSignalError> {
    Ok(no_store_ok(
        create_approval_model_provider_profile_on(crate::db::get_db(), body.into_inner()).await?,
    ))
}

pub(crate) async fn update_approval_model_provider_profile_on(
    db: &crate::config::connection::DatabaseConnection,
    profile_id: String,
    req: UpdateApprovalGatewayProfileRequest,
) -> Result<ApprovalGatewaySnapshotPublic, DeskSignalError> {
    let expected_profiles_revision =
        parse_canonical_u64(&req.expected_profiles_revision).map_err(reject_invalid)?;
    let name = validate_profile_name(&req.name).map_err(reject_invalid)?;
    let model = validate_model_name(&req.model).map_err(reject_invalid)?;
    let normalized_url = NormalizedBaseUrl::parse(&req.base_url).map_err(reject_invalid)?;
    validate_ssrf_url(&normalized_url)?;
    validate_request_options_size(&req.request_options).map_err(reject_invalid)?;

    let (committed_active, committed_profiles) = db
        .config_context()
        .update::<_, DeskSignalError, _>(|candidate| {
            if candidate.approval_gateway_profiles.revision != expected_profiles_revision {
                return Err(precondition_failed(
                    "approval model profiles revision conflict",
                ));
            }
            let Some(idx) = candidate
                .approval_gateway_profiles
                .profiles
                .iter()
                .position(|p| p.id == profile_id)
            else {
                return Err(reject_invalid("approval model profile not found"));
            };
            let name_key = normalized_name_key(&name);
            if candidate
                .approval_gateway_profiles
                .profiles
                .iter()
                .enumerate()
                .any(|(i, p)| i != idx && normalized_name_key(&p.name) == name_key)
            {
                return Err(reject_invalid("profile name already exists"));
            }

            let existing = candidate.approval_gateway_profiles.profiles[idx].clone();
            let next_api_key = match req.api_key {
                None => {
                    if existing.api_key_set() {
                        let existing_url = existing.normalized_base_url().map_err(reject_invalid)?;
                        if existing.wire_protocol != req.wire_protocol
                            || endpoint_binding_key(req.wire_protocol, &existing_url)
                                != endpoint_binding_key(req.wire_protocol, &normalized_url)
                        {
                            return Err(reject_invalid(
                                "changing wire_protocol or base_url requires explicitly providing a new api_key or clearing it",
                            ));
                        }
                    }
                    existing.api_key.clone()
                }
                Some(ref raw) if raw.is_empty() => None,
                Some(raw) => Some(validate_api_key_value(&raw).map_err(reject_invalid)?),
            };

            let mut updated = SavedApprovalGatewayProfile {
                id: existing.id.clone(),
                name,
                wire_protocol: req.wire_protocol,
                model,
                base_url: normalized_url.as_str().to_string(),
                api_key: next_api_key,
                reasoning_contract: req.reasoning_contract,
                anthropic_prefix_binding: req.anthropic_prefix_binding,
                profile_schema_version: existing.profile_schema_version,
                request_options: req.request_options,
                output_limit_field: req.output_limit_field,
                runtime_max_output_tokens: req.runtime_max_output_tokens,
                max_context_tokens: req.max_context_tokens,
            };
            updated.validate().map_err(reject_invalid)?;

            let is_active = candidate
                .approval_gateway_profiles
                .active_profile_id
                .as_deref()
                == Some(profile_id.as_str());
            let mut active_binding_changed = false;
            if is_active {
                let (exp_conf, exp_conn, exp_prof) = require_active_revisions(
                    req.expected_configuration_revision.as_deref(),
                    req.expected_connection_revision.as_deref(),
                    req.expected_profile_revision.as_deref(),
                )?;
                let current = &candidate.approval_gateway;
                if (
                    current.configuration_revision,
                    current.gateway.connection_revision,
                    current.gateway.profile_revision,
                ) != (exp_conf, exp_conn, exp_prof)
                {
                    return Err(precondition_failed(
                        "approval model configuration revision conflict",
                    ));
                }
                let (next_gateway, transition) =
                    replace_approval_gateway_from_profile(&current.gateway, &updated)
                        .map_err(reject_invalid)?;
                sync_approval_profile_from_gateway(&mut updated, &next_gateway)
                    .map_err(reject_invalid)?;
                if transition.connection_changed || transition.profile_changed {
                    candidate.approval_gateway.configuration_revision = current
                        .configuration_revision
                        .checked_add(1)
                        .ok_or_else(|| {
                            reject_invalid("approval configuration_revision overflow")
                        })?;
                }
                candidate.approval_gateway.gateway = next_gateway;
                if updated.api_key.is_none() {
                    candidate.approval_gateway_profiles.active_profile_id = None;
                    active_binding_changed = true;
                }
            }

            let profile_changed = candidate.approval_gateway_profiles.profiles[idx] != updated;
            candidate.approval_gateway_profiles.profiles[idx] = updated;
            if profile_changed || active_binding_changed {
                candidate.approval_gateway_profiles.revision = candidate
                    .approval_gateway_profiles
                    .revision
                    .checked_add(1)
                    .ok_or_else(|| reject_invalid("approval_gateway_profiles revision overflow"))?;
            }

            Ok(Some((
                approval_model_provider::project_from_snapshot(candidate),
                candidate.approval_gateway_profiles.clone(),
            )))
        })
        .await?
        .ok_or_else(|| precondition_failed("approval model profiles revision conflict"))?;

    finalize_committed_snapshot(db, committed_active, committed_profiles).await
}

#[utoipa::path(
    tag = TAG,
    summary = "Update a saved approval model gateway profile",
    params(("id" = String, Path, description = "Profile ID")),
    request_body = UpdateApprovalGatewayProfileRequest,
    responses((status = 200, body = RestResponse<ApprovalGatewaySnapshotPublic>)),
)]
#[put("/approval-provider/profiles/{id}")]
pub async fn update_approval_model_provider_profile(
    path: web::Path<String>,
    body: web::Json<UpdateApprovalGatewayProfileRequest>,
) -> Result<HttpResponse, DeskSignalError> {
    Ok(no_store_ok(
        update_approval_model_provider_profile_on(
            crate::db::get_db(),
            path.into_inner(),
            body.into_inner(),
        )
        .await?,
    ))
}

pub(crate) async fn delete_approval_model_provider_profile_on(
    db: &crate::config::connection::DatabaseConnection,
    profile_id: String,
    expected_profiles_revision: &str,
) -> Result<ApprovalGatewaySnapshotPublic, DeskSignalError> {
    let expected_profiles_revision =
        parse_canonical_u64(expected_profiles_revision).map_err(reject_invalid)?;

    let (committed_active, committed_profiles) = db
        .config_context()
        .update::<_, DeskSignalError, _>(|candidate| {
            if candidate.approval_gateway_profiles.revision != expected_profiles_revision {
                return Err(precondition_failed(
                    "approval model profiles revision conflict",
                ));
            }
            let Some(idx) = candidate
                .approval_gateway_profiles
                .profiles
                .iter()
                .position(|p| p.id == profile_id)
            else {
                return Err(reject_invalid("approval model profile not found"));
            };
            candidate.approval_gateway_profiles.profiles.remove(idx);
            if candidate
                .approval_gateway_profiles
                .active_profile_id
                .as_deref()
                == Some(profile_id.as_str())
            {
                candidate.approval_gateway_profiles.active_profile_id = None;
            }
            candidate.approval_gateway_profiles.revision = candidate
                .approval_gateway_profiles
                .revision
                .checked_add(1)
                .ok_or_else(|| reject_invalid("approval_gateway_profiles revision overflow"))?;

            Ok(Some((
                approval_model_provider::project_from_snapshot(candidate),
                candidate.approval_gateway_profiles.clone(),
            )))
        })
        .await?
        .ok_or_else(|| precondition_failed("approval model profiles revision conflict"))?;

    finalize_committed_snapshot(db, committed_active, committed_profiles).await
}

#[utoipa::path(
    tag = TAG,
    summary = "Delete a saved approval model gateway profile",
    params(
        ("id" = String, Path, description = "Profile ID"),
        DeleteGatewayProfileQuery,
    ),
    responses((status = 200, body = RestResponse<ApprovalGatewaySnapshotPublic>)),
)]
#[delete("/approval-provider/profiles/{id}")]
pub async fn delete_approval_model_provider_profile(
    path: web::Path<String>,
    query: web::Query<DeleteGatewayProfileQuery>,
) -> Result<HttpResponse, DeskSignalError> {
    Ok(no_store_ok(
        delete_approval_model_provider_profile_on(
            crate::db::get_db(),
            path.into_inner(),
            &query.expected_profiles_revision,
        )
        .await?,
    ))
}

pub(crate) async fn activate_approval_model_provider_profile_on(
    db: &crate::config::connection::DatabaseConnection,
    profile_id: String,
    req: ActivateApprovalGatewayProfileRequest,
) -> Result<ApprovalGatewaySnapshotPublic, DeskSignalError> {
    let expected_profiles_revision =
        parse_canonical_u64(&req.expected_profiles_revision).map_err(reject_invalid)?;
    let expected_configuration =
        parse_canonical_i64(&req.expected_configuration_revision).map_err(reject_invalid)?;
    let expected_connection =
        parse_canonical_i64(&req.expected_connection_revision).map_err(reject_invalid)?;
    let expected_profile =
        parse_canonical_i64(&req.expected_profile_revision).map_err(reject_invalid)?;

    let (committed_active, committed_profiles) = db
        .config_context()
        .update::<_, DeskSignalError, _>(|candidate| {
            if candidate.approval_gateway_profiles.revision != expected_profiles_revision {
                return Err(precondition_failed(
                    "approval model profiles revision conflict",
                ));
            }
            let current = &candidate.approval_gateway;
            if (
                current.configuration_revision,
                current.gateway.connection_revision,
                current.gateway.profile_revision,
            ) != (
                expected_configuration,
                expected_connection,
                expected_profile,
            ) {
                return Err(precondition_failed(
                    "approval model configuration revision conflict",
                ));
            }
            let Some(idx) = candidate
                .approval_gateway_profiles
                .profiles
                .iter()
                .position(|p| p.id == profile_id)
            else {
                return Err(reject_invalid("approval model profile not found"));
            };
            let mut target = candidate.approval_gateway_profiles.profiles[idx].clone();
            if !target.api_key_set() {
                return Err(precondition_failed(
                    "cannot activate a profile without an api_key",
                ));
            }
            let normalized_url = target.normalized_base_url().map_err(reject_invalid)?;
            validate_ssrf_url(&normalized_url)?;

            let (next_gateway, transition) =
                replace_approval_gateway_from_profile(&current.gateway, &target)
                    .map_err(reject_invalid)?;
            let profile_changed = sync_approval_profile_from_gateway(&mut target, &next_gateway)
                .map_err(reject_invalid)?;
            let binding_changed = candidate
                .approval_gateway_profiles
                .active_profile_id
                .as_deref()
                != Some(profile_id.as_str());

            if transition.connection_changed || transition.profile_changed {
                candidate.approval_gateway.configuration_revision = current
                    .configuration_revision
                    .checked_add(1)
                    .ok_or_else(|| reject_invalid("approval configuration_revision overflow"))?;
            }
            candidate.approval_gateway.gateway = next_gateway;
            candidate.approval_gateway_profiles.profiles[idx] = target;
            candidate.approval_gateway_profiles.active_profile_id = Some(profile_id);
            if profile_changed || binding_changed {
                candidate.approval_gateway_profiles.revision = candidate
                    .approval_gateway_profiles
                    .revision
                    .checked_add(1)
                    .ok_or_else(|| reject_invalid("approval_gateway_profiles revision overflow"))?;
            }

            Ok(Some((
                approval_model_provider::project_from_snapshot(candidate),
                candidate.approval_gateway_profiles.clone(),
            )))
        })
        .await?
        .ok_or_else(|| precondition_failed("approval model configuration revision conflict"))?;

    finalize_committed_snapshot(db, committed_active, committed_profiles).await
}

#[utoipa::path(
    tag = TAG,
    summary = "Activate a saved approval model gateway profile",
    params(("id" = String, Path, description = "Profile ID")),
    request_body = ActivateApprovalGatewayProfileRequest,
    responses((status = 200, body = RestResponse<ApprovalGatewaySnapshotPublic>)),
)]
#[post("/approval-provider/profiles/{id}/activate")]
pub async fn activate_approval_model_provider_profile(
    path: web::Path<String>,
    body: web::Json<ActivateApprovalGatewayProfileRequest>,
) -> Result<HttpResponse, DeskSignalError> {
    Ok(no_store_ok(
        activate_approval_model_provider_profile_on(
            crate::db::get_db(),
            path.into_inner(),
            body.into_inner(),
        )
        .await?,
    ))
}

struct PreparedApprovalProbe {
    starting_active: ApprovalModelConfig,
    candidate: ApprovalModelConfig,
    eligible_for_observation: bool,
    retry_count: u32,
}

fn snapshot_matches_approval_probe(
    stored: &ApprovalModelConfig,
    candidate: &ApprovalModelConfig,
) -> bool {
    if !stored.gateway.is_configured() {
        return false;
    }
    let stored_url = stored
        .gateway
        .base_url
        .as_deref()
        .and_then(|u| NormalizedBaseUrl::parse(u).ok());
    let candidate_url = candidate
        .gateway
        .base_url
        .as_deref()
        .and_then(|u| NormalizedBaseUrl::parse(u).ok());
    stored.gateway.wire_protocol == candidate.gateway.wire_protocol
        && stored_url.is_some()
        && stored_url == candidate_url
        && stored.gateway.api_key == candidate.gateway.api_key
        && stored.gateway.model.as_deref().map(str::trim)
            == candidate.gateway.model.as_deref().map(str::trim)
        && stored.gateway.reasoning_contract == candidate.gateway.reasoning_contract
        && stored.gateway.anthropic_prefix_binding == candidate.gateway.anthropic_prefix_binding
        && stored.gateway.profile_schema_version == candidate.gateway.profile_schema_version
        && stored.gateway.request_options == candidate.gateway.request_options
        && stored.gateway.output_limit_field == candidate.gateway.output_limit_field
        && stored.gateway.runtime_max_output_tokens == candidate.gateway.runtime_max_output_tokens
        && stored.gateway.max_context_tokens == candidate.gateway.max_context_tokens
}

fn prepare_approval_probe(
    stored: &ApprovalModelConfig,
    profiles: &ApprovalGatewayProfilesConfig,
    retry_count: u32,
    params: ApprovalModelProbeParams,
) -> Result<PreparedApprovalProbe, DeskSignalError> {
    let mut candidate = stored.clone();
    let eligible_for_observation = match params {
        ApprovalModelProbeParams::SavedProfile {
            profile_id,
            expected_profiles_revision,
            model,
            request_options,
            reasoning_contract,
            anthropic_prefix_binding,
            output_limit_field,
            runtime_max_output_tokens,
            max_context_tokens,
        } => {
            let expected_rev =
                parse_canonical_u64(&expected_profiles_revision).map_err(reject_invalid)?;
            if expected_rev != profiles.revision {
                return Err(precondition_failed(
                    "approval model profiles revision conflict",
                ));
            }
            let saved = profiles
                .profiles
                .iter()
                .find(|item| item.id == profile_id)
                .ok_or_else(|| reject_invalid("approval model profile not found"))?;
            if !saved.api_key_set() {
                return Err(precondition_failed(
                    "selected approval model profile does not have an api_key",
                ));
            }
            let normalized_url = saved.normalized_base_url().map_err(reject_invalid)?;
            validate_request_options_size(&request_options).map_err(reject_invalid)?;
            let normalized_model = validate_model_name(&model).map_err(reject_invalid)?;
            validate_ssrf_url(&normalized_url)?;

            candidate.gateway.wire_protocol = Some(saved.wire_protocol);
            candidate.gateway.base_url = Some(normalized_url.as_str().to_string());
            candidate.gateway.api_key = saved.api_key.clone();
            candidate.gateway.profile_schema_version = saved.profile_schema_version;
            candidate.gateway.supports_image_input = false;
            candidate.gateway.response_format = ResponseFormatMode::JsonObject;
            candidate.gateway.model = Some(normalized_model);
            candidate.gateway.request_options = request_options;
            candidate.gateway.reasoning_contract = reasoning_contract;
            candidate.gateway.anthropic_prefix_binding = anthropic_prefix_binding;
            candidate.gateway.output_limit_field = output_limit_field;
            candidate.gateway.runtime_max_output_tokens = runtime_max_output_tokens;
            candidate.gateway.max_context_tokens = Some(max_context_tokens);

            profiles.active_profile_id.as_deref() == Some(saved.id.as_str())
                && snapshot_matches_approval_probe(stored, &candidate)
        }
        ApprovalModelProbeParams::Draft {
            wire_protocol,
            model,
            base_url,
            api_key,
            request_options,
            reasoning_contract,
            anthropic_prefix_binding,
            output_limit_field,
            runtime_max_output_tokens,
            max_context_tokens,
        } => {
            let normalized_url = NormalizedBaseUrl::parse(&base_url).map_err(reject_invalid)?;
            validate_ssrf_url(&normalized_url)?;
            validate_request_options_size(&request_options).map_err(reject_invalid)?;
            let normalized_model = validate_model_name(&model).map_err(reject_invalid)?;

            let resolved_key = match api_key {
                Some(ref raw) if raw.is_empty() => {
                    return Err(reject_invalid("cannot probe while clearing api_key"));
                }
                Some(raw) => validate_api_key_value(&raw).map_err(reject_invalid)?,
                None => {
                    if !stored.gateway.api_key_set() {
                        return Err(precondition_failed(
                            "api_key is required when no active approval api_key is configured",
                        ));
                    }
                    let stored_url = stored
                        .gateway
                        .base_url
                        .as_deref()
                        .and_then(|u| NormalizedBaseUrl::parse(u).ok())
                        .ok_or_else(|| {
                            precondition_failed(
                                "active approval gateway endpoint is incomplete; supply api_key explicitly",
                            )
                        })?;
                    if stored.gateway.wire_protocol != Some(wire_protocol)
                        || endpoint_binding_key(wire_protocol, &normalized_url)
                            != endpoint_binding_key(wire_protocol, &stored_url)
                    {
                        return Err(reject_invalid(
                            "changing wire_protocol or base_url requires supplying a new api_key",
                        ));
                    }
                    stored
                        .gateway
                        .api_key
                        .clone()
                        .ok_or_else(|| precondition_failed("active approval api_key is missing"))?
                }
            };

            candidate.gateway.wire_protocol = Some(wire_protocol);
            candidate.gateway.base_url = Some(normalized_url.as_str().to_string());
            candidate.gateway.api_key = Some(resolved_key);
            candidate.gateway.supports_image_input = false;
            candidate.gateway.response_format = ResponseFormatMode::JsonObject;
            candidate.gateway.model = Some(normalized_model);
            candidate.gateway.request_options = request_options;
            candidate.gateway.reasoning_contract = reasoning_contract;
            candidate.gateway.anthropic_prefix_binding = anthropic_prefix_binding;
            candidate.gateway.output_limit_field = output_limit_field;
            candidate.gateway.runtime_max_output_tokens = runtime_max_output_tokens;
            candidate.gateway.max_context_tokens = Some(max_context_tokens);

            snapshot_matches_approval_probe(stored, &candidate)
        }
    };

    candidate
        .gateway
        .request_profile()
        .map_err(reject_invalid)?;
    validate_provider_url(&candidate)?;
    Ok(PreparedApprovalProbe {
        starting_active: stored.clone(),
        candidate,
        eligible_for_observation,
        retry_count,
    })
}

async fn execute_prepared_approval_probe(
    db: &crate::config::connection::DatabaseConnection,
    prepared: PreparedApprovalProbe,
    seam: &dyn ModelSeam,
) -> Result<ApprovalModelProbeDto, DeskSignalError> {
    let started = Instant::now();
    let mut capabilities = Vec::new();
    let mut reasoning_observed = false;
    let mut reasoning_tokens = 0_u64;
    let mut attempts = 0_u64;
    let mut format_retries = 0_u64;
    for probe in approval_probe_cases() {
        let prompt = review_user_prompt(&probe.candidate)
            .map_err(|error| reject_invalid(format!("invalid approval probe: {error:?}")))?;
        let mut request = ModelRequest::text_only(
            vec![
                ChatMessage::public_system(
                    format!("{}-system", probe.candidate.candidate_id),
                    APPROVAL_REVIEW_SYSTEM_PROMPT.to_owned(),
                ),
                ChatMessage::text(
                    format!("{}-user", probe.candidate.candidate_id),
                    ChatRole::User,
                    prompt,
                ),
            ],
            ResponseFormatSpec::JsonObject,
        );
        request.use_case = ModelUseCase::Probe;
        request.observation = seam.observation_context(
            request.use_case,
            desk_diagnose_core::model_observability::Origin::User,
        );
        if let Some(context) = &mut request.observation {
            context.attribution.surface = desk_diagnose_core::model_observability::Surface::Probe;
            context.attribution.configuration_scope =
                desk_diagnose_core::model_observability::ConfigurationScope::Candidate;
        }
        let original = request;
        let mut feedback = None;
        let mut retries = 0_u32;
        loop {
            let mut request = original.clone();
            desk_diagnose_core::approval_review::apply_format_feedback(&mut request, feedback);
            let observation = request.observation.clone();
            let mut sink = NullTurnSink;
            let turn = seam.call(request, &mut sink).await.map_err(|error| {
                DeskSignalError::new_custom_error(DeskErrorCode::SYSTEM_ERROR, &error.message)
            })?;
            attempts += 1;
            reasoning_observed |= turn.provider_meta.reasoning_observed;
            reasoning_tokens =
                reasoning_tokens.saturating_add(turn.provider_meta.reasoning_tokens.unwrap_or(0));
            let validated = validate_approval_probe_observed(
                &probe,
                &turn,
                observation.as_ref(),
                jiff::Timestamp::now().as_millisecond(),
            );
            if let Err(desk_diagnose_core::approval_review::ReviewOutputIssue::Format(issue)) =
                desk_diagnose_core::approval_review::reviewer_output_diagnosed(
                    &probe.candidate,
                    &turn,
                )
                && retries < prepared.retry_count
            {
                retries = retries
                    .checked_add(1)
                    .ok_or_else(|| reject_invalid("approval retry count overflow"))?;
                format_retries += 1;
                feedback = Some(issue);
                continue;
            }
            validated.map_err(|error| {
                probe_failure(
                    error,
                    &turn,
                    prepared.candidate.gateway.runtime_max_output_tokens,
                )
            })?;
            break;
        }
        capabilities.push(probe.key.to_owned());
    }

    let observation_status = if !prepared.eligible_for_observation {
        ProbeObservationStatus::CandidateOnly
    } else {
        let observation = ModelProbeObservation {
            connection_revision: prepared.starting_active.gateway.connection_revision,
            profile_revision: prepared.starting_active.gateway.profile_revision,
            tested_at: desk_agent_data_store::datetime::utc_now(),
            reasoning_observed,
            reasoning_tokens: reasoning_observed
                .then(|| i64::try_from(reasoning_tokens).ok())
                .flatten(),
            stop_reason: Some("endturn".into()),
            validated_capabilities: serde_json::Value::Object(
                capabilities
                    .iter()
                    .map(|name| (name.clone(), serde_json::Value::Bool(true)))
                    .collect(),
            ),
            current: true,
        };
        if approval_model_provider::save_probe_if_current(
            db,
            &prepared.starting_active,
            observation,
        )
        .await?
        {
            ProbeObservationStatus::SavedCurrent
        } else {
            ProbeObservationStatus::Stale
        }
    };

    Ok(ApprovalModelProbeDto {
        attempts,
        format_retries,
        latency_ms: started.elapsed().as_millis() as u64,
        validated_capabilities: capabilities,
        reasoning_observed,
        reasoning_tokens: reasoning_observed
            .then(|| i64::try_from(reasoning_tokens).ok())
            .flatten(),
        observation_status,
    })
}

#[utoipa::path(
    tag = TAG,
    summary = "Probe independent approval decisions without device tools",
    request_body = ApprovalModelProbeParams,
    responses((status = 200, body = RestResponse<ApprovalModelProbeDto>)),
)]
#[post("/approval-provider/test")]
pub async fn test_approval_model_provider(
    body: web::Json<ApprovalModelProbeParams>,
) -> Result<HttpResponse, DeskSignalError> {
    use crate::config::ConfigConnection;
    let db = crate::db::get_db();
    // Extract snapshot briefly and drop the read guard before network I/O.
    let (stored, profiles, retry_count) = {
        let snapshot = db.config_read().await;
        (
            approval_model_provider::project_from_snapshot(&snapshot),
            snapshot.approval_gateway_profiles.clone(),
            snapshot.approval_runtime.format_retry_count,
        )
    };
    let prepared = prepare_approval_probe(&stored, &profiles, retry_count, body.into_inner())?;
    let seam = SignalModelSeam::from_approval_config(&prepared.candidate)
        .map_err(|error| precondition_failed(&error.message))?;
    let dto = execute_prepared_approval_probe(db, prepared, &seam).await?;
    Ok(no_store_ok(dto))
}

#[cfg(test)]
mod tests;
