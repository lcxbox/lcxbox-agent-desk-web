//! File-owned OSS automatic follow-up policy: the on/off switch and the bound on
//! automatic turns per chain.
use crate::config::{ConfigConnection, connection::DatabaseConnection};
use desk_agent_protocol::ai_agent::automation_policy::{AutomationPolicy, UpdateAutomationPolicy};

#[derive(Debug)]
pub enum WriteError {
    Conflict,
    Invalid,
    Db(sea_orm::DbErr),
}
impl From<sea_orm::DbErr> for WriteError {
    fn from(error: sea_orm::DbErr) -> Self {
        Self::Db(error)
    }
}

pub async fn read<C: ConfigConnection>(db: &C) -> AutomationPolicy {
    db.config_read().await.automation_policy.clone()
}

/// Whether a finished background result may start an automatic follow-up turn.
pub async fn auto_trigger_enabled<C: ConfigConnection>(db: &C) -> bool {
    db.config_read()
        .await
        .automation_policy
        .auto_trigger_enabled
}

/// The automatic turns one chain may spend.
pub async fn max_auto_turns_per_chain<C: ConfigConnection>(db: &C) -> u32 {
    db.config_read()
        .await
        .automation_policy
        .max_auto_turns_per_chain
}

pub async fn update(
    db: &DatabaseConnection,
    request: &UpdateAutomationPolicy,
) -> Result<AutomationPolicy, WriteError> {
    db.config_context()
        .update(|config| {
            if config.automation_policy.revision != request.expected_revision {
                return Err(WriteError::Conflict);
            }
            let next = config
                .automation_policy
                .candidate(request)
                .map_err(|_| WriteError::Invalid)?;
            config.automation_policy = next.clone();
            Ok(Some(next))
        })
        .await?
        .ok_or(WriteError::Conflict)
}

/// Switch automatic follow-up through the real file-owned update path.
#[cfg(test)]
pub(crate) async fn set_auto_trigger_for_test(db: &DatabaseConnection, enabled: bool) {
    let current = read(db).await;
    update(
        db,
        &UpdateAutomationPolicy {
            expected_revision: current.revision,
            max_auto_turns_per_chain: current.max_auto_turns_per_chain,
            auto_trigger_enabled: Some(enabled),
        },
    )
    .await
    .unwrap();
}
