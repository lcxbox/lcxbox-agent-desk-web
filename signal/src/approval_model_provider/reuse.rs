use super::{ApprovalModelConfig, attach_probe_observation, project_from_snapshot};
use crate::{
    config::{ConfigConnection, connection::DatabaseConnection},
    error::DeskSignalError,
    gateway_profiles::{
        ApprovalGatewayProfilesConfig, NormalizedBaseUrl, check_normalized_provider_url,
        parse_canonical_i64, parse_canonical_u64,
    },
};
use desk_utils::error::DeskErrorCode;
use serde::Deserialize;
use utoipa::ToSchema;

#[derive(Clone, Deserialize, ToSchema)]
pub struct ApprovalModelReuseParams {
    #[schema(value_type = String)]
    pub expected_configuration_revision: String,
    #[schema(value_type = String)]
    pub expected_connection_revision: String,
    #[schema(value_type = String)]
    pub expected_profile_revision: String,
    #[schema(value_type = String)]
    pub expected_profiles_revision: String,
    #[schema(value_type = String)]
    pub expected_source_connection_revision: String,
    #[schema(value_type = String)]
    pub expected_source_profile_revision: String,
}

pub(crate) fn validate_provider_url(config: &ApprovalModelConfig) -> Result<(), DeskSignalError> {
    if let Some(base_url) = config.gateway.base_url.as_deref()
        && !base_url.trim().is_empty()
    {
        let normalized = NormalizedBaseUrl::parse(base_url).map_err(|_| {
            DeskSignalError::new_custom_error(
                DeskErrorCode::INVALID_PARAMS,
                "approval model base_url is invalid",
            )
        })?;
        check_normalized_provider_url(
            &normalized,
            crate::model_dial::configured_ssrf_mode(),
            crate::model_dial::configured_enforce_public_tls(),
        )
        .map_err(|_| {
            DeskSignalError::new_custom_error(
                DeskErrorCode::INVALID_PARAMS,
                "approval model base_url is not permitted",
            )
        })?;
    }
    Ok(())
}

/// Copy the latest saved gateway under the same guard that protects the target
/// and source revisions, returning the exact committed snapshot projection.
pub async fn reuse_ai_gateway(
    db: &DatabaseConnection,
    params: &ApprovalModelReuseParams,
) -> Result<(ApprovalModelConfig, ApprovalGatewayProfilesConfig), DeskSignalError> {
    let expected_configuration_revision =
        parse_canonical_i64(&params.expected_configuration_revision)
            .map_err(|e| DeskSignalError::new_custom_error(DeskErrorCode::INVALID_PARAMS, &e))?;
    let expected_connection_revision = parse_canonical_i64(&params.expected_connection_revision)
        .map_err(|e| DeskSignalError::new_custom_error(DeskErrorCode::INVALID_PARAMS, &e))?;
    let expected_profile_revision = parse_canonical_i64(&params.expected_profile_revision)
        .map_err(|e| DeskSignalError::new_custom_error(DeskErrorCode::INVALID_PARAMS, &e))?;
    let expected_profiles_revision = parse_canonical_u64(&params.expected_profiles_revision)
        .map_err(|e| DeskSignalError::new_custom_error(DeskErrorCode::INVALID_PARAMS, &e))?;
    let expected_source_connection_revision =
        parse_canonical_i64(&params.expected_source_connection_revision)
            .map_err(|e| DeskSignalError::new_custom_error(DeskErrorCode::INVALID_PARAMS, &e))?;
    let expected_source_profile_revision =
        parse_canonical_i64(&params.expected_source_profile_revision)
            .map_err(|e| DeskSignalError::new_custom_error(DeskErrorCode::INVALID_PARAMS, &e))?;

    let (mut committed_active, committed_profiles) = db
        .config_context()
        .update::<_, DeskSignalError, _>(|candidate| {
            let current = &candidate.approval_gateway;
            if (
                current.configuration_revision,
                current.gateway.connection_revision,
                current.gateway.profile_revision,
                candidate.approval_gateway_profiles.revision,
            ) != (
                expected_configuration_revision,
                expected_connection_revision,
                expected_profile_revision,
                expected_profiles_revision,
            ) {
                return Err(DeskSignalError::new_custom_error(
                    DeskErrorCode::PRECONDITION_FAILED,
                    "approval model configuration revision conflict",
                ));
            }
            let source = &candidate.ai_gateway;
            if (source.connection_revision, source.profile_revision)
                != (
                    expected_source_connection_revision,
                    expected_source_profile_revision,
                )
            {
                return Err(DeskSignalError::new_custom_error(
                    DeskErrorCode::PRECONDITION_FAILED,
                    "AI gateway revision changed before reuse",
                ));
            }
            if !source.is_configured() {
                return Err(DeskSignalError::new_custom_error(
                    DeskErrorCode::PRECONDITION_FAILED,
                    "AI gateway is not configured",
                ));
            }
            let mut copied = current.clone();
            let mut options = source.request_options.clone();
            // This independent connection has no approval-specific cache validation.
            desk_diagnose_core::prompt_cache::reset_connection(&mut options);
            copied.apply_reuse_from(source, options).map_err(|error| {
                DeskSignalError::new_custom_error(DeskErrorCode::INVALID_PARAMS, &error)
            })?;
            copied.gateway.request_profile().map_err(|error| {
                DeskSignalError::new_custom_error(DeskErrorCode::INVALID_PARAMS, &error.to_string())
            })?;
            validate_provider_url(&copied)?;
            candidate.approval_gateway = copied;
            if candidate
                .approval_gateway_profiles
                .active_profile_id
                .take()
                .is_some()
            {
                candidate.approval_gateway_profiles.revision = candidate
                    .approval_gateway_profiles
                    .revision
                    .checked_add(1)
                    .ok_or_else(|| {
                        DeskSignalError::new_custom_error(
                            DeskErrorCode::INVALID_PARAMS,
                            "approval_gateway_profiles revision overflow",
                        )
                    })?;
            }
            Ok(Some((
                project_from_snapshot(candidate),
                candidate.approval_gateway_profiles.clone(),
            )))
        })
        .await?
        .ok_or_else(|| {
            DeskSignalError::new_custom_error(
                DeskErrorCode::PRECONDITION_FAILED,
                "approval model configuration revision conflict",
            )
        })?;
    // Attach the observation strictly against the committed snapshot without re-reading config.
    attach_probe_observation(db, &mut committed_active).await?;
    Ok((committed_active, committed_profiles))
}

#[cfg(test)]
mod tests;
