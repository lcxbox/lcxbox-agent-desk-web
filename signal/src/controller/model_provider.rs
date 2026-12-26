use std::time::Instant;

use actix_web::{HttpResponse, delete, get, post, put, web};
use desk_diagnose_core::model_capability::ModelCapabilities;
use desk_diagnose_core::model_profile::{
    DEFAULT_RUNTIME_MAX_OUTPUT_TOKENS, MODEL_PROFILE_SCHEMA_VERSION, ModelUseCase,
    OutputLimitField, ReasoningContract, WireProtocol,
};
use desk_diagnose_core::prompt::ResponseFormatSpec;
use desk_diagnose_core::provider_probe::provider_probe_request;
use desk_diagnose_core::seam::{ModelRequest, ModelSeam, NullTurnSink};
use desk_utils::error::DeskErrorCode;
use desk_utils::rest::RestResponse;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use crate::config::ConfigConnection;
use crate::error::DeskSignalError;
use crate::gateway_profiles::{
    ApiKeyInput, MAX_SAVED_PROFILES, NormalizedBaseUrl, ProbeObservationStatus,
    SavedMainGatewayProfile, check_normalized_provider_url, endpoint_binding_key,
    normalized_name_key, parse_canonical_i64, parse_canonical_u64,
    replace_main_gateway_from_profile, sync_main_profile_from_gateway, validate_active_gateway,
    validate_api_key_value, validate_model_name, validate_profile_name,
    validate_request_options_size,
};
use crate::model_dial::{SignalModelSeam, configured_enforce_public_tls, configured_ssrf_mode};
use crate::model_provider::{
    self, ModelGatewaySnapshotPublic, ModelProviderConfig, ModelProviderUpdate, ResponseFormatMode,
};

pub const TAG: &str = "ModelProvider";

fn default_runtime_max_output_tokens() -> i64 {
    DEFAULT_RUNTIME_MAX_OUTPUT_TOKENS
}

fn no_store_ok<T: Serialize + ToSchema>(value: T) -> HttpResponse {
    HttpResponse::Ok()
        .insert_header(("Cache-Control", "no-store"))
        .json(RestResponse::succeed_with_data(value))
}

fn invalid_params(message: impl AsRef<str>) -> DeskSignalError {
    DeskSignalError::new_custom_error(DeskErrorCode::INVALID_PARAMS, message.as_ref())
}

fn precondition_failed(message: impl AsRef<str>) -> DeskSignalError {
    DeskSignalError::new_custom_error(DeskErrorCode::PRECONDITION_FAILED, message.as_ref())
}

/// Result of a successful provider connectivity test. The `api_key` and raw
/// model reply text stay server-side; only latency, validated capabilities, and
/// observation write-back status are returned.
#[derive(Debug, Serialize, ToSchema)]
pub struct ProviderTestDto {
    /// Round-trip latency of the probe call, in milliseconds.
    pub latency_ms: u64,
    /// Capabilities that this exact probe exercised successfully.
    pub validated_capabilities: Vec<String>,
    pub reasoning_observed: bool,
    pub reasoning_tokens: Option<i64>,
    pub stop_reason: String,
    pub observation_status: ProbeObservationStatus,
}

#[derive(Deserialize, ToSchema)]
#[serde(tag = "target", rename_all = "snake_case", deny_unknown_fields)]
pub enum ProviderTestParams {
    SavedProfile {
        profile_id: String,
        #[schema(value_type = String)]
        expected_profiles_revision: String,
        model: String,
        supports_image_input: bool,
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
        response_format: ResponseFormatMode,
    },
    Draft {
        #[schema(value_type = String)]
        wire_protocol: WireProtocol,
        model: String,
        supports_image_input: bool,
        base_url: String,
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
        response_format: ResponseFormatMode,
        api_key: Option<String>,
    },
}

#[derive(Clone, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct CreateMainGatewayProfileRequest {
    #[schema(value_type = String)]
    pub expected_profiles_revision: String,
    #[serde(default)]
    #[schema(value_type = Option<String>)]
    pub expected_connection_revision: Option<String>,
    #[serde(default)]
    #[schema(value_type = Option<String>)]
    pub expected_profile_revision: Option<String>,
    #[serde(default)]
    #[schema(value_type = Option<String>)]
    pub expected_configuration_revision: Option<String>,
    #[serde(default)]
    pub activate: bool,
    pub name: String,
    #[schema(value_type = String)]
    pub wire_protocol: WireProtocol,
    pub model: String,
    #[serde(default)]
    pub supports_image_input: bool,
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
    #[serde(default)]
    pub response_format: ResponseFormatMode,
}

#[derive(Clone, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct UpdateMainGatewayProfileRequest {
    #[schema(value_type = String)]
    pub expected_profiles_revision: String,
    #[serde(default)]
    #[schema(value_type = Option<String>)]
    pub expected_connection_revision: Option<String>,
    #[serde(default)]
    #[schema(value_type = Option<String>)]
    pub expected_profile_revision: Option<String>,
    #[serde(default)]
    #[schema(value_type = Option<String>)]
    pub expected_configuration_revision: Option<String>,
    pub name: String,
    #[schema(value_type = String)]
    pub wire_protocol: WireProtocol,
    pub model: String,
    pub supports_image_input: bool,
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
    pub response_format: ResponseFormatMode,
}

#[derive(Clone, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ActivateMainGatewayProfileRequest {
    #[schema(value_type = String)]
    pub expected_profiles_revision: String,
    #[schema(value_type = String)]
    pub expected_connection_revision: String,
    #[schema(value_type = String)]
    pub expected_profile_revision: String,
    #[schema(value_type = String)]
    pub expected_configuration_revision: String,
}

#[derive(Clone, Deserialize, utoipa::IntoParams)]
pub struct DeleteGatewayProfileQuery {
    pub expected_profiles_revision: String,
}

struct PreparedMainProbe {
    candidate: ModelProviderConfig,
    starting_instance: String,
    starting_connection_revision: i64,
    starting_profile_revision: i64,
    eligible_for_observation: bool,
}

/// The OSS singleton serves both the conversational agent and terminal
/// completion. Validate the stored/candidate profile against the completion
/// configured purpose cap so a successful save or probe cannot create a
/// configuration that deterministically fails every completion request.
fn validate_shared_profile(
    config: &ModelProviderConfig,
    max_output_tokens: u32,
) -> Result<(), DeskSignalError> {
    let profile = config
        .request_profile()
        .map_err(|error| invalid_params(error.to_string()))?;
    let protocol = config
        .wire_protocol
        .ok_or_else(|| invalid_params("wire protocol is required"))?;
    profile
        .validate_for_use_case(
            protocol,
            ModelUseCase::Completion,
            Some(i64::from(max_output_tokens)),
        )
        .map_err(|error| invalid_params(error.to_string()))?;
    Ok(())
}

fn validate_ssrf_url(base_url: &NormalizedBaseUrl) -> Result<(), DeskSignalError> {
    check_normalized_provider_url(
        base_url,
        configured_ssrf_mode(),
        configured_enforce_public_tls(),
    )
    .map_err(|_| invalid_params("base_url is not permitted by the server's provider policy"))
}

fn require_active_revisions(
    connection: Option<&str>,
    profile: Option<&str>,
    configuration: Option<&str>,
) -> Result<(i64, i64, i64), DeskSignalError> {
    let conn = connection
        .ok_or_else(|| precondition_failed("provider connection revision is required"))?;
    let prof =
        profile.ok_or_else(|| precondition_failed("provider profile revision is required"))?;
    let conf = configuration
        .ok_or_else(|| precondition_failed("provider configuration revision is required"))?;
    Ok((
        parse_canonical_i64(conn).map_err(invalid_params)?,
        parse_canonical_i64(prof).map_err(invalid_params)?,
        parse_canonical_i64(conf).map_err(invalid_params)?,
    ))
}

fn snapshot_matches_probe(stored: &ModelProviderConfig, candidate: &ModelProviderConfig) -> bool {
    if !stored.is_configured() {
        return false;
    }
    let stored_url = stored
        .base_url
        .as_deref()
        .and_then(|u| NormalizedBaseUrl::parse(u).ok());
    let candidate_url = candidate
        .base_url
        .as_deref()
        .and_then(|u| NormalizedBaseUrl::parse(u).ok());
    stored.wire_protocol == candidate.wire_protocol
        && stored_url.is_some()
        && stored_url == candidate_url
        && stored.api_key == candidate.api_key
        && stored.model.as_deref().map(str::trim) == candidate.model.as_deref().map(str::trim)
        && stored.supports_image_input == candidate.supports_image_input
        && stored.reasoning_contract == candidate.reasoning_contract
        && stored.anthropic_prefix_binding == candidate.anthropic_prefix_binding
        && stored.profile_schema_version == candidate.profile_schema_version
        && stored.request_options == candidate.request_options
        && stored.output_limit_field == candidate.output_limit_field
        && stored.runtime_max_output_tokens == candidate.runtime_max_output_tokens
        && stored.max_context_tokens == candidate.max_context_tokens
        && stored.response_format == candidate.response_format
}

fn prepare_probe(
    stored: &ModelProviderConfig,
    profiles: &crate::gateway_profiles::MainGatewayProfilesConfig,
    max_output_tokens: u32,
    params: ProviderTestParams,
) -> Result<PreparedMainProbe, DeskSignalError> {
    let mut candidate = stored.clone();
    let eligible_for_observation = match params {
        ProviderTestParams::SavedProfile {
            profile_id,
            expected_profiles_revision,
            model,
            supports_image_input,
            request_options,
            reasoning_contract,
            anthropic_prefix_binding,
            output_limit_field,
            runtime_max_output_tokens,
            max_context_tokens,
            response_format,
        } => {
            let expected_rev =
                parse_canonical_u64(&expected_profiles_revision).map_err(invalid_params)?;
            if expected_rev != profiles.revision {
                return Err(precondition_failed("provider profiles revision conflict"));
            }
            let saved = profiles
                .profiles
                .iter()
                .find(|item| item.id == profile_id)
                .ok_or_else(|| invalid_params("provider profile not found"))?;
            if !saved.api_key_set() {
                return Err(precondition_failed(
                    "selected provider profile does not have an api_key",
                ));
            }
            let normalized_url = saved.normalized_base_url().map_err(invalid_params)?;
            validate_request_options_size(&request_options).map_err(invalid_params)?;
            let normalized_model = validate_model_name(&model).map_err(invalid_params)?;
            validate_ssrf_url(&normalized_url)?;

            candidate.wire_protocol = Some(saved.wire_protocol);
            candidate.base_url = Some(normalized_url.as_str().to_string());
            candidate.api_key = saved.api_key.clone();
            candidate.profile_schema_version = saved.profile_schema_version;
            candidate.model = Some(normalized_model);
            candidate.supports_image_input = supports_image_input;
            candidate.request_options = request_options;
            candidate.reasoning_contract = reasoning_contract;
            candidate.anthropic_prefix_binding = anthropic_prefix_binding;
            candidate.output_limit_field = output_limit_field;
            candidate.runtime_max_output_tokens = runtime_max_output_tokens;
            candidate.max_context_tokens = Some(max_context_tokens);
            candidate.response_format = response_format;

            profiles.active_profile_id.as_deref() == Some(saved.id.as_str())
                && snapshot_matches_probe(stored, &candidate)
        }
        ProviderTestParams::Draft {
            wire_protocol,
            model,
            supports_image_input,
            base_url,
            request_options,
            reasoning_contract,
            anthropic_prefix_binding,
            output_limit_field,
            runtime_max_output_tokens,
            max_context_tokens,
            response_format,
            api_key,
        } => {
            let normalized_url = NormalizedBaseUrl::parse(&base_url).map_err(invalid_params)?;
            validate_ssrf_url(&normalized_url)?;
            validate_request_options_size(&request_options).map_err(invalid_params)?;
            let normalized_model = validate_model_name(&model).map_err(invalid_params)?;

            let resolved_key = match api_key {
                Some(ref raw) if raw.is_empty() => {
                    return Err(invalid_params("cannot probe while clearing api_key"));
                }
                Some(raw) => validate_api_key_value(&raw).map_err(invalid_params)?,
                None => {
                    if !stored.api_key_set() {
                        return Err(precondition_failed(
                            "api_key is required when no active api_key is configured",
                        ));
                    }
                    let stored_url = stored
                        .base_url
                        .as_deref()
                        .and_then(|u| NormalizedBaseUrl::parse(u).ok())
                        .ok_or_else(|| {
                            precondition_failed(
                                "active gateway endpoint is incomplete; supply api_key explicitly",
                            )
                        })?;
                    if stored.wire_protocol != Some(wire_protocol)
                        || endpoint_binding_key(wire_protocol, &normalized_url)
                            != endpoint_binding_key(wire_protocol, &stored_url)
                    {
                        return Err(invalid_params(
                            "changing wire_protocol or base_url requires supplying a new api_key",
                        ));
                    }
                    stored
                        .api_key
                        .clone()
                        .ok_or_else(|| precondition_failed("active api_key is missing"))?
                }
            };

            candidate.wire_protocol = Some(wire_protocol);
            candidate.base_url = Some(normalized_url.as_str().to_string());
            candidate.api_key = Some(resolved_key);
            candidate.model = Some(normalized_model);
            candidate.supports_image_input = supports_image_input;
            candidate.request_options = request_options;
            candidate.reasoning_contract = reasoning_contract;
            candidate.anthropic_prefix_binding = anthropic_prefix_binding;
            candidate.output_limit_field = output_limit_field;
            candidate.runtime_max_output_tokens = runtime_max_output_tokens;
            candidate.max_context_tokens = Some(max_context_tokens);
            candidate.response_format = response_format;

            snapshot_matches_probe(stored, &candidate)
        }
    };

    validate_shared_profile(&candidate, max_output_tokens)?;
    Ok(PreparedMainProbe {
        starting_instance: stored.config_instance.clone(),
        starting_connection_revision: stored.connection_revision,
        starting_profile_revision: stored.profile_revision,
        candidate,
        eligible_for_observation,
    })
}

async fn finalize_committed_snapshot(
    db: &crate::config::connection::DatabaseConnection,
    mut active: ModelProviderConfig,
    profiles: crate::gateway_profiles::MainGatewayProfilesConfig,
) -> Result<ModelGatewaySnapshotPublic, DeskSignalError> {
    model_provider::attach_probe_observation(db, &mut active).await?;
    Ok(ModelGatewaySnapshotPublic {
        active: active.public_view(),
        profiles: profiles.public_view(),
    })
}

pub(crate) async fn get_model_provider_on(
    db: &crate::config::connection::DatabaseConnection,
) -> Result<ModelGatewaySnapshotPublic, DeskSignalError> {
    let (active, profiles) = model_provider::load_snapshot(&db.read()).await?;
    Ok(ModelGatewaySnapshotPublic {
        active: active.public_view(),
        profiles: profiles.public_view(),
    })
}

#[utoipa::path(
    tag = TAG,
    summary = "Query the masked model-provider configuration and saved profiles",
    responses(
        (status = 200, description = "Masked provider config and saved profiles", body = RestResponse<ModelGatewaySnapshotPublic>),
    ),
)]
#[get("/provider")]
pub async fn get_model_provider() -> Result<HttpResponse, DeskSignalError> {
    Ok(no_store_ok(
        get_model_provider_on(crate::db::get_db()).await?,
    ))
}

#[utoipa::path(
    tag = TAG,
    summary = "List saved main AI gateway profiles and active gateway snapshot",
    responses(
        (status = 200, description = "Masked provider config and saved profiles", body = RestResponse<ModelGatewaySnapshotPublic>),
    ),
)]
#[get("/provider/profiles")]
pub async fn list_model_provider_profiles() -> Result<HttpResponse, DeskSignalError> {
    Ok(no_store_ok(
        get_model_provider_on(crate::db::get_db()).await?,
    ))
}

pub(crate) async fn update_model_provider_on(
    db: &crate::config::connection::DatabaseConnection,
    update: ModelProviderUpdate,
) -> Result<ModelGatewaySnapshotPublic, DeskSignalError> {
    let (expected_connection, expected_profile, expected_configuration) = require_active_revisions(
        update.expected_connection_revision.as_deref(),
        update.expected_profile_revision.as_deref(),
        update.expected_configuration_revision.as_deref(),
    )?;
    let expected_profiles_revision = parse_canonical_u64(
        update
            .expected_profiles_revision
            .as_deref()
            .ok_or_else(|| precondition_failed("provider profiles revision is required"))?,
    )
    .map_err(invalid_params)?;

    if let Some(limit) = update.max_steps_per_turn
        && !(model_provider::MAX_STEPS_MIN..=model_provider::MAX_STEPS_MAX).contains(&limit)
    {
        return Err(invalid_params(format!(
            "max_steps_per_turn must be between {} and {}",
            model_provider::MAX_STEPS_MIN,
            model_provider::MAX_STEPS_MAX
        )));
    }
    if let Some(limit) = update.max_same_tool_calls_per_turn
        && !(model_provider::MAX_SAME_TOOL_CALLS_MIN..=model_provider::MAX_SAME_TOOL_CALLS_MAX)
            .contains(&limit)
    {
        return Err(invalid_params(format!(
            "max_same_tool_calls_per_turn must be between {} and {}",
            model_provider::MAX_SAME_TOOL_CALLS_MIN,
            model_provider::MAX_SAME_TOOL_CALLS_MAX
        )));
    }
    if let Some(timeout) = update.exec_approval_timeout_secs
        && !(model_provider::EXEC_APPROVAL_TIMEOUT_MIN_SECS
            ..=model_provider::EXEC_APPROVAL_TIMEOUT_MAX_SECS)
            .contains(&timeout)
    {
        return Err(invalid_params(format!(
            "exec_approval_timeout_secs must be between {} and {}",
            model_provider::EXEC_APPROVAL_TIMEOUT_MIN_SECS,
            model_provider::EXEC_APPROVAL_TIMEOUT_MAX_SECS
        )));
    }
    if let Some(uses) = update.application_scope_default_uses
        && !desk_diagnose_core::permission_tools::APPLICATION_SCOPE_USES_RANGE.contains(&uses)
    {
        return Err(invalid_params(
            "application_scope_default_uses must be between 1 and 16",
        ));
    }
    let loading_change = match (
        update.expected_native_tool_loading,
        update.native_tool_loading,
    ) {
        (Some(expected), Some(enabled)) => Some((expected, enabled)),
        (None, None) => None,
        _ => {
            return Err(invalid_params(
                "native_tool_loading and its expected value must be supplied together",
            ));
        }
    };

    let (committed_active, committed_profiles) = db
        .config_context()
        .update::<_, DeskSignalError, _>(|candidate| {
            let current = &candidate.ai_gateway;
            if (
                current.connection_revision,
                current.profile_revision,
                current.configuration_revision,
            ) != (expected_connection, expected_profile, expected_configuration)
                || candidate.ai_gateway_profiles.revision != expected_profiles_revision
            {
                return Err(precondition_failed(
                    "provider configuration revision conflict",
                ));
            }
            let next_max_steps = update
                .max_steps_per_turn
                .unwrap_or(current.max_steps_per_turn);
            let next_same_tool_limit = update
                .max_same_tool_calls_per_turn
                .unwrap_or(current.max_same_tool_calls_per_turn);
            if !model_provider::step_budget_covers_same_tool_limit(
                next_max_steps,
                next_same_tool_limit,
            ) {
                return Err(invalid_params(
                    "max_steps_per_turn must be greater than or equal to max_same_tool_calls_per_turn",
                ));
            }
            if let Some((expected_loading, _)) = loading_change
                && expected_loading != current.native_tool_loading
            {
                return Err(precondition_failed(
                    "provider configuration revision conflict",
                ));
            }
            if current.api_key_set() && update.api_key.is_none() {
                let proto_changed = update
                    .wire_protocol
                    .is_some_and(|p| Some(p) != current.wire_protocol);
                let url_changed = match (&update.base_url, current.base_url.as_deref()) {
                    (Some(next_raw), Some(curr_raw)) => {
                        let next_url =
                            NormalizedBaseUrl::parse(next_raw).map_err(invalid_params)?;
                        let curr_url = NormalizedBaseUrl::parse(curr_raw)
                            .map_err(invalid_params)?;
                        next_url != curr_url
                    }
                    (Some(_), None) => true,
                    (None, _) => false,
                };
                if proto_changed || url_changed {
                    return Err(invalid_params(
                        "changing wire_protocol or base_url requires explicitly providing a new api_key or clearing it",
                    ));
                }
            }

            let mut next = current.clone();
            let transition = next.try_apply_update(update).map_err(invalid_params)?;
            if let Some((_, enabled)) = loading_change {
                if enabled
                    && (transition.connection_changed
                        || transition.profile_changed
                        || !next.is_configured()
                        || !next
                            .wire_protocol
                            .is_some_and(|p| p.supports_native_tool_loading(next.anthropic_prefix_binding)))
                {
                    return Err(invalid_params(
                        "Save a supported model first, then enable native tool loading after verification.",
                    ));
                }
                if next.native_tool_loading != enabled {
                    next.native_tool_loading = enabled;
                    next.configuration_revision = current
                        .configuration_revision
                        .checked_add(1)
                        .ok_or_else(|| invalid_params("configuration_revision overflow"))?;
                }
            }

            validate_active_gateway(
                &next,
                Some(candidate.terminal_completion.max_output_tokens),
                false,
            )
            .map_err(|e| invalid_params(e.to_string()))?;
            if let Some(base_url) = next.base_url.as_deref() {
                let normalized = NormalizedBaseUrl::parse(base_url).map_err(invalid_params)?;
                validate_ssrf_url(&normalized)?;
            }

            if let Some(active_id) = candidate.ai_gateway_profiles.active_profile_id.clone() {
                let mut list_changed = false;
                if next.api_key.is_none() {
                    if let Some(profile) = candidate
                        .ai_gateway_profiles
                        .profiles
                        .iter_mut()
                        .find(|p| p.id == active_id)
                    {
                        profile.api_key = None;
                    }
                    candidate.ai_gateway_profiles.active_profile_id = None;
                    list_changed = true;
                } else if let Some(profile) = candidate
                    .ai_gateway_profiles
                    .profiles
                    .iter_mut()
                    .find(|p| p.id == active_id)
                {
                    list_changed = sync_main_profile_from_gateway(profile, &next)
                        .map_err(invalid_params)?;
                }
                if list_changed {
                    candidate.ai_gateway_profiles.revision = candidate
                        .ai_gateway_profiles
                        .revision
                        .checked_add(1)
                        .ok_or_else(|| invalid_params("ai_gateway_profiles revision overflow"))?;
                }
            }

            candidate.ai_gateway = next;
            Ok(Some((
                model_provider::project_from_snapshot(candidate),
                candidate.ai_gateway_profiles.clone(),
            )))
        })
        .await?
        .ok_or_else(|| precondition_failed("provider configuration revision conflict"))?;

    finalize_committed_snapshot(db, committed_active, committed_profiles).await
}

#[utoipa::path(
    tag = TAG,
    summary = "Update the model-provider configuration",
    request_body = ModelProviderUpdate,
    responses(
        (status = 200, description = "Updated masked provider config and saved profiles", body = RestResponse<ModelGatewaySnapshotPublic>),
    ),
)]
#[post("/provider")]
pub async fn update_model_provider(
    body: web::Json<ModelProviderUpdate>,
) -> Result<HttpResponse, DeskSignalError> {
    Ok(no_store_ok(
        update_model_provider_on(crate::db::get_db(), body.into_inner()).await?,
    ))
}

pub(crate) async fn create_model_provider_profile_on(
    db: &crate::config::connection::DatabaseConnection,
    req: CreateMainGatewayProfileRequest,
) -> Result<ModelGatewaySnapshotPublic, DeskSignalError> {
    let expected_profiles_revision =
        parse_canonical_u64(&req.expected_profiles_revision).map_err(invalid_params)?;
    let needs_active_revisions =
        req.activate || matches!(req.api_key, ApiKeyInput::CopyFromActive {});
    let active_revisions = if needs_active_revisions {
        Some(require_active_revisions(
            req.expected_connection_revision.as_deref(),
            req.expected_profile_revision.as_deref(),
            req.expected_configuration_revision.as_deref(),
        )?)
    } else {
        None
    };

    let name = validate_profile_name(&req.name).map_err(invalid_params)?;
    let model = validate_model_name(&req.model).map_err(invalid_params)?;
    let normalized_url = NormalizedBaseUrl::parse(&req.base_url).map_err(invalid_params)?;
    validate_ssrf_url(&normalized_url)?;
    let request_options = req.request_options.unwrap_or_else(|| serde_json::json!({}));
    validate_request_options_size(&request_options).map_err(invalid_params)?;

    let (committed_active, committed_profiles) = db
        .config_context()
        .update::<_, DeskSignalError, _>(|candidate| {
            if candidate.ai_gateway_profiles.revision != expected_profiles_revision {
                return Err(precondition_failed("provider profiles revision conflict"));
            }
            if let Some((exp_conn, exp_prof, exp_conf)) = active_revisions {
                let current = &candidate.ai_gateway;
                if (
                    current.connection_revision,
                    current.profile_revision,
                    current.configuration_revision,
                ) != (exp_conn, exp_prof, exp_conf)
                {
                    return Err(precondition_failed(
                        "provider configuration revision conflict",
                    ));
                }
            }
            if candidate.ai_gateway_profiles.profiles.len() >= MAX_SAVED_PROFILES {
                return Err(invalid_params(format!(
                    "cannot save more than {MAX_SAVED_PROFILES} profiles"
                )));
            }
            let name_key = normalized_name_key(&name);
            if candidate
                .ai_gateway_profiles
                .profiles
                .iter()
                .any(|existing| normalized_name_key(&existing.name) == name_key)
            {
                return Err(invalid_params("profile name already exists"));
            }

            let resolved_api_key = match req.api_key {
                ApiKeyInput::Set { value } => {
                    Some(validate_api_key_value(&value).map_err(invalid_params)?)
                }
                ApiKeyInput::Empty {} => None,
                ApiKeyInput::CopyFromActive {} => {
                    let current = &candidate.ai_gateway;
                    if !current.api_key_set() {
                        return Err(precondition_failed(
                            "active gateway does not have an api_key to copy",
                        ));
                    }
                    let curr_url = current
                        .base_url
                        .as_deref()
                        .and_then(|u| NormalizedBaseUrl::parse(u).ok())
                        .ok_or_else(|| precondition_failed("active gateway base_url is missing"))?;
                    if current.wire_protocol != Some(req.wire_protocol)
                        || endpoint_binding_key(req.wire_protocol, &curr_url)
                            != endpoint_binding_key(req.wire_protocol, &normalized_url)
                    {
                        return Err(invalid_params(
                            "CopyFromActive requires matching wire_protocol and base_url",
                        ));
                    }
                    current.api_key.clone()
                }
                ApiKeyInput::CopyFromProfile { profile_id } => {
                    let source = candidate
                        .ai_gateway_profiles
                        .profiles
                        .iter()
                        .find(|p| p.id == profile_id)
                        .ok_or_else(|| invalid_params("source profile not found"))?;
                    if !source.api_key_set() {
                        return Err(precondition_failed(
                            "source profile does not have an api_key to copy",
                        ));
                    }
                    let source_url = source.normalized_base_url().map_err(invalid_params)?;
                    if source.wire_protocol != req.wire_protocol
                        || endpoint_binding_key(req.wire_protocol, &source_url)
                            != endpoint_binding_key(req.wire_protocol, &normalized_url)
                    {
                        return Err(invalid_params(
                            "CopyFromProfile requires matching wire_protocol and base_url",
                        ));
                    }
                    source.api_key.clone()
                }
            };

            if req.activate && resolved_api_key.is_none() {
                return Err(invalid_params(
                    "cannot activate a profile without an api_key",
                ));
            }

            let mut profile = SavedMainGatewayProfile {
                id: uuid::Uuid::new_v4().to_string(),
                name,
                wire_protocol: req.wire_protocol,
                model,
                supports_image_input: req.supports_image_input,
                base_url: normalized_url.as_str().to_string(),
                api_key: resolved_api_key,
                reasoning_contract: req.reasoning_contract.unwrap_or_default(),
                anthropic_prefix_binding: req.anthropic_prefix_binding.unwrap_or(false),
                profile_schema_version: MODEL_PROFILE_SCHEMA_VERSION,
                request_options,
                output_limit_field: req.output_limit_field,
                runtime_max_output_tokens: req.runtime_max_output_tokens,
                max_context_tokens: req.max_context_tokens,
                response_format: req.response_format,
            };
            profile.validate().map_err(invalid_params)?;
            let req_profile = profile.request_profile().map_err(invalid_params)?;
            req_profile
                .validate_for_use_case(
                    profile.wire_protocol,
                    ModelUseCase::Completion,
                    Some(i64::from(candidate.terminal_completion.max_output_tokens)),
                )
                .map_err(|e| invalid_params(e.to_string()))?;

            if req.activate {
                let (next_gateway, _) =
                    replace_main_gateway_from_profile(&candidate.ai_gateway, &profile)
                        .map_err(invalid_params)?;
                sync_main_profile_from_gateway(&mut profile, &next_gateway)
                    .map_err(invalid_params)?;
                candidate.ai_gateway = next_gateway;
                candidate.ai_gateway_profiles.active_profile_id = Some(profile.id.clone());
            }

            candidate.ai_gateway_profiles.profiles.push(profile);
            candidate.ai_gateway_profiles.revision = candidate
                .ai_gateway_profiles
                .revision
                .checked_add(1)
                .ok_or_else(|| invalid_params("ai_gateway_profiles revision overflow"))?;

            Ok(Some((
                model_provider::project_from_snapshot(candidate),
                candidate.ai_gateway_profiles.clone(),
            )))
        })
        .await?
        .ok_or_else(|| precondition_failed("provider profiles revision conflict"))?;

    finalize_committed_snapshot(db, committed_active, committed_profiles).await
}

#[utoipa::path(
    tag = TAG,
    summary = "Create a saved main AI gateway profile",
    request_body = CreateMainGatewayProfileRequest,
    responses(
        (status = 200, description = "Created profile and updated gateway snapshot", body = RestResponse<ModelGatewaySnapshotPublic>),
    ),
)]
#[post("/provider/profiles")]
pub async fn create_model_provider_profile(
    body: web::Json<CreateMainGatewayProfileRequest>,
) -> Result<HttpResponse, DeskSignalError> {
    Ok(no_store_ok(
        create_model_provider_profile_on(crate::db::get_db(), body.into_inner()).await?,
    ))
}

pub(crate) async fn update_model_provider_profile_on(
    db: &crate::config::connection::DatabaseConnection,
    profile_id: String,
    req: UpdateMainGatewayProfileRequest,
) -> Result<ModelGatewaySnapshotPublic, DeskSignalError> {
    let expected_profiles_revision =
        parse_canonical_u64(&req.expected_profiles_revision).map_err(invalid_params)?;
    let name = validate_profile_name(&req.name).map_err(invalid_params)?;
    let model = validate_model_name(&req.model).map_err(invalid_params)?;
    let normalized_url = NormalizedBaseUrl::parse(&req.base_url).map_err(invalid_params)?;
    validate_ssrf_url(&normalized_url)?;
    validate_request_options_size(&req.request_options).map_err(invalid_params)?;

    let (committed_active, committed_profiles) = db
        .config_context()
        .update::<_, DeskSignalError, _>(|candidate| {
            if candidate.ai_gateway_profiles.revision != expected_profiles_revision {
                return Err(precondition_failed(
                    "provider profiles revision conflict",
                ));
            }
            let Some(idx) = candidate
                .ai_gateway_profiles
                .profiles
                .iter()
                .position(|p| p.id == profile_id)
            else {
                return Err(invalid_params("provider profile not found"));
            };
            let name_key = normalized_name_key(&name);
            if candidate
                .ai_gateway_profiles
                .profiles
                .iter()
                .enumerate()
                .any(|(i, p)| i != idx && normalized_name_key(&p.name) == name_key)
            {
                return Err(invalid_params("profile name already exists"));
            }

            let existing = candidate.ai_gateway_profiles.profiles[idx].clone();
            let next_api_key = match req.api_key {
                None => {
                    if existing.api_key_set() {
                        let existing_url = existing.normalized_base_url().map_err(invalid_params)?;
                        if existing.wire_protocol != req.wire_protocol
                            || endpoint_binding_key(req.wire_protocol, &existing_url)
                                != endpoint_binding_key(req.wire_protocol, &normalized_url)
                        {
                            return Err(invalid_params(
                                "changing wire_protocol or base_url requires explicitly providing a new api_key or clearing it",
                            ));
                        }
                    }
                    existing.api_key.clone()
                }
                Some(ref raw) if raw.is_empty() => None,
                Some(raw) => Some(validate_api_key_value(&raw).map_err(invalid_params)?),
            };

            let mut updated = SavedMainGatewayProfile {
                id: existing.id.clone(),
                name,
                wire_protocol: req.wire_protocol,
                model,
                supports_image_input: req.supports_image_input,
                base_url: normalized_url.as_str().to_string(),
                api_key: next_api_key,
                reasoning_contract: req.reasoning_contract,
                anthropic_prefix_binding: req.anthropic_prefix_binding,
                profile_schema_version: existing.profile_schema_version,
                request_options: req.request_options,
                output_limit_field: req.output_limit_field,
                runtime_max_output_tokens: req.runtime_max_output_tokens,
                max_context_tokens: req.max_context_tokens,
                response_format: req.response_format,
            };
            updated.validate().map_err(invalid_params)?;
            let req_profile = updated.request_profile().map_err(invalid_params)?;
            req_profile
                .validate_for_use_case(
                    updated.wire_protocol,
                    ModelUseCase::Completion,
                    Some(i64::from(candidate.terminal_completion.max_output_tokens)),
                )
                .map_err(|e| invalid_params(e.to_string()))?;

            let is_active = candidate
                .ai_gateway_profiles
                .active_profile_id
                .as_deref()
                == Some(profile_id.as_str());
            let mut active_binding_changed = false;
            if is_active {
                let (exp_conn, exp_prof, exp_conf) = require_active_revisions(
                    req.expected_connection_revision.as_deref(),
                    req.expected_profile_revision.as_deref(),
                    req.expected_configuration_revision.as_deref(),
                )?;
                let current = &candidate.ai_gateway;
                if (
                    current.connection_revision,
                    current.profile_revision,
                    current.configuration_revision,
                ) != (exp_conn, exp_prof, exp_conf)
                {
                    return Err(precondition_failed(
                        "provider configuration revision conflict",
                    ));
                }
                let (next_gateway, _) =
                    replace_main_gateway_from_profile(current, &updated).map_err(invalid_params)?;
                sync_main_profile_from_gateway(&mut updated, &next_gateway)
                    .map_err(invalid_params)?;
                candidate.ai_gateway = next_gateway;
                if updated.api_key.is_none() {
                    candidate.ai_gateway_profiles.active_profile_id = None;
                    active_binding_changed = true;
                }
            }

            let profile_changed = candidate.ai_gateway_profiles.profiles[idx] != updated;
            candidate.ai_gateway_profiles.profiles[idx] = updated;
            if profile_changed || active_binding_changed {
                candidate.ai_gateway_profiles.revision = candidate
                    .ai_gateway_profiles
                    .revision
                    .checked_add(1)
                    .ok_or_else(|| invalid_params("ai_gateway_profiles revision overflow"))?;
            }

            Ok(Some((
                model_provider::project_from_snapshot(candidate),
                candidate.ai_gateway_profiles.clone(),
            )))
        })
        .await?
        .ok_or_else(|| precondition_failed("provider profiles revision conflict"))?;

    finalize_committed_snapshot(db, committed_active, committed_profiles).await
}

#[utoipa::path(
    tag = TAG,
    summary = "Update a saved main AI gateway profile",
    params(("id" = String, Path, description = "Profile ID")),
    request_body = UpdateMainGatewayProfileRequest,
    responses(
        (status = 200, description = "Updated profile and gateway snapshot", body = RestResponse<ModelGatewaySnapshotPublic>),
    ),
)]
#[put("/provider/profiles/{id}")]
pub async fn update_model_provider_profile(
    path: web::Path<String>,
    body: web::Json<UpdateMainGatewayProfileRequest>,
) -> Result<HttpResponse, DeskSignalError> {
    Ok(no_store_ok(
        update_model_provider_profile_on(crate::db::get_db(), path.into_inner(), body.into_inner())
            .await?,
    ))
}

pub(crate) async fn delete_model_provider_profile_on(
    db: &crate::config::connection::DatabaseConnection,
    profile_id: String,
    expected_profiles_revision: &str,
) -> Result<ModelGatewaySnapshotPublic, DeskSignalError> {
    let expected_profiles_revision =
        parse_canonical_u64(expected_profiles_revision).map_err(invalid_params)?;

    let (committed_active, committed_profiles) = db
        .config_context()
        .update::<_, DeskSignalError, _>(|candidate| {
            if candidate.ai_gateway_profiles.revision != expected_profiles_revision {
                return Err(precondition_failed("provider profiles revision conflict"));
            }
            let Some(idx) = candidate
                .ai_gateway_profiles
                .profiles
                .iter()
                .position(|p| p.id == profile_id)
            else {
                return Err(invalid_params("provider profile not found"));
            };
            candidate.ai_gateway_profiles.profiles.remove(idx);
            if candidate.ai_gateway_profiles.active_profile_id.as_deref()
                == Some(profile_id.as_str())
            {
                candidate.ai_gateway_profiles.active_profile_id = None;
            }
            candidate.ai_gateway_profiles.revision = candidate
                .ai_gateway_profiles
                .revision
                .checked_add(1)
                .ok_or_else(|| invalid_params("ai_gateway_profiles revision overflow"))?;

            Ok(Some((
                model_provider::project_from_snapshot(candidate),
                candidate.ai_gateway_profiles.clone(),
            )))
        })
        .await?
        .ok_or_else(|| precondition_failed("provider profiles revision conflict"))?;

    finalize_committed_snapshot(db, committed_active, committed_profiles).await
}

#[utoipa::path(
    tag = TAG,
    summary = "Delete a saved main AI gateway profile",
    params(
        ("id" = String, Path, description = "Profile ID"),
        DeleteGatewayProfileQuery,
    ),
    responses(
        (status = 200, description = "Deleted profile and updated gateway snapshot", body = RestResponse<ModelGatewaySnapshotPublic>),
    ),
)]
#[delete("/provider/profiles/{id}")]
pub async fn delete_model_provider_profile(
    path: web::Path<String>,
    query: web::Query<DeleteGatewayProfileQuery>,
) -> Result<HttpResponse, DeskSignalError> {
    Ok(no_store_ok(
        delete_model_provider_profile_on(
            crate::db::get_db(),
            path.into_inner(),
            &query.expected_profiles_revision,
        )
        .await?,
    ))
}

pub(crate) async fn activate_model_provider_profile_on(
    db: &crate::config::connection::DatabaseConnection,
    profile_id: String,
    req: ActivateMainGatewayProfileRequest,
) -> Result<ModelGatewaySnapshotPublic, DeskSignalError> {
    let expected_profiles_revision =
        parse_canonical_u64(&req.expected_profiles_revision).map_err(invalid_params)?;
    let expected_connection =
        parse_canonical_i64(&req.expected_connection_revision).map_err(invalid_params)?;
    let expected_profile =
        parse_canonical_i64(&req.expected_profile_revision).map_err(invalid_params)?;
    let expected_configuration =
        parse_canonical_i64(&req.expected_configuration_revision).map_err(invalid_params)?;

    let (committed_active, committed_profiles) = db
        .config_context()
        .update::<_, DeskSignalError, _>(|candidate| {
            if candidate.ai_gateway_profiles.revision != expected_profiles_revision {
                return Err(precondition_failed("provider profiles revision conflict"));
            }
            let current = &candidate.ai_gateway;
            if (
                current.connection_revision,
                current.profile_revision,
                current.configuration_revision,
            ) != (
                expected_connection,
                expected_profile,
                expected_configuration,
            ) {
                return Err(precondition_failed(
                    "provider configuration revision conflict",
                ));
            }
            let Some(idx) = candidate
                .ai_gateway_profiles
                .profiles
                .iter()
                .position(|p| p.id == profile_id)
            else {
                return Err(invalid_params("provider profile not found"));
            };
            let mut target = candidate.ai_gateway_profiles.profiles[idx].clone();
            if !target.api_key_set() {
                return Err(precondition_failed(
                    "cannot activate a profile without an api_key",
                ));
            }
            let normalized_url = target.normalized_base_url().map_err(invalid_params)?;
            validate_ssrf_url(&normalized_url)?;
            target
                .request_profile()
                .map_err(invalid_params)?
                .validate_for_use_case(
                    target.wire_protocol,
                    ModelUseCase::Completion,
                    Some(i64::from(candidate.terminal_completion.max_output_tokens)),
                )
                .map_err(|e| invalid_params(e.to_string()))?;

            let (next_gateway, _) =
                replace_main_gateway_from_profile(current, &target).map_err(invalid_params)?;
            let profile_changed = sync_main_profile_from_gateway(&mut target, &next_gateway)
                .map_err(invalid_params)?;
            let binding_changed = candidate.ai_gateway_profiles.active_profile_id.as_deref()
                != Some(profile_id.as_str());

            candidate.ai_gateway = next_gateway;
            candidate.ai_gateway_profiles.profiles[idx] = target;
            candidate.ai_gateway_profiles.active_profile_id = Some(profile_id);
            if profile_changed || binding_changed {
                candidate.ai_gateway_profiles.revision = candidate
                    .ai_gateway_profiles
                    .revision
                    .checked_add(1)
                    .ok_or_else(|| invalid_params("ai_gateway_profiles revision overflow"))?;
            }

            Ok(Some((
                model_provider::project_from_snapshot(candidate),
                candidate.ai_gateway_profiles.clone(),
            )))
        })
        .await?
        .ok_or_else(|| precondition_failed("provider configuration revision conflict"))?;

    finalize_committed_snapshot(db, committed_active, committed_profiles).await
}

#[utoipa::path(
    tag = TAG,
    summary = "Activate a saved main AI gateway profile",
    params(("id" = String, Path, description = "Profile ID")),
    request_body = ActivateMainGatewayProfileRequest,
    responses(
        (status = 200, description = "Activated profile and updated gateway snapshot", body = RestResponse<ModelGatewaySnapshotPublic>),
    ),
)]
#[post("/provider/profiles/{id}/activate")]
pub async fn activate_model_provider_profile(
    path: web::Path<String>,
    body: web::Json<ActivateMainGatewayProfileRequest>,
) -> Result<HttpResponse, DeskSignalError> {
    Ok(no_store_ok(
        activate_model_provider_profile_on(
            crate::db::get_db(),
            path.into_inner(),
            body.into_inner(),
        )
        .await?,
    ))
}

/// Run a minimal chat probe against `seam` and shape the outcome. Kept separate
/// from the handler so tests can inject a stub [`ModelSeam`] and exercise the
/// success / error mapping without a real upstream call.
async fn run_probe(
    seam: &dyn ModelSeam,
    supports_image_input: bool,
    observation_status: ProbeObservationStatus,
) -> Result<ProviderTestDto, DeskSignalError> {
    let expectation = provider_probe_request(ModelCapabilities {
        image_input: supports_image_input,
    });
    let mut request =
        ModelRequest::text_only(vec![expectation.message.clone()], ResponseFormatSpec::None);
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
    let observation = request.observation.clone();

    let started = Instant::now();
    let mut sink = NullTurnSink;
    let turn = seam.call(request, &mut sink).await.map_err(|e| {
        DeskSignalError::new_custom_error(
            DeskErrorCode::SYSTEM_ERROR,
            &format!("Test failed: {}", e.message),
        )
    })?;
    let latency_ms = started.elapsed().as_millis() as u64;
    if turn.provider_meta.reasoning_observed
        && turn.stop_reason == desk_diagnose_core::chat::StopReason::MaxTokens
        && turn.text.trim().is_empty()
    {
        desk_diagnose_core::model_observability::record_structured_output(
            &turn,
            false,
            observation.as_ref(),
            jiff::Timestamp::now().as_millisecond(),
        );
        return Err(precondition_failed(
            "Test failed: the reasoning budget exhausted the probe output limit before any answer was produced; increase runtime_max_output_tokens",
        ));
    }
    let validation = expectation.verify_turn(&turn);
    desk_diagnose_core::model_observability::record_structured_output(
        &turn,
        validation.is_ok(),
        observation.as_ref(),
        jiff::Timestamp::now().as_millisecond(),
    );
    validation.map_err(|message| {
        DeskSignalError::new_custom_error(
            if expectation.required_marker.is_some()
                && turn.stop_reason == desk_diagnose_core::chat::StopReason::EndTurn
            {
                DeskErrorCode::AI_MODEL_IMAGE_INPUT_UNSUPPORTED
            } else {
                DeskErrorCode::SYSTEM_ERROR
            },
            &format!("Test failed: {message}"),
        )
    })?;
    Ok(ProviderTestDto {
        latency_ms,
        validated_capabilities: expectation.validated_capabilities(),
        reasoning_observed: turn.provider_meta.reasoning_observed,
        reasoning_tokens: turn
            .provider_meta
            .reasoning_tokens
            .and_then(|tokens| i64::try_from(tokens).ok()),
        stop_reason: serde_json::to_value(turn.stop_reason)
            .ok()
            .and_then(|value| value.as_str().map(str::to_string))
            .unwrap_or_else(|| "other".to_string()),
        observation_status,
    })
}

async fn execute_prepared_probe(
    db: &crate::config::connection::DatabaseConnection,
    prepared: PreparedMainProbe,
    seam: &dyn ModelSeam,
) -> Result<ProviderTestDto, DeskSignalError> {
    let mut dto = run_probe(
        seam,
        prepared.candidate.supports_image_input,
        ProbeObservationStatus::CandidateOnly,
    )
    .await?;
    if !prepared.eligible_for_observation {
        dto.observation_status = ProbeObservationStatus::CandidateOnly;
        return Ok(dto);
    }
    let validated_capabilities = serde_json::Value::Object(
        dto.validated_capabilities
            .iter()
            .map(|capability| (capability.clone(), serde_json::Value::Bool(true)))
            .collect(),
    );
    let saved = model_provider::save_probe_observation_if_current(
        db,
        &prepared.starting_instance,
        model_provider::ModelProbeObservation {
            connection_revision: prepared.starting_connection_revision,
            profile_revision: prepared.starting_profile_revision,
            tested_at: desk_agent_data_store::datetime::utc_now(),
            reasoning_observed: dto.reasoning_observed,
            reasoning_tokens: dto.reasoning_tokens,
            stop_reason: Some(dto.stop_reason.clone()),
            validated_capabilities,
            current: true,
        },
    )
    .await?;
    dto.observation_status = if saved {
        ProbeObservationStatus::SavedCurrent
    } else {
        ProbeObservationStatus::Stale
    };
    Ok(dto)
}

#[utoipa::path(
    tag = TAG,
    summary = "Test the model-provider AI call chain",
    request_body = ProviderTestParams,
    responses(
        (status = 200, description = "Connectivity test result", body = RestResponse<ProviderTestDto>),
    ),
)]
#[post("/provider/test")]
pub async fn test_model_provider(
    body: web::Json<ProviderTestParams>,
) -> Result<HttpResponse, DeskSignalError> {
    use crate::config::ConfigConnection;
    let db = crate::db::get_db();
    // Extract a snapshot briefly and drop the read guard before network I/O.
    let (stored, profiles, max_output_tokens) = {
        let snapshot = db.config_read().await;
        (
            model_provider::project_from_snapshot(&snapshot),
            snapshot.ai_gateway_profiles.clone(),
            snapshot.terminal_completion.max_output_tokens,
        )
    };
    let prepared = prepare_probe(&stored, &profiles, max_output_tokens, body.into_inner())?;
    let seam = SignalModelSeam::from_config(&prepared.candidate)
        .map_err(|e| precondition_failed(&e.message))?;
    let dto = execute_prepared_probe(db, prepared, &seam).await?;
    Ok(no_store_ok(dto))
}

#[cfg(test)]
mod tests;
