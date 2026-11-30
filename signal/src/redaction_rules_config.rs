//! File-owned platform credential rules for model-bound text.
use crate::config::{ConfigConnection, connection::DatabaseConnection};
use desk_diagnose_core::redaction::CustomRules;
use desk_signal_facade::redaction_rules::{
    RedactionRulesConfig, RedactionRulesWriteError, UpdateRedactionRulesRequest, next_config,
};
use sea_orm::DbErr;
use std::sync::Arc;

pub type WriteError = RedactionRulesWriteError<DbErr>;

pub async fn read<C: ConfigConnection>(db: &C) -> RedactionRulesConfig {
    db.config_read().await.redaction.clone()
}

/// Save a new rule set in `config.toml`. Returns the saved set and its
/// compiled rules; the caller installs them after the file is written.
pub async fn update(
    db: &DatabaseConnection,
    request: &UpdateRedactionRulesRequest,
) -> Result<(RedactionRulesConfig, Arc<CustomRules>), WriteError> {
    db.config_context()
        .update::<_, WriteError, _>(|config| {
            let (next, compiled) = next_config(&config.redaction, request)?;
            let compiled = Arc::new(compiled);
            config.redaction = next.clone();
            config.redaction_compiled = compiled.clone();
            Ok(Some((next, compiled)))
        })
        .await?
        .ok_or(RedactionRulesWriteError::Conflict)
}

/// Install the rules loaded with the configuration; installation only moves
/// forward by revision.
pub fn install_loaded(config: &crate::config::GlobalConfig) {
    desk_diagnose_core::redaction::custom::INSTALLED.install(config.redaction_compiled.clone());
}
