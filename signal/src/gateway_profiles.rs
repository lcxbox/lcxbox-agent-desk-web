//! OSS multi-profile storage, URL normalization, strict validation, and
//! 4-layer transition logic for the main AI and approval model gateways.

use std::collections::HashSet;
use std::fmt;

use desk_diagnose_core::model_profile::{
    DEFAULT_RUNTIME_MAX_OUTPUT_TOKENS, MODEL_PROFILE_SCHEMA_VERSION, ModelRequestProfile,
    ModelUseCase, OutputLimitField, ReasoningContract, WireProtocol,
};
use sea_orm::DbErr;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use crate::config::{GlobalConfig, invalid};
use crate::model_provider::{
    EXEC_APPROVAL_TIMEOUT_MAX_SECS, EXEC_APPROVAL_TIMEOUT_MIN_SECS, MAX_SAME_TOOL_CALLS_MAX,
    MAX_SAME_TOOL_CALLS_MIN, MAX_STEPS_MAX, MAX_STEPS_MIN, ModelProviderConfig, ResponseFormatMode,
    step_budget_covers_same_tool_limit,
};

pub const MAX_SAVED_PROFILES: usize = 32;
pub const MAX_PROFILE_NAME_CHARS: usize = 64;
pub const MAX_BASE_URL_BYTES: usize = 2048;
pub const MAX_MODEL_BYTES: usize = 256;
pub const MAX_API_KEY_BYTES: usize = 4096;
pub const MAX_REQUEST_OPTIONS_JSON_BYTES: usize = 32 * 1024;

/// Shared probe write-back status across main and approval model probes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ProbeObservationStatus {
    SavedCurrent,
    CandidateOnly,
    Stale,
}

/// Canonical HTTP(S) base URL used for endpoint binding, SSRF checks, and dialing.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct NormalizedBaseUrl(String);

impl NormalizedBaseUrl {
    /// Parse and normalize an HTTP(S) base URL, rejecting userinfo, query, and
    /// fragment components.
    pub fn parse(raw: &str) -> Result<Self, String> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err("base_url must not be empty".to_string());
        }
        if trimmed.len() > MAX_BASE_URL_BYTES {
            return Err(format!(
                "base_url exceeds maximum length of {MAX_BASE_URL_BYTES} bytes"
            ));
        }
        // Reject even an empty `@` userinfo separator in the authority segment.
        if let Some(after_scheme) = trimmed.split("://").nth(1) {
            let authority = after_scheme.split(['/', '?', '#']).next().unwrap_or("");
            if authority.contains('@') {
                return Err("base_url must not contain userinfo".to_string());
            }
        }
        let mut parsed =
            url::Url::parse(trimmed).map_err(|_| "base_url is not a valid URL".to_string())?;
        if !matches!(parsed.scheme(), "http" | "https") {
            return Err("base_url scheme must be http or https".to_string());
        }
        if !parsed.has_host() || parsed.host_str().is_none_or(str::is_empty) {
            return Err("base_url must include a host".to_string());
        }
        if !parsed.username().is_empty() || parsed.password().is_some() {
            return Err("base_url must not contain userinfo".to_string());
        }
        if parsed.query().is_some() {
            return Err("base_url must not contain a query string".to_string());
        }
        if parsed.fragment().is_some() {
            return Err("base_url must not contain a fragment".to_string());
        }
        let trimmed_path = parsed.path().trim_end_matches('/').to_string();
        parsed.set_path(&trimmed_path);
        let normalized = parsed.as_str().trim_end_matches('/').to_string();
        if normalized.len() > MAX_BASE_URL_BYTES {
            return Err(format!(
                "base_url exceeds maximum length of {MAX_BASE_URL_BYTES} bytes"
            ));
        }
        Ok(Self(normalized))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn scheme_is_tls(&self) -> bool {
        self.0.starts_with("https://")
    }

    pub fn endpoint(&self, suffix: &str) -> String {
        format!("{}/{}", self.0, suffix.trim_start_matches('/'))
    }
}

impl fmt::Display for NormalizedBaseUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

pub fn endpoint_binding_key(
    wire_protocol: WireProtocol,
    base_url: &NormalizedBaseUrl,
) -> (WireProtocol, NormalizedBaseUrl) {
    (wire_protocol, base_url.clone())
}

pub fn check_normalized_provider_url(
    base_url: &NormalizedBaseUrl,
    mode: desk_utils::ssrf::ProviderSsrfMode,
    enforce_public_tls: bool,
) -> Result<(), desk_utils::ssrf::SsrfError> {
    desk_utils::ssrf::check_provider_url(base_url.as_str(), mode, enforce_public_tls)
}

/// Parse a canonical positive decimal string (`"1"`, `"9007199254740993"`),
/// rejecting empty values, whitespace, signs, and leading zeros.
pub fn parse_canonical_i64(raw: &str) -> Result<i64, String> {
    if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return Err("revision must be a canonical positive decimal integer".to_string());
    }
    let parsed = raw
        .parse::<i64>()
        .map_err(|_| "revision is out of range".to_string())?;
    if parsed < 1 || parsed.to_string() != raw {
        return Err("revision must be a canonical positive decimal integer".to_string());
    }
    Ok(parsed)
}

/// Parse a canonical positive decimal `u64` string (`1..=u64::MAX`).
pub fn parse_canonical_u64(raw: &str) -> Result<u64, String> {
    if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return Err("revision must be a canonical positive decimal integer".to_string());
    }
    let parsed = raw
        .parse::<u64>()
        .map_err(|_| "revision is out of range".to_string())?;
    if parsed < 1 || parsed.to_string() != raw {
        return Err("revision must be a canonical positive decimal integer".to_string());
    }
    Ok(parsed)
}

/// Serde helper that serializes positive `i64` revisions as canonical decimal
/// strings and requires canonical decimal strings on deserialization.
pub mod canonical_decimal_i64 {
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(value: &i64, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&value.to_string())
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<i64, D::Error> {
        let raw = String::deserialize(deserializer)?;
        super::parse_canonical_i64(&raw).map_err(serde::de::Error::custom)
    }
}

/// Mutually exclusive API key source when creating a saved profile.
/// Unit variants are declared as empty struct variants so Serde 1.0.228 with
/// `deny_unknown_fields` rejects unexpected extra keys.
#[derive(Clone, Deserialize, ToSchema)]
#[serde(tag = "mode", rename_all = "snake_case", deny_unknown_fields)]
pub enum ApiKeyInput {
    Set { value: String },
    Empty {},
    CopyFromActive {},
    CopyFromProfile { profile_id: String },
}

impl fmt::Debug for ApiKeyInput {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Set { .. } => f.debug_struct("Set").field("value", &"***").finish(),
            Self::Empty {} => f.debug_struct("Empty").finish(),
            Self::CopyFromActive {} => f.debug_struct("CopyFromActive").finish(),
            Self::CopyFromProfile { profile_id } => f
                .debug_struct("CopyFromProfile")
                .field("profile_id", profile_id)
                .finish(),
        }
    }
}

fn default_profile_schema_version() -> u16 {
    MODEL_PROFILE_SCHEMA_VERSION
}

fn default_request_options() -> serde_json::Value {
    serde_json::json!({})
}

fn default_runtime_max_output_tokens() -> i64 {
    DEFAULT_RUNTIME_MAX_OUTPUT_TOKENS
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SavedMainGatewayProfile {
    pub id: String,
    pub name: String,
    pub wire_protocol: WireProtocol,
    pub model: String,
    pub base_url: String,
    pub output_limit_field: OutputLimitField,
    pub max_context_tokens: i64,
    #[serde(default)]
    pub api_key: Option<String>,
    #[serde(default)]
    pub supports_image_input: bool,
    #[serde(default)]
    pub reasoning_contract: ReasoningContract,
    #[serde(default)]
    pub anthropic_prefix_binding: bool,
    #[serde(default = "default_profile_schema_version")]
    pub profile_schema_version: u16,
    #[serde(default = "default_request_options")]
    pub request_options: serde_json::Value,
    #[serde(default = "default_runtime_max_output_tokens")]
    pub runtime_max_output_tokens: i64,
    #[serde(default)]
    pub response_format: ResponseFormatMode,
}

impl fmt::Debug for SavedMainGatewayProfile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SavedMainGatewayProfile")
            .field("id", &self.id)
            .field("name", &self.name)
            .field("wire_protocol", &self.wire_protocol)
            .field("model", &self.model)
            .field("base_url", &self.base_url)
            .field("api_key", &self.api_key.as_ref().map(|_| "***"))
            .field("supports_image_input", &self.supports_image_input)
            .field("reasoning_contract", &self.reasoning_contract)
            .field("anthropic_prefix_binding", &self.anthropic_prefix_binding)
            .field("profile_schema_version", &self.profile_schema_version)
            .field("request_options", &self.request_options)
            .field("output_limit_field", &self.output_limit_field)
            .field("runtime_max_output_tokens", &self.runtime_max_output_tokens)
            .field("max_context_tokens", &self.max_context_tokens)
            .field("response_format", &self.response_format)
            .finish()
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SavedApprovalGatewayProfile {
    pub id: String,
    pub name: String,
    pub wire_protocol: WireProtocol,
    pub model: String,
    pub base_url: String,
    pub output_limit_field: OutputLimitField,
    pub max_context_tokens: i64,
    #[serde(default)]
    pub api_key: Option<String>,
    #[serde(default)]
    pub reasoning_contract: ReasoningContract,
    #[serde(default)]
    pub anthropic_prefix_binding: bool,
    #[serde(default = "default_profile_schema_version")]
    pub profile_schema_version: u16,
    #[serde(default = "default_request_options")]
    pub request_options: serde_json::Value,
    #[serde(default = "default_runtime_max_output_tokens")]
    pub runtime_max_output_tokens: i64,
}

impl fmt::Debug for SavedApprovalGatewayProfile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SavedApprovalGatewayProfile")
            .field("id", &self.id)
            .field("name", &self.name)
            .field("wire_protocol", &self.wire_protocol)
            .field("model", &self.model)
            .field("base_url", &self.base_url)
            .field("api_key", &self.api_key.as_ref().map(|_| "***"))
            .field("reasoning_contract", &self.reasoning_contract)
            .field("anthropic_prefix_binding", &self.anthropic_prefix_binding)
            .field("profile_schema_version", &self.profile_schema_version)
            .field("request_options", &self.request_options)
            .field("output_limit_field", &self.output_limit_field)
            .field("runtime_max_output_tokens", &self.runtime_max_output_tokens)
            .field("max_context_tokens", &self.max_context_tokens)
            .finish()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct MainGatewayProfilesConfig {
    pub revision: u64,
    pub active_profile_id: Option<String>,
    pub profiles: Vec<SavedMainGatewayProfile>,
}

impl Default for MainGatewayProfilesConfig {
    fn default() -> Self {
        Self {
            revision: 1,
            active_profile_id: None,
            profiles: Vec::new(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ApprovalGatewayProfilesConfig {
    pub revision: u64,
    pub active_profile_id: Option<String>,
    pub profiles: Vec<SavedApprovalGatewayProfile>,
}

impl Default for ApprovalGatewayProfilesConfig {
    fn default() -> Self {
        Self {
            revision: 1,
            active_profile_id: None,
            profiles: Vec::new(),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, ToSchema)]
pub struct SavedMainGatewayProfilePublic {
    pub id: String,
    pub name: String,
    #[schema(value_type = String)]
    pub wire_protocol: WireProtocol,
    pub model: String,
    pub supports_image_input: bool,
    pub base_url: String,
    pub api_key_set: bool,
    #[schema(value_type = String)]
    pub reasoning_contract: ReasoningContract,
    pub anthropic_prefix_binding: bool,
    pub profile_schema_version: u16,
    #[schema(value_type = Object)]
    pub request_options: serde_json::Value,
    #[schema(value_type = String)]
    pub output_limit_field: OutputLimitField,
    pub runtime_max_output_tokens: i64,
    #[schema(minimum = 4096, maximum = 16777216)]
    pub max_context_tokens: i64,
    pub response_format: ResponseFormatMode,
}

#[derive(Clone, Debug, Serialize, Deserialize, ToSchema)]
pub struct ModelProviderProfilesPublic {
    #[schema(value_type = String)]
    pub revision: String,
    pub active_profile_id: Option<String>,
    pub profiles: Vec<SavedMainGatewayProfilePublic>,
}

#[derive(Clone, Debug, Serialize, Deserialize, ToSchema)]
pub struct SavedApprovalGatewayProfilePublic {
    pub id: String,
    pub name: String,
    #[schema(value_type = String)]
    pub wire_protocol: WireProtocol,
    pub model: String,
    pub base_url: String,
    pub api_key_set: bool,
    #[schema(value_type = String)]
    pub reasoning_contract: ReasoningContract,
    pub anthropic_prefix_binding: bool,
    pub profile_schema_version: u16,
    #[schema(value_type = Object)]
    pub request_options: serde_json::Value,
    #[schema(value_type = String)]
    pub output_limit_field: OutputLimitField,
    pub runtime_max_output_tokens: i64,
    #[schema(minimum = 4096, maximum = 16777216)]
    pub max_context_tokens: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize, ToSchema)]
pub struct ApprovalModelProfilesPublic {
    #[schema(value_type = String)]
    pub revision: String,
    pub active_profile_id: Option<String>,
    pub profiles: Vec<SavedApprovalGatewayProfilePublic>,
}

impl SavedMainGatewayProfile {
    pub fn api_key_set(&self) -> bool {
        self.api_key.as_deref().is_some_and(|k| !k.is_empty())
    }

    pub fn public_view(&self) -> SavedMainGatewayProfilePublic {
        SavedMainGatewayProfilePublic {
            id: self.id.clone(),
            name: self.name.clone(),
            wire_protocol: self.wire_protocol,
            model: self.model.clone(),
            supports_image_input: self.supports_image_input,
            base_url: self.base_url.clone(),
            api_key_set: self.api_key_set(),
            reasoning_contract: self.reasoning_contract,
            anthropic_prefix_binding: self.anthropic_prefix_binding,
            profile_schema_version: self.profile_schema_version,
            request_options: self.request_options.clone(),
            output_limit_field: self.output_limit_field,
            runtime_max_output_tokens: self.runtime_max_output_tokens,
            max_context_tokens: self.max_context_tokens,
            response_format: self.response_format,
        }
    }

    pub fn request_profile(&self) -> Result<ModelRequestProfile, String> {
        let profile = ModelRequestProfile {
            profile_schema_version: self.profile_schema_version,
            reasoning_contract: self.reasoning_contract,
            anthropic_prefix_binding: self.anthropic_prefix_binding,
            request_options: self.request_options.clone(),
            output_limit_field: self.output_limit_field,
            runtime_max_output_tokens: self.runtime_max_output_tokens,
            max_context_tokens: self.max_context_tokens,
            profile_revision: 1,
        };
        profile
            .validate(self.wire_protocol)
            .map_err(|error| error.to_string())?;
        Ok(profile)
    }

    pub fn normalized_base_url(&self) -> Result<NormalizedBaseUrl, String> {
        NormalizedBaseUrl::parse(&self.base_url)
    }

    pub fn validate(&self) -> Result<(), String> {
        validate_uuid_v4(&self.id)?;
        validate_profile_name(&self.name)?;
        validate_model_name(&self.model)?;
        self.normalized_base_url()?;
        validate_optional_api_key(self.api_key.as_deref())?;
        validate_request_options_size(&self.request_options)?;
        self.request_profile()?;
        Ok(())
    }
}

impl SavedApprovalGatewayProfile {
    pub fn api_key_set(&self) -> bool {
        self.api_key.as_deref().is_some_and(|k| !k.is_empty())
    }

    pub fn public_view(&self) -> SavedApprovalGatewayProfilePublic {
        SavedApprovalGatewayProfilePublic {
            id: self.id.clone(),
            name: self.name.clone(),
            wire_protocol: self.wire_protocol,
            model: self.model.clone(),
            base_url: self.base_url.clone(),
            api_key_set: self.api_key_set(),
            reasoning_contract: self.reasoning_contract,
            anthropic_prefix_binding: self.anthropic_prefix_binding,
            profile_schema_version: self.profile_schema_version,
            request_options: self.request_options.clone(),
            output_limit_field: self.output_limit_field,
            runtime_max_output_tokens: self.runtime_max_output_tokens,
            max_context_tokens: self.max_context_tokens,
        }
    }

    pub fn request_profile(&self) -> Result<ModelRequestProfile, String> {
        let profile = ModelRequestProfile {
            profile_schema_version: self.profile_schema_version,
            reasoning_contract: self.reasoning_contract,
            anthropic_prefix_binding: self.anthropic_prefix_binding,
            request_options: self.request_options.clone(),
            output_limit_field: self.output_limit_field,
            runtime_max_output_tokens: self.runtime_max_output_tokens,
            max_context_tokens: self.max_context_tokens,
            profile_revision: 1,
        };
        profile
            .validate(self.wire_protocol)
            .map_err(|error| error.to_string())?;
        Ok(profile)
    }

    pub fn normalized_base_url(&self) -> Result<NormalizedBaseUrl, String> {
        NormalizedBaseUrl::parse(&self.base_url)
    }

    pub fn validate(&self) -> Result<(), String> {
        validate_uuid_v4(&self.id)?;
        validate_profile_name(&self.name)?;
        validate_model_name(&self.model)?;
        self.normalized_base_url()?;
        validate_optional_api_key(self.api_key.as_deref())?;
        validate_request_options_size(&self.request_options)?;
        self.request_profile()?;
        Ok(())
    }
}

impl MainGatewayProfilesConfig {
    pub fn public_view(&self) -> ModelProviderProfilesPublic {
        ModelProviderProfilesPublic {
            revision: self.revision.to_string(),
            active_profile_id: self.active_profile_id.clone(),
            profiles: self
                .profiles
                .iter()
                .map(SavedMainGatewayProfile::public_view)
                .collect(),
        }
    }

    pub fn validate(&self) -> Result<(), DbErr> {
        if self.revision < 1 || self.profiles.len() > MAX_SAVED_PROFILES {
            return Err(invalid("ai_gateway_profiles"));
        }
        if let Some(id) = self.active_profile_id.as_deref()
            && validate_uuid_v4(id).is_err()
        {
            return Err(invalid("ai_gateway_profiles.active_profile_id"));
        }
        let mut ids = HashSet::new();
        let mut names = HashSet::new();
        for profile in &self.profiles {
            profile
                .validate()
                .map_err(|_| invalid("ai_gateway_profiles.profiles"))?;
            if !ids.insert(profile.id.clone()) || !names.insert(normalized_name_key(&profile.name))
            {
                return Err(invalid("ai_gateway_profiles.profiles"));
            }
        }
        Ok(())
    }
}

impl ApprovalGatewayProfilesConfig {
    pub fn public_view(&self) -> ApprovalModelProfilesPublic {
        ApprovalModelProfilesPublic {
            revision: self.revision.to_string(),
            active_profile_id: self.active_profile_id.clone(),
            profiles: self
                .profiles
                .iter()
                .map(SavedApprovalGatewayProfile::public_view)
                .collect(),
        }
    }

    pub fn validate(&self) -> Result<(), DbErr> {
        if self.revision < 1 || self.profiles.len() > MAX_SAVED_PROFILES {
            return Err(invalid("approval_gateway_profiles"));
        }
        if let Some(id) = self.active_profile_id.as_deref()
            && validate_uuid_v4(id).is_err()
        {
            return Err(invalid("approval_gateway_profiles.active_profile_id"));
        }
        let mut ids = HashSet::new();
        let mut names = HashSet::new();
        for profile in &self.profiles {
            profile
                .validate()
                .map_err(|_| invalid("approval_gateway_profiles.profiles"))?;
            if !ids.insert(profile.id.clone()) || !names.insert(normalized_name_key(&profile.name))
            {
                return Err(invalid("approval_gateway_profiles.profiles"));
            }
        }
        Ok(())
    }
}

pub fn normalized_name_key(name: &str) -> String {
    name.trim().to_lowercase()
}

pub fn validate_uuid_v4(raw: &str) -> Result<(), String> {
    let parsed = uuid::Uuid::parse_str(raw).map_err(|_| "invalid profile id".to_string())?;
    if parsed.get_version() != Some(uuid::Version::Random) || parsed.hyphenated().to_string() != raw
    {
        return Err("profile id must be a canonical UUID v4".to_string());
    }
    Ok(())
}

pub fn validate_profile_name(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    let count = trimmed.chars().count();
    if count == 0 || count > MAX_PROFILE_NAME_CHARS {
        return Err(format!(
            "profile name must be 1..={MAX_PROFILE_NAME_CHARS} characters"
        ));
    }
    Ok(trimmed.to_string())
}

pub fn validate_model_name(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_MODEL_BYTES || raw.len() > MAX_MODEL_BYTES {
        return Err(format!(
            "model must be non-empty and at most {MAX_MODEL_BYTES} bytes"
        ));
    }
    Ok(trimmed.to_string())
}

pub fn validate_api_key_value(raw: &str) -> Result<String, String> {
    if raw.is_empty() || raw.len() > MAX_API_KEY_BYTES {
        return Err(format!(
            "api_key must be non-empty and at most {MAX_API_KEY_BYTES} bytes"
        ));
    }
    Ok(raw.to_string())
}

pub fn validate_optional_api_key(raw: Option<&str>) -> Result<(), String> {
    if let Some(key) = raw {
        validate_api_key_value(key)?;
    }
    Ok(())
}

pub fn validate_request_options_size(options: &serde_json::Value) -> Result<(), String> {
    if !options.is_object() {
        return Err("request_options must be a JSON object".to_string());
    }
    let bytes = serde_json::to_vec(options).map_err(|_| "invalid request_options".to_string())?;
    if bytes.len() > MAX_REQUEST_OPTIONS_JSON_BYTES {
        return Err(format!(
            "request_options JSON exceeds {MAX_REQUEST_OPTIONS_JSON_BYTES} bytes"
        ));
    }
    Ok(())
}

/// Active gateway state according to the 4-state validation matrix.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActiveGatewayState {
    /// State 1: initial all-empty slot.
    EmptySlot,
    /// State 2: connection & model complete, `api_key` is `None`.
    MissingApiKey,
    /// State 3: full active gateway with non-empty `api_key`.
    Configured,
}

/// Validate an active `ModelProviderConfig` against the 4-state matrix.
pub fn validate_active_gateway(
    config: &ModelProviderConfig,
    completion_max_output_tokens: Option<u32>,
    is_approval: bool,
) -> Result<ActiveGatewayState, DbErr> {
    let section = if is_approval {
        "approval_gateway"
    } else {
        "model_gateway"
    };
    if config.connection_revision < 1
        || config.profile_revision < 1
        || config.configuration_revision < 1
        || !config.request_options.is_object()
        || validate_request_options_size(&config.request_options).is_err()
        || !(MAX_STEPS_MIN..=MAX_STEPS_MAX).contains(&config.max_steps_per_turn)
        || !(MAX_SAME_TOOL_CALLS_MIN..=MAX_SAME_TOOL_CALLS_MAX)
            .contains(&config.max_same_tool_calls_per_turn)
        || !step_budget_covers_same_tool_limit(
            config.max_steps_per_turn,
            config.max_same_tool_calls_per_turn,
        )
        || !(EXEC_APPROVAL_TIMEOUT_MIN_SECS..=EXEC_APPROVAL_TIMEOUT_MAX_SECS)
            .contains(&config.exec_approval_timeout_secs)
        || !desk_diagnose_core::permission_tools::APPLICATION_SCOPE_USES_RANGE
            .contains(&config.application_scope_default_uses)
    {
        return Err(invalid(section));
    }
    if is_approval
        && (config.supports_image_input
            || config.response_format != ResponseFormatMode::JsonObject
            || config.native_tool_loading)
    {
        return Err(invalid(section));
    }
    if config.wire_protocol.is_none()
        && config.model.is_none()
        && config.base_url.is_none()
        && config.api_key.is_none()
    {
        let profile = ModelRequestProfile {
            reasoning_contract: config.reasoning_contract,
            anthropic_prefix_binding: config.anthropic_prefix_binding,
            profile_schema_version: config.profile_schema_version,
            request_options: config.request_options.clone(),
            output_limit_field: config.output_limit_field,
            runtime_max_output_tokens: config.runtime_max_output_tokens,
            max_context_tokens: config.max_context_tokens.unwrap_or(131_072),
            profile_revision: config.profile_revision,
        };
        profile
            .validate(WireProtocol::OpenAiChatCompletions)
            .map_err(|_| invalid(&format!("{section}.profile")))?;
        return Ok(ActiveGatewayState::EmptySlot);
    }

    let protocol = config
        .wire_protocol
        .ok_or_else(|| invalid(&format!("{section}.wire_protocol")))?;
    let model = config
        .model
        .as_deref()
        .ok_or_else(|| invalid(&format!("{section}.model")))?;
    validate_model_name(model).map_err(|_| invalid(&format!("{section}.model")))?;
    let base_url = config
        .base_url
        .as_deref()
        .ok_or_else(|| invalid(&format!("{section}.base_url")))?;
    NormalizedBaseUrl::parse(base_url).map_err(|_| invalid(&format!("{section}.base_url")))?;
    validate_optional_api_key(config.api_key.as_deref())
        .map_err(|_| invalid(&format!("{section}.api_key")))?;

    let profile = config
        .request_profile()
        .map_err(|_| invalid(&format!("{section}.profile")))?;
    if let Some(cap) = completion_max_output_tokens {
        profile
            .validate_for_use_case(protocol, ModelUseCase::Completion, Some(i64::from(cap)))
            .map_err(|_| invalid(&format!("{section}.profile")))?;
    }
    if config.api_key_set() {
        Ok(ActiveGatewayState::Configured)
    } else {
        Ok(ActiveGatewayState::MissingApiKey)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GatewayTransitionResult {
    pub connection_changed: bool,
    pub history_binding_changed: bool,
    pub profile_changed: bool,
    pub configuration_changed: bool,
}

/// Apply the 4-layer diff and normalization transition from `previous` to
/// `candidate`. All revision increments use `checked_add(1)`.
pub fn transition_gateway(
    previous: &ModelProviderConfig,
    candidate: &mut ModelProviderConfig,
) -> Result<GatewayTransitionResult, String> {
    let prev_url = previous
        .base_url
        .as_deref()
        .map(NormalizedBaseUrl::parse)
        .transpose()?;
    let next_url = candidate
        .base_url
        .as_deref()
        .map(NormalizedBaseUrl::parse)
        .transpose()?;
    if let Some(ref normalized) = next_url {
        candidate.base_url = Some(normalized.as_str().to_string());
    }

    // 1. connection_changed: wire_protocol, NormalizedBaseUrl, or api_key.
    let connection_changed = previous.wire_protocol != candidate.wire_protocol
        || prev_url != next_url
        || previous.api_key != candidate.api_key;
    if connection_changed {
        desk_diagnose_core::prompt_cache::reset_connection(&mut candidate.request_options);
        candidate.native_tool_loading = false;
        candidate.connection_revision = previous
            .connection_revision
            .checked_add(1)
            .ok_or_else(|| "connection_revision overflow".to_string())?;
        candidate.probe_observation = None;
    } else {
        candidate.connection_revision = previous.connection_revision;
    }

    // 2. history_binding_changed: only when !connection_changed and model or
    // non-cache options changed. Leaving non-cache options unchanged allows
    // toggling `prompt_cache.cache_history` without triggering reset_history.
    let old_non_cache = desk_diagnose_core::prompt_cache::without_cache(&previous.request_options);
    let next_non_cache =
        desk_diagnose_core::prompt_cache::without_cache(&candidate.request_options);
    let history_binding_changed = !connection_changed
        && (previous.model != candidate.model || old_non_cache != next_non_cache);
    if history_binding_changed {
        desk_diagnose_core::prompt_cache::reset_history(&mut candidate.request_options);
        candidate.native_tool_loading = false;
    }

    // 3. profile_changed: compare post-normalization final values including response_format.
    let profile_changed = previous.model != candidate.model
        || previous.supports_image_input != candidate.supports_image_input
        || previous.reasoning_contract != candidate.reasoning_contract
        || previous.anthropic_prefix_binding != candidate.anthropic_prefix_binding
        || previous.profile_schema_version != candidate.profile_schema_version
        || previous.request_options != candidate.request_options
        || previous.output_limit_field != candidate.output_limit_field
        || previous.runtime_max_output_tokens != candidate.runtime_max_output_tokens
        || previous.max_context_tokens != candidate.max_context_tokens
        || previous.response_format != candidate.response_format;
    if profile_changed {
        candidate.native_tool_loading = false;
        candidate.profile_revision = previous
            .profile_revision
            .checked_add(1)
            .ok_or_else(|| "profile_revision overflow".to_string())?;
        candidate.probe_observation = None;
    } else {
        candidate.profile_revision = previous.profile_revision;
    }

    // 4. configuration_changed: connection, profile, native_tool_loading, or the
    // 5 execution policy fields.
    let configuration_changed = connection_changed
        || profile_changed
        || previous.native_tool_loading != candidate.native_tool_loading
        || previous.exec_enabled != candidate.exec_enabled
        || previous.max_same_tool_calls_per_turn != candidate.max_same_tool_calls_per_turn
        || previous.max_steps_per_turn != candidate.max_steps_per_turn
        || previous.exec_approval_timeout_secs != candidate.exec_approval_timeout_secs
        || previous.application_scope_default_uses != candidate.application_scope_default_uses;
    if configuration_changed {
        candidate.configuration_revision = previous
            .configuration_revision
            .checked_add(1)
            .ok_or_else(|| "configuration_revision overflow".to_string())?;
    } else {
        candidate.configuration_revision = previous.configuration_revision;
    }

    Ok(GatewayTransitionResult {
        connection_changed,
        history_binding_changed,
        profile_changed,
        configuration_changed,
    })
}

pub fn main_gateway_matches_profile(
    gateway: &ModelProviderConfig,
    profile: &SavedMainGatewayProfile,
) -> bool {
    if !gateway.is_configured() || !profile.api_key_set() {
        return false;
    }
    let Ok(gateway_url) = gateway
        .base_url
        .as_deref()
        .ok_or(())
        .and_then(|u| NormalizedBaseUrl::parse(u).map_err(|_| ()))
    else {
        return false;
    };
    let Ok(profile_url) = profile.normalized_base_url() else {
        return false;
    };
    gateway.wire_protocol == Some(profile.wire_protocol)
        && gateway_url == profile_url
        && gateway.api_key == profile.api_key
        && gateway.model.as_deref().map(str::trim) == Some(profile.model.trim())
        && gateway.supports_image_input == profile.supports_image_input
        && gateway.reasoning_contract == profile.reasoning_contract
        && gateway.anthropic_prefix_binding == profile.anthropic_prefix_binding
        && gateway.profile_schema_version == profile.profile_schema_version
        && gateway.request_options == profile.request_options
        && gateway.output_limit_field == profile.output_limit_field
        && gateway.runtime_max_output_tokens == profile.runtime_max_output_tokens
        && gateway.max_context_tokens == Some(profile.max_context_tokens)
        && gateway.response_format == profile.response_format
}

pub fn approval_gateway_matches_profile(
    gateway: &ModelProviderConfig,
    profile: &SavedApprovalGatewayProfile,
) -> bool {
    if !gateway.is_configured()
        || !profile.api_key_set()
        || gateway.supports_image_input
        || gateway.response_format != ResponseFormatMode::JsonObject
    {
        return false;
    }
    let Ok(gateway_url) = gateway
        .base_url
        .as_deref()
        .ok_or(())
        .and_then(|u| NormalizedBaseUrl::parse(u).map_err(|_| ()))
    else {
        return false;
    };
    let Ok(profile_url) = profile.normalized_base_url() else {
        return false;
    };
    gateway.wire_protocol == Some(profile.wire_protocol)
        && gateway_url == profile_url
        && gateway.api_key == profile.api_key
        && gateway.model.as_deref().map(str::trim) == Some(profile.model.trim())
        && gateway.reasoning_contract == profile.reasoning_contract
        && gateway.anthropic_prefix_binding == profile.anthropic_prefix_binding
        && gateway.profile_schema_version == profile.profile_schema_version
        && gateway.request_options == profile.request_options
        && gateway.output_limit_field == profile.output_limit_field
        && gateway.runtime_max_output_tokens == profile.runtime_max_output_tokens
        && gateway.max_context_tokens == Some(profile.max_context_tokens)
}

/// Sync saveable fields from an active `ModelProviderConfig` back into a
/// `SavedMainGatewayProfile` (preserving `id` and `name`). Returns `true` if
/// the profile changed.
pub fn sync_main_profile_from_gateway(
    profile: &mut SavedMainGatewayProfile,
    gateway: &ModelProviderConfig,
) -> Result<bool, String> {
    let before = profile.clone();
    profile.wire_protocol = gateway
        .wire_protocol
        .ok_or_else(|| "wire_protocol is required".to_string())?;
    profile.model = validate_model_name(
        gateway
            .model
            .as_deref()
            .ok_or_else(|| "model is required".to_string())?,
    )?;
    profile.base_url = NormalizedBaseUrl::parse(
        gateway
            .base_url
            .as_deref()
            .ok_or_else(|| "base_url is required".to_string())?,
    )?
    .as_str()
    .to_string();
    profile.api_key = gateway.api_key.clone();
    profile.supports_image_input = gateway.supports_image_input;
    profile.reasoning_contract = gateway.reasoning_contract;
    profile.anthropic_prefix_binding = gateway.anthropic_prefix_binding;
    profile.profile_schema_version = gateway.profile_schema_version;
    profile.request_options = gateway.request_options.clone();
    profile.output_limit_field = gateway.output_limit_field;
    profile.runtime_max_output_tokens = gateway.runtime_max_output_tokens;
    profile.max_context_tokens = gateway
        .max_context_tokens
        .ok_or_else(|| "max_context_tokens is required".to_string())?;
    profile.response_format = gateway.response_format;
    Ok(*profile != before)
}

/// Sync saveable fields from an active approval `ModelProviderConfig` back into
/// a `SavedApprovalGatewayProfile` (preserving `id` and `name`). Returns `true`
/// if the profile changed.
pub fn sync_approval_profile_from_gateway(
    profile: &mut SavedApprovalGatewayProfile,
    gateway: &ModelProviderConfig,
) -> Result<bool, String> {
    let before = profile.clone();
    profile.wire_protocol = gateway
        .wire_protocol
        .ok_or_else(|| "wire_protocol is required".to_string())?;
    profile.model = validate_model_name(
        gateway
            .model
            .as_deref()
            .ok_or_else(|| "model is required".to_string())?,
    )?;
    profile.base_url = NormalizedBaseUrl::parse(
        gateway
            .base_url
            .as_deref()
            .ok_or_else(|| "base_url is required".to_string())?,
    )?
    .as_str()
    .to_string();
    profile.api_key = gateway.api_key.clone();
    profile.reasoning_contract = gateway.reasoning_contract;
    profile.anthropic_prefix_binding = gateway.anthropic_prefix_binding;
    profile.profile_schema_version = gateway.profile_schema_version;
    profile.request_options = gateway.request_options.clone();
    profile.output_limit_field = gateway.output_limit_field;
    profile.runtime_max_output_tokens = gateway.runtime_max_output_tokens;
    profile.max_context_tokens = gateway
        .max_context_tokens
        .ok_or_else(|| "max_context_tokens is required".to_string())?;
    Ok(*profile != before)
}

/// Build a full-replacement active `ModelProviderConfig` from a
/// `SavedMainGatewayProfile`, preserving the 5 global execution policy fields
/// from `current`.
pub fn replace_main_gateway_from_profile(
    current: &ModelProviderConfig,
    profile: &SavedMainGatewayProfile,
) -> Result<(ModelProviderConfig, GatewayTransitionResult), String> {
    let mut candidate = ModelProviderConfig {
        wire_protocol: Some(profile.wire_protocol),
        model: Some(validate_model_name(&profile.model)?),
        supports_image_input: profile.supports_image_input,
        base_url: Some(profile.normalized_base_url()?.as_str().to_string()),
        api_key: profile.api_key.clone(),
        reasoning_contract: profile.reasoning_contract,
        anthropic_prefix_binding: profile.anthropic_prefix_binding,
        native_tool_loading: current.native_tool_loading,
        profile_schema_version: profile.profile_schema_version,
        request_options: profile.request_options.clone(),
        output_limit_field: profile.output_limit_field,
        runtime_max_output_tokens: profile.runtime_max_output_tokens,
        max_context_tokens: Some(profile.max_context_tokens),
        connection_revision: current.connection_revision,
        profile_revision: current.profile_revision,
        configuration_revision: current.configuration_revision,
        config_instance: current.config_instance.clone(),
        probe_observation: None,
        response_format: profile.response_format,
        exec_enabled: current.exec_enabled,
        max_same_tool_calls_per_turn: current.max_same_tool_calls_per_turn,
        max_steps_per_turn: current.max_steps_per_turn,
        exec_approval_timeout_secs: current.exec_approval_timeout_secs,
        application_scope_default_uses: current.application_scope_default_uses,
    };
    let transition = transition_gateway(current, &mut candidate)?;
    Ok((candidate, transition))
}

/// Build a full-replacement active approval `ModelProviderConfig` from a
/// `SavedApprovalGatewayProfile`, enforcing fixed `supports_image_input = false`,
/// `response_format = JsonObject`, and `native_tool_loading = false`.
pub fn replace_approval_gateway_from_profile(
    current: &ModelProviderConfig,
    profile: &SavedApprovalGatewayProfile,
) -> Result<(ModelProviderConfig, GatewayTransitionResult), String> {
    let mut candidate = ModelProviderConfig {
        wire_protocol: Some(profile.wire_protocol),
        model: Some(validate_model_name(&profile.model)?),
        supports_image_input: false,
        base_url: Some(profile.normalized_base_url()?.as_str().to_string()),
        api_key: profile.api_key.clone(),
        reasoning_contract: profile.reasoning_contract,
        anthropic_prefix_binding: profile.anthropic_prefix_binding,
        native_tool_loading: false,
        profile_schema_version: profile.profile_schema_version,
        request_options: profile.request_options.clone(),
        output_limit_field: profile.output_limit_field,
        runtime_max_output_tokens: profile.runtime_max_output_tokens,
        max_context_tokens: Some(profile.max_context_tokens),
        connection_revision: current.connection_revision,
        profile_revision: current.profile_revision,
        configuration_revision: current.configuration_revision,
        config_instance: current.config_instance.clone(),
        probe_observation: None,
        response_format: ResponseFormatMode::JsonObject,
        exec_enabled: false,
        max_same_tool_calls_per_turn: current.max_same_tool_calls_per_turn,
        max_steps_per_turn: current.max_steps_per_turn,
        exec_approval_timeout_secs: current.exec_approval_timeout_secs,
        application_scope_default_uses: current.application_scope_default_uses,
    };
    let transition = transition_gateway(current, &mut candidate)?;
    Ok((candidate, transition))
}

/// Reconcile `active_profile_id` bindings on startup after stopped-service
/// file edits. If a binding points to a missing profile, lacks an API key on
/// either side, or diverges from the authoritative active gateway, unbind
/// `active_profile_id` to `None` and advance the profile list revision with
/// `checked_add(1)` without overwriting either side's values.
pub fn reconcile_gateway_profile_bindings(config: &mut GlobalConfig) -> Result<(), DbErr> {
    if let Some(active_id) = config.ai_gateway_profiles.active_profile_id.as_deref() {
        let matches = config
            .ai_gateway_profiles
            .profiles
            .iter()
            .find(|p| p.id == active_id)
            .is_some_and(|profile| main_gateway_matches_profile(&config.ai_gateway, profile));
        if !matches {
            config.ai_gateway_profiles.active_profile_id = None;
            config.ai_gateway_profiles.revision = config
                .ai_gateway_profiles
                .revision
                .checked_add(1)
                .ok_or_else(|| invalid("ai_gateway_profiles.revision"))?;
        }
    }
    if let Some(active_id) = config
        .approval_gateway_profiles
        .active_profile_id
        .as_deref()
    {
        let matches = config
            .approval_gateway_profiles
            .profiles
            .iter()
            .find(|p| p.id == active_id)
            .is_some_and(|profile| {
                approval_gateway_matches_profile(&config.approval_gateway.gateway, profile)
            });
        if !matches {
            config.approval_gateway_profiles.active_profile_id = None;
            config.approval_gateway_profiles.revision = config
                .approval_gateway_profiles
                .revision
                .checked_add(1)
                .ok_or_else(|| invalid("approval_gateway_profiles.revision"))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
