//! File-owned speech gateway configuration for the OSS signal server.
//!
//! Keeps ASR/TTS credentials and protocol settings isolated from `ai_gateway`
//! (which enforces `deny_unknown_fields`). Mirrors the three-face secret
//! boundary used by `model_provider` and `approval_model_provider`.

use crate::config::ConfigConnection;
use crate::error::DeskSignalError;
use crate::gateway_profiles::{NormalizedBaseUrl, parse_canonical_i64, validate_api_key_value};
use desk_agent_protocol::speech::SpeechWireProtocol;
use desk_utils::error::DeskErrorCode;
use sea_orm::DbErr;
use serde::{Deserialize, Serialize};
use std::fmt;
use utoipa::ToSchema;

pub const SPEECH_TIMEOUT_MIN_MS: u32 = 1_000;
pub const SPEECH_TIMEOUT_MAX_MS: u32 = 120_000;
pub const SPEECH_TIMEOUT_DEFAULT_MS: u32 = 30_000;
const MAX_VOICE_BYTES: usize = 128;

/// Loaded speech gateway configuration. `Debug` redacts `api_key`.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SpeechGatewayConfig {
    pub enabled: bool,
    pub asr_enabled: bool,
    pub tts_enabled: bool,
    pub speech_wire_protocol: Option<SpeechWireProtocol>,
    pub base_url: Option<String>,
    pub api_key: Option<String>,
    pub voice: Option<String>,
    pub request_timeout_ms: u32,
    pub connection_revision: i64,
    pub configuration_revision: i64,
}

impl Default for SpeechGatewayConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            asr_enabled: false,
            tts_enabled: false,
            speech_wire_protocol: None,
            base_url: None,
            api_key: None,
            voice: None,
            request_timeout_ms: SPEECH_TIMEOUT_DEFAULT_MS,
            connection_revision: 1,
            configuration_revision: 1,
        }
    }
}

impl fmt::Debug for SpeechGatewayConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SpeechGatewayConfig")
            .field("enabled", &self.enabled)
            .field("asr_enabled", &self.asr_enabled)
            .field("tts_enabled", &self.tts_enabled)
            .field("speech_wire_protocol", &self.speech_wire_protocol)
            .field("base_url", &self.base_url)
            .field("api_key", &self.api_key.as_ref().map(|_| "[REDACTED]"))
            .field("voice", &self.voice)
            .field("request_timeout_ms", &self.request_timeout_ms)
            .field("connection_revision", &self.connection_revision)
            .field("configuration_revision", &self.configuration_revision)
            .finish()
    }
}

/// Public DTO returned to clients. Never contains `api_key`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct SpeechGatewayPublic {
    pub enabled: bool,
    pub asr_enabled: bool,
    pub tts_enabled: bool,
    #[schema(value_type = Option<String>)]
    pub speech_wire_protocol: Option<SpeechWireProtocol>,
    pub base_url: Option<String>,
    pub api_key_set: bool,
    pub voice: Option<String>,
    pub request_timeout_ms: u32,
    #[schema(value_type = String)]
    pub connection_revision: String,
    #[schema(value_type = String)]
    pub configuration_revision: String,
    pub asr_available: bool,
    pub tts_available: bool,
    pub unavailable_reason: Option<String>,
}

/// Write DTO for updating speech gateway configuration with CAS revisions.
#[derive(Clone, Default, Deserialize, ToSchema)]
pub struct SpeechGatewayUpdate {
    #[schema(value_type = String)]
    pub expected_connection_revision: String,
    #[schema(value_type = String)]
    pub expected_configuration_revision: String,
    pub enabled: Option<bool>,
    pub asr_enabled: Option<bool>,
    pub tts_enabled: Option<bool>,
    #[schema(value_type = Option<String>)]
    pub speech_wire_protocol: Option<SpeechWireProtocol>,
    pub base_url: Option<String>,
    /// Write-only: absent keeps current key, empty clears it, non-empty replaces it.
    pub api_key: Option<String>,
    /// Absent keeps current voice, empty clears it, non-empty replaces it.
    pub voice: Option<String>,
    pub request_timeout_ms: Option<u32>,
}

impl fmt::Debug for SpeechGatewayUpdate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SpeechGatewayUpdate")
            .field(
                "expected_connection_revision",
                &self.expected_connection_revision,
            )
            .field(
                "expected_configuration_revision",
                &self.expected_configuration_revision,
            )
            .field("enabled", &self.enabled)
            .field("asr_enabled", &self.asr_enabled)
            .field("tts_enabled", &self.tts_enabled)
            .field("speech_wire_protocol", &self.speech_wire_protocol)
            .field("base_url", &self.base_url)
            .field("api_key", &self.api_key.as_ref().map(|_| "[REDACTED]"))
            .field("voice", &self.voice)
            .field("request_timeout_ms", &self.request_timeout_ms)
            .finish()
    }
}

impl SpeechGatewayConfig {
    #[must_use]
    pub fn api_key_set(&self) -> bool {
        self.api_key
            .as_deref()
            .is_some_and(|key| !key.trim().is_empty())
    }

    pub fn validate(&self) -> Result<(), String> {
        if self.connection_revision < 1 {
            return Err("connection_revision must be >= 1".into());
        }
        if self.configuration_revision < 1 {
            return Err("configuration_revision must be >= 1".into());
        }
        if !(SPEECH_TIMEOUT_MIN_MS..=SPEECH_TIMEOUT_MAX_MS).contains(&self.request_timeout_ms) {
            return Err("request_timeout_ms out of range".into());
        }
        if let Some(url) = self.base_url.as_deref()
            && !url.trim().is_empty()
        {
            NormalizedBaseUrl::parse(url)?;
        }
        if let Some(key) = self.api_key.as_deref() {
            validate_api_key_value(key)?;
            if key.trim().is_empty() {
                return Err("api_key must not be blank".into());
            }
        }
        if let Some(voice) = self.voice.as_deref() {
            validate_voice(voice)?;
        }
        Ok(())
    }

    #[must_use]
    pub fn unavailable_reason(&self) -> Option<&'static str> {
        if !self.enabled {
            return Some("disabled");
        }
        if self.speech_wire_protocol.is_none() {
            return Some("protocol_not_configured");
        }
        if self
            .base_url
            .as_deref()
            .is_none_or(|url| url.trim().is_empty())
        {
            return Some("base_url_not_configured");
        }
        if !self.api_key_set() {
            return Some("api_key_not_configured");
        }
        None
    }

    #[must_use]
    pub fn public_view(&self) -> SpeechGatewayPublic {
        let base_reason = self.unavailable_reason();
        let asr_available = base_reason.is_none() && self.asr_enabled;
        let tts_available = base_reason.is_none() && self.tts_enabled;
        let unavailable_reason = base_reason
            .or_else(|| (!self.asr_enabled && !self.tts_enabled).then_some("no_capability_enabled"))
            .map(str::to_string);
        SpeechGatewayPublic {
            enabled: self.enabled,
            asr_enabled: self.asr_enabled,
            tts_enabled: self.tts_enabled,
            speech_wire_protocol: self.speech_wire_protocol,
            base_url: self.base_url.clone(),
            api_key_set: self.api_key_set(),
            voice: self.voice.clone(),
            request_timeout_ms: self.request_timeout_ms,
            connection_revision: self.connection_revision.to_string(),
            configuration_revision: self.configuration_revision.to_string(),
            asr_available,
            tts_available,
            unavailable_reason,
        }
    }

    pub fn apply_update(&mut self, update: SpeechGatewayUpdate) -> Result<(), DeskSignalError> {
        let expected_conn = parse_canonical_i64(&update.expected_connection_revision)
            .map_err(|e| DeskSignalError::new_custom_error(DeskErrorCode::INVALID_PARAMS, &e))?;
        let expected_cfg = parse_canonical_i64(&update.expected_configuration_revision)
            .map_err(|e| DeskSignalError::new_custom_error(DeskErrorCode::INVALID_PARAMS, &e))?;
        if (self.connection_revision, self.configuration_revision) != (expected_conn, expected_cfg)
        {
            return Err(DeskSignalError::new_custom_error(
                DeskErrorCode::PRECONDITION_FAILED,
                "speech gateway revision conflict",
            ));
        }

        let mut candidate = self.clone();
        if let Some(enabled) = update.enabled {
            candidate.enabled = enabled;
        }
        if let Some(asr_enabled) = update.asr_enabled {
            candidate.asr_enabled = asr_enabled;
        }
        if let Some(tts_enabled) = update.tts_enabled {
            candidate.tts_enabled = tts_enabled;
        }
        if let Some(protocol) = update.speech_wire_protocol {
            candidate.speech_wire_protocol = Some(protocol);
        }
        if let Some(raw_url) = update.base_url {
            candidate.base_url = if raw_url.trim().is_empty() {
                None
            } else {
                Some(
                    NormalizedBaseUrl::parse(&raw_url)
                        .map_err(|e| {
                            DeskSignalError::new_custom_error(DeskErrorCode::INVALID_PARAMS, &e)
                        })?
                        .as_str()
                        .to_string(),
                )
            };
        }
        if let Some(raw_key) = update.api_key {
            candidate.api_key = if raw_key.is_empty() {
                None
            } else if raw_key.trim().is_empty() {
                return Err(DeskSignalError::new_custom_error(
                    DeskErrorCode::INVALID_PARAMS,
                    "api_key must not be blank",
                ));
            } else {
                Some(validate_api_key_value(&raw_key).map_err(|e| {
                    DeskSignalError::new_custom_error(DeskErrorCode::INVALID_PARAMS, &e)
                })?)
            };
        }
        if let Some(raw_voice) = update.voice {
            candidate.voice = if raw_voice.trim().is_empty() {
                None
            } else {
                validate_voice(&raw_voice).map_err(|e| {
                    DeskSignalError::new_custom_error(DeskErrorCode::INVALID_PARAMS, &e)
                })?;
                Some(raw_voice.trim().to_string())
            };
        }
        if let Some(timeout_ms) = update.request_timeout_ms {
            candidate.request_timeout_ms = timeout_ms;
        }
        candidate
            .validate()
            .map_err(|e| DeskSignalError::new_custom_error(DeskErrorCode::INVALID_PARAMS, &e))?;

        let connection_changed = candidate.speech_wire_protocol != self.speech_wire_protocol
            || candidate.base_url != self.base_url
            || candidate.api_key != self.api_key;
        let configuration_changed = connection_changed
            || candidate.enabled != self.enabled
            || candidate.asr_enabled != self.asr_enabled
            || candidate.tts_enabled != self.tts_enabled
            || candidate.voice != self.voice
            || candidate.request_timeout_ms != self.request_timeout_ms;

        if connection_changed {
            candidate.connection_revision =
                self.connection_revision.checked_add(1).ok_or_else(|| {
                    DeskSignalError::new_custom_error(
                        DeskErrorCode::INVALID_PARAMS,
                        "speech connection_revision overflow",
                    )
                })?;
        }
        if configuration_changed {
            candidate.configuration_revision =
                self.configuration_revision.checked_add(1).ok_or_else(|| {
                    DeskSignalError::new_custom_error(
                        DeskErrorCode::INVALID_PARAMS,
                        "speech configuration_revision overflow",
                    )
                })?;
        }
        *self = candidate;
        Ok(())
    }
}

fn validate_voice(voice: &str) -> Result<(), String> {
    if voice.len() > MAX_VOICE_BYTES {
        return Err("voice exceeds maximum length".into());
    }
    if voice.chars().any(char::is_control) {
        return Err("voice must not contain control characters".into());
    }
    Ok(())
}

pub async fn load<C: ConfigConnection>(db: &C) -> Result<SpeechGatewayConfig, DbErr> {
    Ok(db.config_read().await.speech_gateway.clone())
}

pub async fn save_update<C: ConfigConnection>(
    db: &C,
    update: SpeechGatewayUpdate,
) -> Result<SpeechGatewayConfig, DeskSignalError> {
    db.config_context()
        .update::<_, DeskSignalError, _>(|config| {
            config.speech_gateway.apply_update(update)?;
            Ok(Some(config.speech_gateway.clone()))
        })
        .await?
        .ok_or_else(|| {
            DeskSignalError::new_custom_error(
                DeskErrorCode::PRECONDITION_FAILED,
                "speech gateway update was not applied",
            )
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::test_support;

    fn sample_update(conn_rev: i64, cfg_rev: i64) -> SpeechGatewayUpdate {
        SpeechGatewayUpdate {
            expected_connection_revision: conn_rev.to_string(),
            expected_configuration_revision: cfg_rev.to_string(),
            enabled: Some(true),
            asr_enabled: Some(true),
            tts_enabled: Some(false),
            speech_wire_protocol: Some(SpeechWireProtocol::DeepseekSpeechV1),
            base_url: Some("https://api.example.com/v1/".into()),
            api_key: Some("synthetic-speech-secret".into()),
            voice: Some("default-voice".into()),
            request_timeout_ms: Some(15_000),
        }
    }

    #[test]
    fn redacts_api_key_in_debug_and_public_view_and_enforces_validation() {
        let mut cfg = SpeechGatewayConfig::default();
        assert!(!cfg.public_view().asr_available);
        assert_eq!(
            cfg.public_view().unavailable_reason.as_deref(),
            Some("disabled")
        );
        let update = sample_update(1, 1);
        assert!(!format!("{update:?}").contains("synthetic-speech-secret"));
        cfg.apply_update(update).unwrap();
        assert_eq!(cfg.connection_revision, 2);
        assert_eq!(cfg.configuration_revision, 2);
        assert_eq!(cfg.base_url.as_deref(), Some("https://api.example.com/v1"));
        assert!(!format!("{cfg:?}").contains("synthetic-speech-secret"));

        // Idempotent update (trailing slash difference only) does not bump revisions.
        cfg.apply_update(SpeechGatewayUpdate {
            expected_connection_revision: "2".into(),
            expected_configuration_revision: "2".into(),
            base_url: Some("https://api.example.com/v1/".into()),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(cfg.connection_revision, 2);
        assert_eq!(cfg.configuration_revision, 2);
        let public = cfg.public_view();
        assert!(public.api_key_set);
        assert!(public.asr_available);
        assert!(!public.tts_available);
        assert!(
            !serde_json::to_string(&public)
                .unwrap()
                .contains("synthetic-speech-secret")
        );

        // Non-connection change bumps only configuration_revision.
        cfg.apply_update(SpeechGatewayUpdate {
            expected_connection_revision: "2".into(),
            expected_configuration_revision: "2".into(),
            tts_enabled: Some(true),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(cfg.connection_revision, 2);
        assert_eq!(cfg.configuration_revision, 3);
        assert!(cfg.public_view().tts_available);

        // Stale revision fails with PRECONDITION_FAILED.
        let err = cfg
            .apply_update(SpeechGatewayUpdate {
                expected_connection_revision: "2".into(),
                expected_configuration_revision: "2".into(),
                enabled: Some(false),
                ..Default::default()
            })
            .unwrap_err();
        assert!(err.to_string().contains("revision conflict"));

        // Empty api_key clears it, leaving capability unavailable.
        cfg.apply_update(SpeechGatewayUpdate {
            expected_connection_revision: "2".into(),
            expected_configuration_revision: "3".into(),
            api_key: Some(String::new()),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(cfg.connection_revision, 3);
        assert_eq!(cfg.configuration_revision, 4);
        assert!(!cfg.public_view().api_key_set);
        assert_eq!(
            cfg.public_view().unavailable_reason.as_deref(),
            Some("api_key_not_configured")
        );

        // Out-of-range timeout and control chars in voice are rejected.
        assert!(
            SpeechGatewayConfig {
                request_timeout_ms: SPEECH_TIMEOUT_MIN_MS - 1,
                ..Default::default()
            }
            .validate()
            .is_err()
        );
        assert!(
            SpeechGatewayConfig {
                voice: Some("bad\nvoice".into()),
                ..Default::default()
            }
            .validate()
            .is_err()
        );
        assert!(
            toml::from_str::<SpeechGatewayConfig>("unknown_key = true").is_err(),
            "deny_unknown_fields must reject unknown keys"
        );
        // Blank or empty api_key values are rejected by validate()/apply_update().
        assert!(
            SpeechGatewayConfig {
                api_key: Some(String::new()),
                ..Default::default()
            }
            .validate()
            .is_err()
        );
        assert!(
            SpeechGatewayConfig {
                api_key: Some("   ".into()),
                ..Default::default()
            }
            .validate()
            .is_err()
        );
        let mut blank_update = SpeechGatewayConfig::default();
        assert!(
            blank_update
                .apply_update(SpeechGatewayUpdate {
                    expected_connection_revision: "1".into(),
                    expected_configuration_revision: "1".into(),
                    api_key: Some("   ".into()),
                    ..Default::default()
                })
                .is_err()
        );
        // Verify unavailable_reason branches.
        let mut reason_cfg = SpeechGatewayConfig {
            enabled: true,
            ..Default::default()
        };
        assert_eq!(
            reason_cfg.public_view().unavailable_reason.as_deref(),
            Some("protocol_not_configured")
        );
        reason_cfg.speech_wire_protocol = Some(SpeechWireProtocol::DeepseekSpeechV1);
        assert_eq!(
            reason_cfg.public_view().unavailable_reason.as_deref(),
            Some("base_url_not_configured")
        );
        reason_cfg.base_url = Some("https://api.example.com/v1".into());
        reason_cfg.api_key = Some("synthetic-speech-secret".into());
        assert_eq!(
            reason_cfg.public_view().unavailable_reason.as_deref(),
            Some("no_capability_enabled")
        );

        let mut openai_cfg = SpeechGatewayConfig::default();
        openai_cfg
            .apply_update(SpeechGatewayUpdate {
                expected_connection_revision: "1".into(),
                expected_configuration_revision: "1".into(),
                enabled: Some(true),
                asr_enabled: Some(true),
                tts_enabled: Some(true),
                speech_wire_protocol: Some(SpeechWireProtocol::OpenaiCompatibleV1),
                base_url: Some("https://api.example.com/v1".into()),
                api_key: Some("synthetic-openai-key".into()),
                voice: Some("nova".into()),
                request_timeout_ms: Some(10_000),
            })
            .unwrap();
        let openai_pub = openai_cfg.public_view();
        assert_eq!(
            openai_pub.speech_wire_protocol,
            Some(SpeechWireProtocol::OpenaiCompatibleV1)
        );
        assert!(openai_pub.asr_available);
        assert!(openai_pub.tts_available);
        assert!(openai_pub.unavailable_reason.is_none());
    }

    #[tokio::test]
    async fn speech_gateway_persists_across_sqlite_rebuild() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("runtime.sqlite");
        let url = format!("sqlite://{}?mode=rwc", path.display());
        let db = test_support::Database::connect(url.clone()).await.unwrap();
        let saved = save_update(&db, sample_update(1, 1)).await.unwrap();
        assert_eq!(saved.voice.as_deref(), Some("default-voice"));
        assert!(saved.api_key_set());
        db.close().await.unwrap();
        std::fs::remove_file(&path).unwrap();

        let rebuilt = test_support::Database::connect(url).await.unwrap();
        let loaded = load(&rebuilt).await.unwrap();
        assert_eq!(loaded, saved);
        assert!(!format!("{loaded:?}").contains("synthetic-speech-secret"));
    }
}
