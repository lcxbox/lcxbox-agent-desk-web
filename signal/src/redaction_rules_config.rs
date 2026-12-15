//! File-owned platform credential rules for model-bound text.
use crate::config::{ConfigConnection, connection::DatabaseConnection};
use desk_signal_facade::redaction_rules::{
    RedactionRulesConfig, RedactionRulesWriteError, UpdateRedactionRulesRequest, next_config,
};
use sea_orm::DbErr;
use std::sync::Arc;

pub type WriteError = RedactionRulesWriteError<DbErr>;

pub async fn read<C: ConfigConnection>(db: &C) -> RedactionRulesConfig {
    db.config_read().await.redaction.clone()
}

/// Save and install rules as part of the shared configuration commit.
pub async fn update(
    db: &DatabaseConnection,
    request: &UpdateRedactionRulesRequest,
) -> Result<RedactionRulesConfig, WriteError> {
    db.config_context()
        .update::<_, WriteError, _>(|config| {
            let (next, compiled) = next_config(&config.redaction, request)?;
            config.redaction = next.clone();
            config.redaction_compiled = Arc::new(compiled);
            Ok(Some(next))
        })
        .await?
        .ok_or(RedactionRulesWriteError::Conflict)
}

/// Install the rules loaded with the configuration; installation only moves
/// forward by revision.
pub fn install_loaded(config: &crate::config::GlobalConfig) {
    desk_diagnose_core::redaction::custom::INSTALLED.install(config.redaction_compiled.clone());
}
