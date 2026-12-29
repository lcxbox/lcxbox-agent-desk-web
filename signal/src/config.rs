//! File-owned OSS settings and the snapshot shared by runtime transactions.

pub mod connection;
mod file_codec;
#[cfg(test)]
pub mod test_support;
#[cfg(test)]
mod tests;

use async_trait::async_trait;
use desk_agent_protocol::{
    ai_agent::{
        automation_policy::AutomationPolicy, goal_budget::GoalBudgetPolicy,
        subagent_policy::SubAgentPolicy, web_research_policy::WebResearchPolicy,
    },
    schedule::policy::ScheduleBudgetPolicy,
};
use desk_diagnose_core::model_context::PlatformContextPolicy;
use desk_signal_facade::{model::model_metrics::MetricsSettings, web_search::SearchConfig};
use sea_orm::DbErr;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, sync::Arc};
use tokio::sync::{OwnedRwLockReadGuard, RwLock};

use crate::{
    approval_model_provider::ApprovalModelConfig, model_provider::ModelProviderConfig,
    speech_gateway::SpeechGatewayConfig, usage_retention::UsageRetentionConfig,
};

pub const SECTION_NAMES: [&str; 27] = [
    "ai_gateway",
    "ai_gateway_profiles",
    "approval_gateway",
    "approval_gateway_profiles",
    "approval_trace",
    "approval_runtime",
    "speech_gateway",
    "web_search",
    "issue_connections",
    "context_management",
    "agent_data_policy",
    "agent_data_settings",
    "agent_user_instructions",
    "agent_bundled_skills",
    "agent_skill_settings",
    "terminal_completion",
    "device_codes",
    "access_code_protection",
    "subagent_policy",
    "automation_policy",
    "web_research_policy",
    "goal_budget_policy",
    "schedule_budget_policy",
    "usage_retention",
    "model_metrics",
    "redaction",
    "oss_config_metadata",
];

/// The `config.toml` section holding the owner-secret encryption key. It is
/// file-only like [`SECTION_NAMES`] but no settings interface reads or writes
/// it.
pub const SECRET_STORE_SECTION: &str = "secret_store";

/// The key that encrypts owner secrets at rest: base64 of 32 bytes, generated
/// on the first start. `Debug` never prints it.
#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SecretStoreConfig {
    pub key: String,
}

impl std::fmt::Debug for SecretStoreConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SecretStoreConfig(..)")
    }
}

impl SecretStoreConfig {
    fn generate() -> Self {
        Self {
            key: desk_agent_data_store::secret_store::SecretKey::generate().to_base64(),
        }
    }

    /// The configured key; `None` when none is configured.
    pub fn secret_key(&self) -> Option<desk_agent_data_store::secret_store::SecretKey> {
        desk_agent_data_store::secret_store::SecretKey::from_base64(&self.key)
    }

    fn validate(&self) -> Result<(), DbErr> {
        if self.key.is_empty() || self.secret_key().is_some() {
            Ok(())
        } else {
            Err(invalid(SECRET_STORE_SECTION))
        }
    }
}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Metadata {
    pub instance: String,
    pub fingerprints: BTreeMap<String, String>,
    pub revisions: BTreeMap<String, String>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SkillSettings {
    pub enable_remote_skill_fetch: bool,
    pub revision: u64,
}

impl Default for SkillSettings {
    fn default() -> Self {
        Self {
            enable_remote_skill_fetch: true,
            revision: 1,
        }
    }
}

#[derive(Clone)]
pub struct GlobalConfig {
    pub access_code_protection:
        desk_signal_facade::access_code_protection::AccessCodeProtectionSettings,
    pub device_codes: desk_signal_facade::device_code::DeviceCodeSettings,
    pub ai_gateway: ModelProviderConfig,
    pub ai_gateway_profiles: crate::gateway_profiles::MainGatewayProfilesConfig,
    pub approval_gateway: ApprovalModelConfig,
    pub approval_gateway_profiles: crate::gateway_profiles::ApprovalGatewayProfilesConfig,
    pub approval_trace: desk_signal_facade::model::approval_trace::ApprovalTraceSettings,
    pub approval_runtime: desk_signal_facade::model::approval_runtime::ApprovalRuntimeSettings,
    pub speech_gateway: SpeechGatewayConfig,
    pub web_search: SearchConfig,
    pub issue_connections: desk_signal_facade::mcp_client::settings::IssueConnectionsConfig,
    pub context_management: PlatformContextPolicy,
    pub agent_data_policy: desk_agent_protocol::ai_agent::user_instructions::AgentDataPolicy,
    pub agent_data_settings: desk_agent_protocol::ai_agent::user_instructions::AgentDataSettings,
    pub agent_user_instructions: desk_agent_protocol::ai_agent::user_instructions::UserInstructions,
    /// Bundled skills disabled for this deployment.
    pub agent_bundled_skills: desk_agent_protocol::ai_agent::skill::BundledSkillSettings,
    pub agent_skill_settings: SkillSettings,
    pub terminal_completion:
        desk_diagnose_core::terminal_completion_policy::TerminalCompletionPolicy,
    pub subagent_policy: SubAgentPolicy,
    pub automation_policy: AutomationPolicy,
    pub web_research_policy: WebResearchPolicy,
    pub goal_budget_policy: GoalBudgetPolicy,
    pub schedule_budget_policy: ScheduleBudgetPolicy,
    pub usage_retention: UsageRetentionConfig,
    pub model_metrics: MetricsSettings,
    /// Platform credential rules for model-bound text.
    pub redaction: desk_signal_facade::redaction_rules::RedactionRulesConfig,
    /// `redaction` compiled once when it is loaded or saved.
    pub redaction_compiled: Arc<desk_diagnose_core::redaction::CustomRules>,
    /// The owner-secret encryption key.
    pub secret_store: SecretStoreConfig,
    pub metadata: Metadata,
}

impl Default for GlobalConfig {
    fn default() -> Self {
        Self {
            device_codes: Default::default(),
            access_code_protection: Default::default(),
            ai_gateway: ModelProviderConfig::default(),
            ai_gateway_profiles: Default::default(),
            approval_gateway: ApprovalModelConfig::default(),
            approval_gateway_profiles: Default::default(),
            approval_trace:
                desk_signal_facade::model::approval_trace::ApprovalTraceSettings::defaults(false),
            approval_runtime: Default::default(),
            speech_gateway: SpeechGatewayConfig::default(),
            web_search: SearchConfig::default(),
            issue_connections: Default::default(),
            context_management: PlatformContextPolicy::default(),
            agent_data_policy:
                desk_agent_protocol::ai_agent::user_instructions::AgentDataPolicy::default(),
            agent_data_settings:
                desk_agent_protocol::ai_agent::user_instructions::AgentDataSettings::default(),
            agent_user_instructions: Default::default(),
            agent_bundled_skills: Default::default(),
            agent_skill_settings: Default::default(),
            terminal_completion: Default::default(),
            subagent_policy: desk_diagnose_core::subagent::policy::initial(),
            automation_policy: AutomationPolicy::default(),
            web_research_policy: WebResearchPolicy::default(),
            goal_budget_policy: desk_diagnose_core::goal_budget::initial(),
            schedule_budget_policy: desk_diagnose_core::schedule::policy::initial(),
            usage_retention: UsageRetentionConfig::default(),
            model_metrics: MetricsSettings::defaults(false),
            redaction: Default::default(),
            redaction_compiled: desk_diagnose_core::redaction::CustomRules::none(),
            secret_store: SecretStoreConfig::default(),
            metadata: Metadata::default(),
        }
    }
}

impl std::fmt::Debug for GlobalConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GlobalConfig").finish_non_exhaustive()
    }
}

impl GlobalConfig {
    pub fn validate(&self) -> Result<(), DbErr> {
        self.access_code_protection
            .policy
            .validate(false)
            .map_err(|_| invalid("access_code_protection"))?;
        self.device_codes
            .validate()
            .map_err(|_| invalid("device_codes"))?;
        self.approval_runtime
            .validate()
            .map_err(|_| invalid("approval_runtime"))?;
        self.approval_trace
            .validate()
            .map_err(|_| invalid("approval_trace"))?;
        file_codec::validate_gateway(
            &self.ai_gateway,
            Some(self.terminal_completion.max_output_tokens),
            false,
        )?;
        self.ai_gateway_profiles.validate()?;
        file_codec::validate_gateway(&self.approval_gateway.gateway, None, true)?;
        if self.approval_gateway.configuration_revision < 1 {
            return Err(invalid("approval_gateway"));
        }
        self.approval_gateway_profiles.validate()?;
        self.speech_gateway
            .validate()
            .map_err(|_| invalid("speech_gateway"))?;
        self.web_search
            .validate()
            .map_err(|_| invalid("web_search"))?;
        self.issue_connections
            .validate()
            .map_err(|_| invalid("issue_connections"))?;
        if self
            .agent_bundled_skills
            .disabled
            .iter()
            .any(|name| !desk_diagnose_core::skills::bundled_names().contains(&name.as_str()))
        {
            return Err(invalid("agent_bundled_skills"));
        }
        self.context_management
            .validate()
            .map_err(|_| invalid("context_management"))?;
        desk_diagnose_core::ai_agent::settings::validate(
            &self.agent_data_policy,
            &self.agent_data_settings,
            &self.agent_user_instructions,
        )
        .map_err(|_| {
            let report = desk_diagnose_core::ai_agent::policy::assess(&self.agent_data_policy);
            let fields = report
                .issues
                .iter()
                .filter(|issue| {
                    issue.level == desk_agent_protocol::ai_agent::policy::PolicyIssueLevel::Error
                })
                .flat_map(|issue| issue.fields.iter().map(String::as_str))
                .collect::<Vec<_>>();
            if fields.is_empty() {
                invalid("agent_data")
            } else {
                invalid(&fields.join(", "))
            }
        })?;
        if let Some(issue) =
            desk_diagnose_core::ai_agent::policy::response_issue(&self.agent_data_policy)
        {
            return Err(DbErr::Custom(format!(
                "invalid OSS configuration field {}: {}",
                issue.fields.join(", "),
                issue.message
            )));
        }

        self.terminal_completion
            .validate()
            .map_err(|_| invalid("terminal_completion"))?;
        desk_diagnose_core::subagent::policy::validate(&self.subagent_policy)
            .map_err(|_| invalid("subagent_policy"))?;
        self.automation_policy
            .validate()
            .map_err(|_| invalid("automation_policy"))?;
        self.web_research_policy
            .validate()
            .map_err(|_| invalid("web_research_policy"))?;
        desk_diagnose_core::goal_budget::validate(&self.goal_budget_policy)
            .map_err(|_| invalid("goal_budget_policy"))?;
        desk_diagnose_core::schedule::policy::validate(&self.schedule_budget_policy)
            .map_err(|_| invalid("schedule_budget_policy"))?;
        self.usage_retention
            .validate()
            .map_err(|_| invalid("usage_retention"))?;
        self.model_metrics
            .validate()
            .map_err(|_| invalid("model_metrics"))?;
        self.secret_store.validate()?;
        Ok(())
    }

    /// Reconcile stopped-service file edits before consumers start.
    pub fn initialize_metadata(&mut self) -> Result<bool, DbErr> {
        self.validate()?;
        let before =
            serde_json::to_vec(&self.metadata).map_err(|_| invalid("oss_config_metadata"))?;
        if self.metadata.instance.is_empty() {
            self.metadata = Metadata {
                instance: uuid::Uuid::new_v4().to_string(),
                ..Metadata::default()
            };
        } else if uuid::Uuid::parse_str(&self.metadata.instance).is_err() {
            return Err(invalid("oss_config_metadata.instance"));
        }
        self.reconcile_fingerprints(true)?;
        crate::gateway_profiles::reconcile_gateway_profile_bindings(self)?;
        self.reconcile_fingerprints(false)?;
        // The first start generates the owner-secret key; the caller saves it
        // with the metadata.
        let key_generated = self.secret_store.key.is_empty();
        if key_generated {
            self.secret_store = SecretStoreConfig::generate();
        }
        // A stopped-service edit of the rules advances their revision.
        if self.redaction_compiled.revision() != self.redaction.revision {
            self.redaction_compiled =
                Arc::new(self.redaction.compile().map_err(|_| invalid("redaction"))?);
        }
        Ok(key_generated
            || before
                != serde_json::to_vec(&self.metadata)
                    .map_err(|_| invalid("oss_config_metadata"))?)
    }

    pub fn reconcile_fingerprints(&mut self, manual_edit: bool) -> Result<(), DbErr> {
        // Preserve the gateway's existing prompt-cache reset rules for file edits.
        let previous_values = file_codec::business_values(self)?;
        let mut clear_main_native_loading = false;
        for (name, gateway) in [
            ("ai_gateway", &mut self.ai_gateway),
            ("approval_gateway", &mut self.approval_gateway.gateway),
        ] {
            let connection_key = format!("{name}.connection");
            let connection_changed =
                self.metadata
                    .fingerprints
                    .get(&connection_key)
                    .is_some_and(|previous| {
                        *previous != fingerprint(previous_values[&connection_key].clone())
                    });
            let history_key = format!("{name}.history_binding");
            let history = serde_json::json!({"model": gateway.model, "options": desk_diagnose_core::prompt_cache::without_cache(&gateway.request_options)});
            let history_changed = !connection_changed
                && self
                    .metadata
                    .fingerprints
                    .get(&history_key)
                    .is_some_and(|previous| *previous != fingerprint(history.clone()));
            if manual_edit {
                if connection_changed {
                    desk_diagnose_core::prompt_cache::reset_connection(
                        &mut gateway.request_options,
                    );
                } else if history_changed {
                    desk_diagnose_core::prompt_cache::reset_history(&mut gateway.request_options);
                }
                if name == "ai_gateway" {
                    let profile_key = "ai_gateway.profile";
                    let profile_changed =
                        self.metadata
                            .fingerprints
                            .get(profile_key)
                            .is_some_and(|previous| {
                                *previous != fingerprint(previous_values[profile_key].clone())
                            });
                    let revision_bumped = self
                        .metadata
                        .revisions
                        .get(&connection_key)
                        .is_some_and(|old| old != &gateway.connection_revision.to_string())
                        || self
                            .metadata
                            .revisions
                            .get(profile_key)
                            .is_some_and(|old| old != &gateway.profile_revision.to_string());
                    clear_main_native_loading =
                        connection_changed || history_changed || profile_changed || revision_bumped;
                }
            }
            self.metadata
                .fingerprints
                .insert(history_key, fingerprint(history));
        }
        if clear_main_native_loading {
            self.ai_gateway.native_tool_loading = false;
        }
        let values = file_codec::business_values(self)?;
        for (key, value) in values {
            let fingerprint = fingerprint(value);
            if manual_edit
                && self
                    .metadata
                    .fingerprints
                    .get(&key)
                    .is_some_and(|old| old != &fingerprint)
            {
                let previous = self
                    .metadata
                    .revisions
                    .get(&key)
                    .cloned()
                    .ok_or_else(|| invalid("oss_config_metadata.revisions"))?;
                file_codec::advance_revision(self, &key, &previous)?;
            }
            let revision = file_codec::revision(self, &key);
            self.metadata.revisions.insert(key.clone(), revision);
            self.metadata.fingerprints.insert(key, fingerprint);
        }
        Ok(())
    }
}

fn fingerprint(mut value: serde_json::Value) -> String {
    canonicalize(&mut value);
    format!(
        "{:x}",
        Sha256::digest(serde_json::to_vec(&value).expect("JSON value serialization"))
    )
}

fn canonicalize(value: &mut serde_json::Value) {
    match value {
        serde_json::Value::Object(map) => {
            map.sort_keys();
            for child in map.values_mut() {
                canonicalize(child);
            }
        }
        serde_json::Value::Array(items) => {
            for child in items {
                canonicalize(child);
            }
        }
        _ => {}
    }
}

pub(crate) fn invalid(field: &str) -> DbErr {
    DbErr::Custom(format!("invalid OSS configuration field: {field}"))
}

#[async_trait]
pub trait ConfigPersistence: Send + Sync {
    /// Save the complete document and publish host settings before returning.
    /// The outer error precedes replacement. The inner result reports the
    /// directory sync of an already replaced document.
    async fn persist(&self, candidate: &GlobalConfig) -> Result<std::io::Result<()>, DbErr>;
}

pub type ConfigRead = Arc<OwnedRwLockReadGuard<GlobalConfig>>;

pub struct ConfigContext {
    state: Arc<RwLock<GlobalConfig>>,
    persistence: Arc<dyn ConfigPersistence>,
}

impl std::fmt::Debug for ConfigContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ConfigContext").finish_non_exhaustive()
    }
}

impl ConfigContext {
    pub fn new(
        initial: GlobalConfig,
        persistence: Arc<dyn ConfigPersistence>,
    ) -> Result<Arc<Self>, DbErr> {
        initial.validate()?;
        if initial.metadata.instance.is_empty() {
            return Err(invalid("oss_config_metadata.instance"));
        }
        crate::agent_data_config::log_warnings(&desk_diagnose_core::ai_agent::policy::warnings(
            &initial.agent_data_policy,
        ));
        Ok(Arc::new(Self {
            state: Arc::new(RwLock::new(initial)),
            persistence,
        }))
    }

    pub async fn read(&self) -> ConfigRead {
        Arc::new(self.state.clone().read_owned().await)
    }

    pub async fn instance(&self) -> String {
        self.state.read().await.metadata.instance.clone()
    }

    pub async fn update<R, E, F>(&self, change: F) -> Result<Option<R>, E>
    where
        E: From<DbErr>,
        F: FnOnce(&mut GlobalConfig) -> Result<Option<R>, E>,
    {
        let mut live = self.state.clone().write_owned().await;
        let mut candidate = live.clone();
        let Some(result) = change(&mut candidate)? else {
            return Ok(None);
        };
        candidate.validate().map_err(E::from)?;
        candidate.reconcile_fingerprints(false).map_err(E::from)?;
        let persistence = self.persistence.clone();
        // Hand off the write guard together with the candidate. A disconnected
        // caller must not strand a newer file behind an older signal snapshot.
        tokio::spawn(async move {
            let durability = persistence.persist(&candidate).await?;
            let rules_changed = candidate.redaction.revision != live.redaction.revision;
            *live = candidate;
            if rules_changed {
                crate::redaction_rules_config::install_loaded(&live);
            }
            durability.map_err(|_| {
                DbErr::Custom(
                    "OSS configuration applied but storage sync failed; refresh settings".into(),
                )
            })
        })
        .await
        .map_err(|_| DbErr::Custom("OSS configuration task failed".into()))??;
        Ok(Some(result))
    }
}

#[async_trait]
pub trait ConfigConnection: sea_orm::ConnectionTrait {
    fn config_context(&self) -> &Arc<ConfigContext>;
    async fn config_read(&self) -> ConfigRead;
}

pub async fn save_metrics(
    context: &ConfigContext,
    mut requested: MetricsSettings,
) -> Result<Option<MetricsSettings>, DbErr> {
    requested.validate().map_err(|_| invalid("model_metrics"))?;
    let expected = requested.revision.clone();
    requested.revision = expected
        .parse::<i64>()
        .map_err(|_| invalid("model_metrics.revision"))?
        .checked_add(1)
        .ok_or_else(|| invalid("model_metrics.revision"))?
        .to_string();
    context
        .update::<_, DbErr, _>(|config| {
            if config.model_metrics.revision != expected {
                return Ok(None);
            }
            config.model_metrics = requested.clone();
            Ok(Some(requested))
        })
        .await
}
