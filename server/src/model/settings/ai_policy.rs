//! Edge-local AI execution policy.
//!
//! AI model provider configuration (credentials, base URL, model name, output
//! format) lives on the **central signaling brain**, not on this host. The edge
//! keeps only [`AiExecutionPolicy`]: the local command switch and the limits on
//! the commands it lets through. It is a top-level field of
//! [`crate::model::settings::Settings`] and carries no secret, so there is no
//! redaction boundary to maintain here (unlike the credentials it replaced).
//!
//! The switch is a local veto: while it is off, the device refuses every AI
//! command whatever a central authorization grants.

use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

/// Default ceiling on commands running at once on this device. Low on purpose:
/// AI-driven execution is interactive and approved one command at a time, so
/// several at once is already unusual, and the ceiling exists to bound a caller
/// that ignores that rather than to size normal work.
pub const DEFAULT_MAX_CONCURRENT_EXECUTIONS: u32 = 16;

/// Bounds accepted from the settings UI. At least one, or the device could never
/// run anything and the setting would become an obscure way to disable execution
/// entirely — refusing execution is what the command switch is for. The upper
/// bound is a sanity rail, not a capability claim: the point of the ceiling is to
/// stay well under what the machine can take.
pub const MIN_MAX_CONCURRENT_EXECUTIONS: u32 = 1;
pub const MAX_MAX_CONCURRENT_EXECUTIONS: u32 = 128;

/// Default and accepted range of how many background tasks (resident
/// processes an AI conversation starts and later stops) may run at once on
/// this device. Counted apart from the foreground ceiling: that one bounds
/// short bursts of commands, this one the long-lived processes holding ports
/// and memory.
pub const DEFAULT_MAX_BACKGROUND_EXECUTIONS: u32 = 8;
pub const MIN_MAX_BACKGROUND_EXECUTIONS: u32 = 1;
pub const MAX_MAX_BACKGROUND_EXECUTIONS: u32 = 64;

/// Default and accepted range for one AI command's total wall time. Eight
/// seconds only controls when an agent stops waiting in the foreground; this
/// separate ceiling bounds the worker process after it becomes a background
/// task. The two-hour maximum matches the protocol's absolute fail-safe.
pub const DEFAULT_MAX_COMMAND_RUNTIME_SECONDS: u32 = 30 * 60;
pub const MIN_MAX_COMMAND_RUNTIME_SECONDS: u32 = 10;
pub const MAX_MAX_COMMAND_RUNTIME_SECONDS: u32 =
    desk_agent_protocol::exec_policy::PRODUCT_MAX_BACKGROUND_MS / 1_000;

/// Windows command sandbox: how long an unused Low label stays on a write root
/// after its last sandboxed command before it is revoked, in minutes (plan
/// 6.5.3, decision 16). Out-of-range values are clamped.
pub const DEFAULT_WINDOWS_SANDBOX_LABEL_IDLE_MINUTES: u32 = 30;
pub const MIN_WINDOWS_SANDBOX_LABEL_IDLE_MINUTES: u32 = 5;
pub const MAX_WINDOWS_SANDBOX_LABEL_IDLE_MINUTES: u32 = 1440;

/// Persisted edge-local AI execution policy.
///
/// Holds no model credentials (those live on the central brain); the fields are
/// the local command switch and how much may run at once.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default)]
pub struct AiExecutionPolicy {
    /// Whether AI commands may run on this device. Off by default: the AI only
    /// proposes commands. While on, every command still needs the approval its
    /// conversation requires, and a conversation the owner set to run without
    /// review may run eligible commands unattended. A central authorization
    /// never overrides this switch.
    pub exec_enabled: bool,
    /// How many commands may run concurrently on this device, across every
    /// caller.
    ///
    /// Enforced by the host itself rather than trusted to the caller. A central
    /// manager also schedules against its own quota, but that binds only work the
    /// manager dispatched — a control end reaching this device through an
    /// open-source signal server bypasses it entirely, so the device keeps its own
    /// ceiling.
    pub max_concurrent_executions: u32,
    /// How many background tasks may run concurrently on this device, across
    /// every caller and independent of `max_concurrent_executions`.
    pub max_background_executions: u32,
    /// Total wall-time ceiling for each AI-started command, in seconds.
    pub max_command_runtime_seconds: u32,
    /// Whether one-shot PTY execution is allowed on this device. This is a
    /// machine-wide local ceiling, independent of which signaling service the
    /// host connects to. Defaults on; the command switch and exact approval
    /// gates still apply.
    pub exec_pty_enabled: bool,
    /// Whether an otherwise-supported PTY may launch a bounded sudo/doas
    /// wrapper. Defaults off and is forced off whenever `exec_pty_enabled` is
    /// disabled. Runtime support is reported separately and cannot be widened
    /// by this preference.
    pub interactive_elevation_enabled: bool,
    /// Windows only: minutes an unused sandbox label may stay on a directory
    /// before the worker revokes it. Read but unused on other platforms.
    pub windows_sandbox_label_idle_minutes: u32,
    /// Whether an upstream connection over plaintext `ws://` to a private
    /// address (an IPv4 private range or an IPv6 ULA) may receive the owner's
    /// secret values for approved commands. Off by default: another machine on
    /// the same network could read them. Encrypted and loopback connections
    /// receive them regardless; plaintext to any other address never does.
    pub allow_secrets_over_lan_plain_ws: bool,
}

impl Default for AiExecutionPolicy {
    fn default() -> Self {
        Self {
            exec_enabled: false,
            max_concurrent_executions: DEFAULT_MAX_CONCURRENT_EXECUTIONS,
            max_background_executions: DEFAULT_MAX_BACKGROUND_EXECUTIONS,
            max_command_runtime_seconds: DEFAULT_MAX_COMMAND_RUNTIME_SECONDS,
            exec_pty_enabled: true,
            interactive_elevation_enabled: false,
            windows_sandbox_label_idle_minutes: DEFAULT_WINDOWS_SANDBOX_LABEL_IDLE_MINUTES,
            allow_secrets_over_lan_plain_ws: false,
        }
    }
}

impl AiExecutionPolicy {
    /// Project the public view returned by the query endpoint.
    pub fn public_view(
        &self,
        exec_pty_supported: bool,
        interactive_elevation_supported: bool,
    ) -> AiExecutionPolicyPublic {
        AiExecutionPolicyPublic {
            exec_enabled: self.exec_enabled,
            max_concurrent_executions: self.max_concurrent_executions(),
            max_background_executions: self.max_background_executions(),
            max_command_runtime_seconds: self.max_command_runtime_seconds(),
            exec_pty_enabled: self.exec_pty_enabled,
            interactive_elevation_enabled: self.interactive_elevation_enabled,
            windows_sandbox_label_idle_minutes: self.windows_sandbox_label_idle_minutes(),
            allow_secrets_over_lan_plain_ws: self.allow_secrets_over_lan_plain_ws,
            exec_pty_supported,
            interactive_elevation_supported,
            windows_sandbox_label_idle_supported: cfg!(windows),
        }
    }

    /// Apply an update in place. Each `None` field leaves the stored value
    /// unchanged.
    pub fn apply_update(&mut self, update: AiExecutionPolicyUpdate) {
        if let Some(exec_enabled) = update.exec_enabled {
            self.exec_enabled = exec_enabled;
        }
        // Clamped rather than rejected: this is a safety rail, and a caller that
        // asks for more than the rail allows still gets a working device at the
        // highest permitted value instead of a failed save.
        if let Some(max) = update.max_concurrent_executions {
            self.max_concurrent_executions =
                max.clamp(MIN_MAX_CONCURRENT_EXECUTIONS, MAX_MAX_CONCURRENT_EXECUTIONS);
        }
        if let Some(max) = update.max_background_executions {
            self.max_background_executions =
                max.clamp(MIN_MAX_BACKGROUND_EXECUTIONS, MAX_MAX_BACKGROUND_EXECUTIONS);
        }
        if let Some(seconds) = update.max_command_runtime_seconds {
            self.max_command_runtime_seconds = seconds.clamp(
                MIN_MAX_COMMAND_RUNTIME_SECONDS,
                MAX_MAX_COMMAND_RUNTIME_SECONDS,
            );
        }
        if let Some(enabled) = update.exec_pty_enabled {
            self.exec_pty_enabled = enabled;
            if !enabled {
                self.interactive_elevation_enabled = false;
            }
        }
        if let Some(enabled) = update.interactive_elevation_enabled {
            self.interactive_elevation_enabled = self.exec_pty_enabled && enabled;
        }
        if let Some(minutes) = update.windows_sandbox_label_idle_minutes {
            self.windows_sandbox_label_idle_minutes = minutes.clamp(
                MIN_WINDOWS_SANDBOX_LABEL_IDLE_MINUTES,
                MAX_WINDOWS_SANDBOX_LABEL_IDLE_MINUTES,
            );
        }
        if let Some(allow) = update.allow_secrets_over_lan_plain_ws {
            self.allow_secrets_over_lan_plain_ws = allow;
        }
    }

    /// The concurrent command ceiling, clamped: a hand-edited `config.toml`
    /// value never passes through [`Self::apply_update`].
    pub fn max_concurrent_executions(&self) -> u32 {
        self.max_concurrent_executions
            .clamp(MIN_MAX_CONCURRENT_EXECUTIONS, MAX_MAX_CONCURRENT_EXECUTIONS)
    }

    /// The background task ceiling, clamped: a hand-edited `config.toml`
    /// value never passes through [`Self::apply_update`].
    pub fn max_background_executions(&self) -> u32 {
        self.max_background_executions
            .clamp(MIN_MAX_BACKGROUND_EXECUTIONS, MAX_MAX_BACKGROUND_EXECUTIONS)
    }

    /// The command runtime ceiling in seconds, clamped: a hand-edited
    /// `config.toml` value never passes through [`Self::apply_update`].
    pub fn max_command_runtime_seconds(&self) -> u32 {
        self.max_command_runtime_seconds.clamp(
            MIN_MAX_COMMAND_RUNTIME_SECONDS,
            MAX_MAX_COMMAND_RUNTIME_SECONDS,
        )
    }

    /// The label idle time, clamped: a hand-edited `config.toml` value never
    /// passes through [`Self::apply_update`].
    pub fn windows_sandbox_label_idle_minutes(&self) -> u32 {
        self.windows_sandbox_label_idle_minutes.clamp(
            MIN_WINDOWS_SANDBOX_LABEL_IDLE_MINUTES,
            MAX_WINDOWS_SANDBOX_LABEL_IDLE_MINUTES,
        )
    }
}

/// Public view returned by `GET /api/desk/settings/ai-policy`. Carries no
/// secret (the policy never held one).
#[derive(Clone, Debug, Serialize, Deserialize, ToSchema, Default)]
pub struct AiExecutionPolicyPublic {
    pub exec_enabled: bool,
    /// How many commands may run on this device at once.
    pub max_concurrent_executions: u32,
    /// How many background tasks may run on this device at once.
    pub max_background_executions: u32,
    /// Total wall-time ceiling for one AI command, in seconds.
    pub max_command_runtime_seconds: u32,
    /// Machine-wide local switch for ordinary one-shot PTY execution.
    pub exec_pty_enabled: bool,
    /// Machine-wide local switch for bounded sudo/doas PTY execution.
    pub interactive_elevation_enabled: bool,
    /// Windows command sandbox: minutes an unused Low label stays on a
    /// directory before it is revoked.
    pub windows_sandbox_label_idle_minutes: u32,
    /// Whether plaintext `ws://` connections to a private address may receive
    /// the owner's secret values.
    pub allow_secrets_over_lan_plain_ws: bool,
    /// Whether this host build/runtime can execute an ordinary one-shot PTY.
    pub exec_pty_supported: bool,
    /// Whether this host currently has the root ServiceDaemon containment
    /// required for interactive elevation.
    pub interactive_elevation_supported: bool,
    /// Whether the label idle time applies to this host (Windows only).
    pub windows_sandbox_label_idle_supported: bool,
}

/// Update body for `POST /api/desk/settings/ai-policy`.
#[derive(Clone, Debug, Serialize, Deserialize, ToSchema, Default)]
pub struct AiExecutionPolicyUpdate {
    /// `None` leaves the local command switch unchanged.
    pub exec_enabled: Option<bool>,
    /// `None` leaves the stored ceiling unchanged. Out-of-range values are clamped
    /// into [`MIN_MAX_CONCURRENT_EXECUTIONS`]..=[`MAX_MAX_CONCURRENT_EXECUTIONS`].
    pub max_concurrent_executions: Option<u32>,
    /// `None` leaves the stored background task ceiling unchanged.
    /// Out-of-range values are clamped into
    /// [`MIN_MAX_BACKGROUND_EXECUTIONS`]..=[`MAX_MAX_BACKGROUND_EXECUTIONS`].
    pub max_background_executions: Option<u32>,
    /// `None` leaves the stored wall-time ceiling unchanged. Out-of-range values
    /// are clamped into the device-supported range.
    pub max_command_runtime_seconds: Option<u32>,
    /// `None` leaves the local switch unchanged. Setting this to `false` also
    /// resets `interactive_elevation_enabled` to `false`.
    pub exec_pty_enabled: Option<bool>,
    /// `None` leaves the local switch unchanged. A `true` value is ignored while
    /// ordinary PTY execution is disabled.
    pub interactive_elevation_enabled: Option<bool>,
    /// `None` leaves the value unchanged. Clamped into 5..=1440 minutes.
    pub windows_sandbox_label_idle_minutes: Option<u32>,
    /// `None` leaves the value unchanged. A change reconnects the upstream
    /// connections whose secret declaration it affects.
    pub allow_secrets_over_lan_plain_ws: Option<bool>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_windows_label_idle_time_defaults_and_is_clamped() {
        let mut policy = AiExecutionPolicy::default();
        assert_eq!(policy.windows_sandbox_label_idle_minutes(), 30);
        policy.apply_update(AiExecutionPolicyUpdate {
            windows_sandbox_label_idle_minutes: Some(1),
            ..Default::default()
        });
        assert_eq!(policy.windows_sandbox_label_idle_minutes, 5);
        policy.apply_update(AiExecutionPolicyUpdate {
            windows_sandbox_label_idle_minutes: Some(100_000),
            ..Default::default()
        });
        assert_eq!(policy.windows_sandbox_label_idle_minutes, 1440);
        // A config written before the field existed, or edited by hand.
        let old: AiExecutionPolicy = toml::from_str("exec_enabled = false").unwrap();
        assert_eq!(old.windows_sandbox_label_idle_minutes, 30);
        let edited = AiExecutionPolicy {
            windows_sandbox_label_idle_minutes: 0,
            ..Default::default()
        };
        assert_eq!(edited.windows_sandbox_label_idle_minutes(), 5);
    }

    /// The ceiling defaults to a usable value and a config written before the field
    /// existed picks it up, rather than deserializing to zero and silently refusing
    /// every command.
    #[test]
    fn a_config_without_the_ceiling_gets_a_working_default() {
        let policy: AiExecutionPolicy = serde_json::from_str("{}").unwrap();
        assert_eq!(
            policy.max_concurrent_executions,
            DEFAULT_MAX_CONCURRENT_EXECUTIONS
        );
        assert!(policy.max_concurrent_executions >= MIN_MAX_CONCURRENT_EXECUTIONS);
        assert_eq!(
            policy.max_command_runtime_seconds,
            DEFAULT_MAX_COMMAND_RUNTIME_SECONDS
        );
    }

    /// An out-of-range ceiling is clamped, never stored as-is and never zero.
    #[test]
    fn the_ceiling_is_clamped_into_range() {
        let mut policy = AiExecutionPolicy::default();

        policy.apply_update(AiExecutionPolicyUpdate {
            max_concurrent_executions: Some(0),
            max_command_runtime_seconds: None,
            ..Default::default()
        });
        assert_eq!(
            policy.max_concurrent_executions,
            MIN_MAX_CONCURRENT_EXECUTIONS
        );

        policy.apply_update(AiExecutionPolicyUpdate {
            max_concurrent_executions: Some(u32::MAX),
            max_command_runtime_seconds: None,
            ..Default::default()
        });
        assert_eq!(
            policy.max_concurrent_executions,
            MAX_MAX_CONCURRENT_EXECUTIONS
        );

        policy.apply_update(AiExecutionPolicyUpdate {
            max_concurrent_executions: Some(8),
            max_command_runtime_seconds: None,
            ..Default::default()
        });
        assert_eq!(policy.max_concurrent_executions, 8);
    }

    /// An update that only changes the switch leaves the ceiling alone, and vice
    /// versa: the two fields are independently optional.
    #[test]
    fn each_field_can_be_updated_without_disturbing_the_other() {
        let mut policy = AiExecutionPolicy {
            exec_enabled: false,
            max_concurrent_executions: 9,
            max_command_runtime_seconds: DEFAULT_MAX_COMMAND_RUNTIME_SECONDS,
            ..Default::default()
        };
        policy.apply_update(AiExecutionPolicyUpdate {
            exec_enabled: Some(true),
            max_concurrent_executions: None,
            max_command_runtime_seconds: None,
            ..Default::default()
        });
        assert_eq!(policy.max_concurrent_executions, 9);
        assert!(policy.exec_enabled);

        policy.apply_update(AiExecutionPolicyUpdate {
            max_concurrent_executions: Some(3),
            max_command_runtime_seconds: None,
            ..Default::default()
        });
        assert!(policy.exec_enabled);
        assert_eq!(policy.max_concurrent_executions, 3);
    }

    /// The background ceiling defaults to eight, also for a config written
    /// before the field existed, is clamped into 1..=64, is kept when an
    /// update omits it, and moves independently of the foreground ceiling.
    #[test]
    fn the_background_ceiling_defaults_clamps_and_is_independent() {
        let legacy: AiExecutionPolicy = toml::from_str("exec_enabled = true").unwrap();
        assert_eq!(legacy.max_background_executions, 8);
        assert_eq!(AiExecutionPolicy::default().max_background_executions(), 8);

        let mut policy = AiExecutionPolicy::default();
        policy.apply_update(AiExecutionPolicyUpdate {
            max_background_executions: Some(0),
            ..Default::default()
        });
        assert_eq!(policy.max_background_executions, 1);
        policy.apply_update(AiExecutionPolicyUpdate {
            max_background_executions: Some(99),
            ..Default::default()
        });
        assert_eq!(policy.max_background_executions, 64);
        policy.apply_update(AiExecutionPolicyUpdate {
            max_background_executions: Some(7),
            ..Default::default()
        });
        assert_eq!(policy.max_background_executions, 7);
        assert_eq!(
            policy.max_concurrent_executions,
            DEFAULT_MAX_CONCURRENT_EXECUTIONS
        );

        policy.apply_update(AiExecutionPolicyUpdate {
            max_concurrent_executions: Some(2),
            ..Default::default()
        });
        assert_eq!(policy.max_background_executions, 7);
        assert_eq!(policy.public_view(true, false).max_background_executions, 7);

        let edited = AiExecutionPolicy {
            max_background_executions: 0,
            ..Default::default()
        };
        assert_eq!(edited.max_background_executions(), 1);
        let saved: AiExecutionPolicy = toml::from_str(&toml::to_string(&policy).unwrap()).unwrap();
        assert_eq!(saved.max_background_executions, 7);
    }

    #[test]
    fn command_runtime_defaults_to_thirty_minutes_and_is_clamped() {
        let mut policy = AiExecutionPolicy::default();
        assert_eq!(policy.max_command_runtime_seconds, 1800);

        policy.apply_update(AiExecutionPolicyUpdate {
            max_concurrent_executions: None,
            max_command_runtime_seconds: Some(1),
            ..Default::default()
        });
        assert_eq!(
            policy.max_command_runtime_seconds,
            MIN_MAX_COMMAND_RUNTIME_SECONDS
        );

        policy.apply_update(AiExecutionPolicyUpdate {
            max_concurrent_executions: None,
            max_command_runtime_seconds: Some(u32::MAX),
            ..Default::default()
        });
        assert_eq!(
            policy.max_command_runtime_seconds,
            MAX_MAX_COMMAND_RUNTIME_SECONDS
        );
    }

    #[test]
    fn direct_config_deserialization_clamps_all_execution_limits() {
        for (raw, expected) in [(0, 1), (128, 128), (129, 128)] {
            let p: AiExecutionPolicy =
                toml::from_str(&format!("max_concurrent_executions = {raw}")).unwrap();
            assert_eq!(p.max_concurrent_executions(), expected);
            assert_eq!(
                p.public_view(true, false).max_concurrent_executions,
                expected
            );
        }
        for (raw, expected) in [(0, 1), (64, 64), (65, 64)] {
            let p: AiExecutionPolicy =
                toml::from_str(&format!("max_background_executions = {raw}")).unwrap();
            assert_eq!(p.max_background_executions(), expected);
            assert_eq!(
                p.public_view(true, false).max_background_executions,
                expected
            );
        }
        for (raw, expected) in [(9, 10), (1800, 1800), (7200, 7200), (7201, 7200)] {
            let p: AiExecutionPolicy =
                toml::from_str(&format!("max_command_runtime_seconds = {raw}")).unwrap();
            assert_eq!(p.max_command_runtime_seconds(), expected);
            assert_eq!(
                p.public_view(true, false).max_command_runtime_seconds,
                expected
            );
        }
    }

    /// The command switch defaults off, also for a config written before the
    /// field existed (via `#[serde(default)]`); an update changes it only when
    /// given, and the public view reports it.
    #[test]
    fn the_command_switch_defaults_off_and_updates_only_when_given() {
        assert!(!AiExecutionPolicy::default().exec_enabled);
        let mut s: AiExecutionPolicy = serde_json::from_str("{}").expect("empty config");
        assert!(!s.exec_enabled);

        s.apply_update(AiExecutionPolicyUpdate {
            exec_enabled: Some(true),
            ..Default::default()
        });
        assert!(s.exec_enabled);
        assert!(s.public_view(true, false).exec_enabled);

        s.apply_update(AiExecutionPolicyUpdate::default());
        assert!(s.exec_enabled, "an omitted switch keeps the stored value");

        s.apply_update(AiExecutionPolicyUpdate {
            exec_enabled: Some(false),
            ..Default::default()
        });
        assert!(!s.exec_enabled);
        assert!(!s.public_view(true, false).exec_enabled);
    }

    #[test]
    fn pty_defaults_are_safe_and_missing_fields_use_them() {
        let default = AiExecutionPolicy::default();
        assert!(default.exec_pty_enabled);
        assert!(!default.interactive_elevation_enabled);

        let legacy: AiExecutionPolicy = serde_json::from_str("{}").expect("legacy config");
        assert!(legacy.exec_pty_enabled);
        assert!(!legacy.interactive_elevation_enabled);
    }

    #[test]
    fn disabling_pty_persistently_resets_elevation() {
        let mut policy = AiExecutionPolicy {
            interactive_elevation_enabled: true,
            ..Default::default()
        };

        policy.apply_update(AiExecutionPolicyUpdate {
            exec_pty_enabled: Some(false),
            interactive_elevation_enabled: Some(true),
            ..Default::default()
        });

        assert!(!policy.exec_pty_enabled);
        assert!(!policy.interactive_elevation_enabled);
    }

    #[test]
    fn the_lan_plaintext_secret_switch_defaults_off_and_updates_only_when_given() {
        let missing: AiExecutionPolicy = toml::from_str("exec_enabled = true").unwrap();
        assert!(!missing.allow_secrets_over_lan_plain_ws);
        let mut policy = AiExecutionPolicy::default();
        assert!(!policy.allow_secrets_over_lan_plain_ws);
        policy.apply_update(AiExecutionPolicyUpdate {
            allow_secrets_over_lan_plain_ws: Some(true),
            ..Default::default()
        });
        assert!(policy.allow_secrets_over_lan_plain_ws);
        assert!(
            policy
                .public_view(true, false)
                .allow_secrets_over_lan_plain_ws
        );
        policy.apply_update(AiExecutionPolicyUpdate::default());
        assert!(policy.allow_secrets_over_lan_plain_ws);
        let saved: AiExecutionPolicy = toml::from_str(&toml::to_string(&policy).unwrap()).unwrap();
        assert!(saved.allow_secrets_over_lan_plain_ws);
    }
}
