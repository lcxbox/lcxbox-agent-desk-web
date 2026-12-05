//! Automatic follow-up after a background result: the on/off switch and the bound
//! on automatic turns in one chain; not a permission grant. Each dispatched action
//! is still checked and approved on its own.
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

pub const SCHEMA_VERSION: u16 = 1;
/// Automatic turns one chain may spend before follow-ups stop for it.
pub const DEFAULT_MAX_AUTO_TURNS_PER_CHAIN: u32 = 100;
/// One keeps automation meaningful: a completion can fire one reaction.
pub const MIN_MAX_AUTO_TURNS_PER_CHAIN: u32 = 1;
/// A hard ceiling, so a misconfiguration cannot uncork an unbounded run.
pub const MAX_MAX_AUTO_TURNS_PER_CHAIN: u32 = 500;

pub fn valid_max_auto_turns_per_chain(value: u32) -> bool {
    (MIN_MAX_AUTO_TURNS_PER_CHAIN..=MAX_MAX_AUTO_TURNS_PER_CHAIN).contains(&value)
}

fn default_auto_trigger_enabled() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AutomationPolicy {
    pub schema_version: u16,
    pub revision: u64,
    pub max_auto_turns_per_chain: u32,
    /// Whether a finished background result may start an automatic follow-up turn;
    /// off, results are still written to the conversation. A stored policy without
    /// the field reads as on.
    #[serde(default = "default_auto_trigger_enabled")]
    #[schema(required = true)]
    pub auto_trigger_enabled: bool,
}

impl Default for AutomationPolicy {
    fn default() -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            revision: 0,
            max_auto_turns_per_chain: DEFAULT_MAX_AUTO_TURNS_PER_CHAIN,
            auto_trigger_enabled: true,
        }
    }
}

impl AutomationPolicy {
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.schema_version != SCHEMA_VERSION {
            return Err("unsupported automation policy schema");
        }
        if !valid_max_auto_turns_per_chain(self.max_auto_turns_per_chain) {
            return Err("automatic turn limit is out of range");
        }
        Ok(())
    }

    /// The next revision with the requested values; an omitted switch keeps the
    /// stored one.
    pub fn candidate(&self, request: &UpdateAutomationPolicy) -> Result<Self, &'static str> {
        self.validate()?;
        let next = Self {
            schema_version: SCHEMA_VERSION,
            revision: self
                .revision
                .checked_add(1)
                .ok_or("automation policy revision exhausted")?,
            max_auto_turns_per_chain: request.max_auto_turns_per_chain,
            auto_trigger_enabled: request
                .auto_trigger_enabled
                .unwrap_or(self.auto_trigger_enabled),
        };
        next.validate()?;
        Ok(next)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct UpdateAutomationPolicy {
    pub expected_revision: u64,
    pub max_auto_turns_per_chain: u32,
    /// Omitted keeps the stored switch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_trigger_enabled: Option<bool>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn limit(max_auto_turns_per_chain: u32) -> UpdateAutomationPolicy {
        UpdateAutomationPolicy {
            expected_revision: 0,
            max_auto_turns_per_chain,
            auto_trigger_enabled: None,
        }
    }

    #[test]
    fn limit_is_bounded_and_each_update_advances_the_revision() {
        let current = AutomationPolicy::default();
        assert_eq!(current.max_auto_turns_per_chain, 100);
        assert!(current.auto_trigger_enabled);
        assert_eq!(
            serde_json::to_value(&current).unwrap(),
            serde_json::json!({
                "schemaVersion": 1,
                "revision": 0,
                "maxAutoTurnsPerChain": 100,
                "autoTriggerEnabled": true
            })
        );
        let next = current.candidate(&limit(5)).unwrap();
        assert_eq!((next.revision, next.max_auto_turns_per_chain), (1, 5));
        assert!(current.candidate(&limit(0)).is_err());
        assert!(current.candidate(&limit(501)).is_err());
        assert!(current.candidate(&limit(500)).is_ok());
    }

    /// The switch defaults on when absent; an update that omits it keeps the stored
    /// value, and an explicit value replaces it.
    #[test]
    fn auto_trigger_switch_defaults_on_and_an_omitted_update_keeps_it() {
        let stored: AutomationPolicy = serde_json::from_value(serde_json::json!({
            "schemaVersion": 1, "revision": 3, "maxAutoTurnsPerChain": 20
        }))
        .unwrap();
        assert!(stored.auto_trigger_enabled);

        let off = stored
            .candidate(&UpdateAutomationPolicy {
                auto_trigger_enabled: Some(false),
                ..limit(20)
            })
            .unwrap();
        assert!(!off.auto_trigger_enabled);

        let old_client: UpdateAutomationPolicy = serde_json::from_value(serde_json::json!({
            "expectedRevision": 4, "maxAutoTurnsPerChain": 9
        }))
        .unwrap();
        assert_eq!(old_client.auto_trigger_enabled, None);
        let kept = off.candidate(&old_client).unwrap();
        assert!(!kept.auto_trigger_enabled);
        assert_eq!(kept.max_auto_turns_per_chain, 9);

        let on = kept
            .candidate(&UpdateAutomationPolicy {
                auto_trigger_enabled: Some(true),
                ..limit(9)
            })
            .unwrap();
        assert!(on.auto_trigger_enabled);
    }
}
