//! Device-local Computer Use capability ceiling.
//!
//! The master switch, the desktop and application capabilities (observe,
//! Office, iWork, generic UI, raw input fallback, and browser semantic adapter),
//! and the independent desktop unattended switches default on; the high-risk
//! communication handoff switch defaults off until the owner opts in.
//! Every action still needs its own authorization. The file workspace
//! (directory approval, text files, generated documents) is not Computer Use
//! and is not governed here. A config file keeps whatever it states: settings
//! are written out in full, so an existing install's explicit `false` stays
//! off. Central policy and remote clients may narrow these values when
//! computing readiness, but no signaling or manager path may persist a wider
//! value. Only the owner signed in to this device's own web
//! console (any address, same-origin request; see
//! `controller/computer_use_policy.rs`) writes the capability switches and the
//! optional static application restriction; an empty list enables nothing.

use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(default)]
pub struct ComputerUseSettings {
    /// Monotonic revision maintained by the trusted local settings writer.
    pub revision: u64,
    /// Master local switch. `false` dominates every narrower flag.
    pub enabled: bool,
    /// Allow bounded read-only desktop/application observation.
    pub observe: bool,
    /// Allow semantic Office adapters after their independent production gate.
    pub office_semantic: bool,
    /// Allow the closed-surface macOS iWork adapters after their independent gate.
    pub iwork_semantic: bool,
    /// Allow the built-in, closed-surface browser semantic adapter when the
    /// Chrome extension connects over local Native Messaging.
    pub browser_semantic: bool,
    /// Allow reviewed desktop communication draft handoff adapters, including
    /// Windows Outlook (new) `mailto:`. This may open a local compose window
    /// with unverified recipient intent; central WriteExternalDraft authorization
    /// is still required for every exact input.
    pub communication_handoff: bool,
    /// Allow semantic desktop UI actions after their independent production gate.
    pub generic_semantic_ui: bool,
    /// Allow raw input fallback after its independent beta gate.
    pub raw_input_fallback: bool,
    /// Allow unattended (no-review) desktop UI actions when the central host
    /// requests them for an eligible owner session. Defaults on (still gated
    /// by `enabled` and explicit `false` in config) and is completely
    /// independent of `ai_policy.exec_enabled`.
    pub desktop_unattended_enabled: bool,
    /// Allow unattended (no-review) whole-output input actions when the central
    /// host requests them for an eligible owner session. Defaults on (still
    /// gated by `enabled` and explicit `false` in config) and is completely
    /// independent of `ai_policy.exec_enabled` and `desktop_unattended_enabled`.
    pub output_input_unattended_enabled: bool,
    /// Exact executable image paths whose application/window objects may be
    /// surfaced. Empty means no additional static application restriction.
    pub allowed_application_paths: Vec<String>,
}

impl Default for ComputerUseSettings {
    fn default() -> Self {
        Self {
            revision: 0,
            enabled: true,
            observe: true,
            office_semantic: true,
            iwork_semantic: true,
            browser_semantic: true,
            communication_handoff: false,
            generic_semantic_ui: true,
            raw_input_fallback: true,
            desktop_unattended_enabled: true,
            output_input_unattended_enabled: true,
            allowed_application_paths: Vec::new(),
        }
    }
}

impl ComputerUseSettings {
    #[must_use]
    pub const fn observation_enabled(&self) -> bool {
        self.enabled && self.observe
    }

    #[must_use]
    pub const fn desktop_unattended_allowed(&self) -> bool {
        self.enabled && self.desktop_unattended_enabled
    }

    #[must_use]
    pub const fn output_input_unattended_allowed(&self) -> bool {
        self.enabled && self.output_input_unattended_enabled
    }

    /// Whether this platform's input-ownership monitor (a global input hook)
    /// may run: only while an interactive Computer Use capability that
    /// depends on it is on. It then runs only inside the input windows that
    /// approved reads and actions open. Generic UI and raw input require it;
    /// Office, iWork, browser and Outlook writers yield to local input through
    /// it when it can start. Application launch and the file workspace do not
    /// use it.
    #[must_use]
    pub const fn input_monitor_wanted(&self) -> bool {
        self.enabled
            && (self.generic_semantic_ui
                || self.browser_semantic
                || (cfg!(windows) && (self.raw_input_fallback || self.communication_handoff))
                || (cfg!(target_os = "macos") && (self.iwork_semantic || self.raw_input_fallback)))
    }

    #[must_use]
    pub const fn communication_handoff_enabled(&self) -> bool {
        self.enabled && self.communication_handoff
    }

    #[must_use]
    pub fn application_allowed(&self, image_path: &str) -> bool {
        valid_application_path(image_path)
            && (self.allowed_application_paths.is_empty()
                || self
                    .allowed_application_paths
                    .iter()
                    .any(|allowed| path_eq(allowed, image_path)))
    }
}

/// Only complete executable identities can be bound to an application object.
fn valid_application_path(path: &str) -> bool {
    !path.is_empty()
        && path.len() <= 4096
        && !path.chars().any(char::is_control)
        && std::path::Path::new(path).is_absolute()
        && std::path::Path::new(path).file_name().is_some()
        && !std::path::Path::new(path)
            .components()
            .any(|part| matches!(part, std::path::Component::ParentDir))
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ComputerUseApplicationPolicy {
    pub revision: u64,
    pub allowed_application_paths: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ComputerUseApplicationPolicyUpdate {
    pub expected_revision: u64,
    pub allowed_application_paths: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ComputerUseCommunicationPolicy {
    pub revision: u64,
    pub enabled: bool,
    pub browser_semantic: bool,
    pub communication_handoff: bool,
}

/// The master switch is read-only here: the communication switches show
/// whether it lets them take effect, and only [`ComputerUseSwitchesUpdate`]
/// changes it.
#[derive(Clone, Debug, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ComputerUseCommunicationPolicyUpdate {
    pub expected_revision: u64,
    pub browser_semantic: bool,
    pub communication_handoff: bool,
}

/// The master switch and the desktop and application capabilities. The file
/// workspace is not among them: it does not depend on Computer Use.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ComputerUseSwitches {
    pub revision: u64,
    /// `windows`, `macos` or `linux`: which switches take effect here.
    pub platform: String,
    pub enabled: bool,
    pub observe: bool,
    pub office_semantic: bool,
    pub iwork_semantic: bool,
    pub generic_semantic_ui: bool,
    pub raw_input_fallback: bool,
    #[serde(default)]
    pub desktop_unattended_enabled: bool,
    #[serde(default)]
    pub output_input_unattended_enabled: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ComputerUseSwitchesUpdate {
    pub expected_revision: u64,
    pub enabled: bool,
    pub observe: bool,
    pub office_semantic: bool,
    pub iwork_semantic: bool,
    pub generic_semantic_ui: bool,
    pub raw_input_fallback: bool,
    #[serde(default)]
    pub desktop_unattended_enabled: Option<bool>,
    #[serde(default)]
    pub output_input_unattended_enabled: Option<bool>,
}

impl ComputerUseSettings {
    /// The next revision after a save that expected `expected`.
    #[allow(clippy::result_large_err)]
    fn next_revision(&self, expected: u64) -> Result<u64, crate::error::DeskError> {
        use crate::error::DeskError;
        use desk_utils::error::DeskErrorCode;
        if self.revision != expected {
            return DeskError::custom_error(
                DeskErrorCode::REVISION_CONFLICT,
                "Local Computer Use policy changed; reload before saving",
            );
        }
        self.revision.checked_add(1).ok_or_else(|| {
            DeskError::new_custom_error(
                DeskErrorCode::PRECONDITION_FAILED,
                "Local Computer Use policy revision exhausted",
            )
        })
    }

    pub fn switches(&self) -> ComputerUseSwitches {
        ComputerUseSwitches {
            revision: self.revision,
            platform: std::env::consts::OS.to_string(),
            enabled: self.enabled,
            observe: self.observe,
            office_semantic: self.office_semantic,
            iwork_semantic: self.iwork_semantic,
            generic_semantic_ui: self.generic_semantic_ui,
            raw_input_fallback: self.raw_input_fallback,
            desktop_unattended_enabled: self.desktop_unattended_enabled,
            output_input_unattended_enabled: self.output_input_unattended_enabled,
        }
    }

    #[allow(clippy::result_large_err)]
    pub fn update_switches(
        &mut self,
        update: ComputerUseSwitchesUpdate,
    ) -> Result<(), crate::error::DeskError> {
        let revision = self.next_revision(update.expected_revision)?;
        self.enabled = update.enabled;
        self.observe = update.observe;
        self.office_semantic = update.office_semantic;
        self.iwork_semantic = update.iwork_semantic;
        self.generic_semantic_ui = update.generic_semantic_ui;
        self.raw_input_fallback = update.raw_input_fallback;
        if let Some(desktop_unattended) = update.desktop_unattended_enabled {
            self.desktop_unattended_enabled = desktop_unattended;
        }
        if let Some(output_input_unattended) = update.output_input_unattended_enabled {
            self.output_input_unattended_enabled = output_input_unattended;
        }
        self.revision = revision;
        Ok(())
    }
}

impl ComputerUseSettings {
    pub fn communication_policy(&self) -> ComputerUseCommunicationPolicy {
        ComputerUseCommunicationPolicy {
            revision: self.revision,
            enabled: self.enabled,
            browser_semantic: self.browser_semantic,
            communication_handoff: self.communication_handoff,
        }
    }

    #[allow(clippy::result_large_err)]
    pub fn update_communication_policy(
        &mut self,
        update: ComputerUseCommunicationPolicyUpdate,
    ) -> Result<(), crate::error::DeskError> {
        let revision = self.next_revision(update.expected_revision)?;
        self.browser_semantic = update.browser_semantic;
        self.communication_handoff = update.communication_handoff;
        self.revision = revision;
        Ok(())
    }
}

impl ComputerUseSettings {
    pub fn local_policy(
        &self,
        collection: super::CollectionPolicySettings,
    ) -> desk_ipc_protocol::message::ComputerUseLocalPolicyPayload {
        desk_ipc_protocol::message::ComputerUseLocalPolicyPayload {
            allow_screen: collection.allow_screen,
            allow_logs: collection.allow_logs,
            operation_id: String::new(),
            revision: self.revision,
            enabled: self.enabled,
            browser_semantic: self.browser_semantic,
            communication_handoff: self.communication_handoff,
            observe: self.observe,
            office_semantic: self.office_semantic,
            iwork_semantic: self.iwork_semantic,
            generic_semantic_ui: self.generic_semantic_ui,
            raw_input_fallback: self.raw_input_fallback,
            allowed_application_paths: self.allowed_application_paths.clone(),
        }
    }
}

impl ComputerUseSettings {
    pub fn application_policy(&self) -> ComputerUseApplicationPolicy {
        ComputerUseApplicationPolicy {
            revision: self.revision,
            allowed_application_paths: self.allowed_application_paths.clone(),
        }
    }

    #[allow(clippy::result_large_err)]
    pub fn update_application_policy(
        &mut self,
        update: ComputerUseApplicationPolicyUpdate,
    ) -> Result<(), crate::error::DeskError> {
        use crate::error::DeskError;
        use desk_utils::error::DeskErrorCode;
        if self.revision != update.expected_revision {
            return DeskError::custom_error(
                DeskErrorCode::REVISION_CONFLICT,
                "Application policy changed; reload before saving",
            );
        }
        if update.allowed_application_paths.len() > 128
            || update
                .allowed_application_paths
                .iter()
                .map(String::len)
                .sum::<usize>()
                > 32768
            || update
                .allowed_application_paths
                .iter()
                .any(|path| !valid_application_path(path))
        {
            return DeskError::custom_error(
                DeskErrorCode::INVALID_PARAMS,
                "Use at most 128 absolute executable paths, 4096 bytes per path and 32768 bytes total; control characters and parent traversal are not allowed",
            );
        }
        let revision = self.revision.checked_add(1).ok_or_else(|| {
            DeskError::new_custom_error(
                DeskErrorCode::PRECONDITION_FAILED,
                "Application policy revision exhausted",
            )
        })?;
        self.allowed_application_paths = update.allowed_application_paths;
        self.revision = revision;
        Ok(())
    }
}

#[cfg(windows)]
fn path_eq(left: &str, right: &str) -> bool {
    left.replace('/', "\\")
        .eq_ignore_ascii_case(&right.replace('/', "\\"))
}

#[cfg(not(windows))]
fn path_eq(left: &str, right: &str) -> bool {
    left == right
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn communication_policy_is_explicit_cas_and_preserves_other_local_limits() {
        let mut settings = ComputerUseSettings {
            observe: true,
            allowed_application_paths: vec!["/bin/test".into()],
            ..Default::default()
        };
        let update = |revision, handoff| ComputerUseCommunicationPolicyUpdate {
            expected_revision: revision,
            browser_semantic: true,
            communication_handoff: handoff,
        };
        settings
            .update_communication_policy(update(0, true))
            .unwrap();
        assert!(settings.communication_handoff_enabled());
        assert!(settings.observe);
        assert_eq!(settings.allowed_application_paths, ["/bin/test"]);
        let before = settings.clone();
        assert!(
            settings
                .update_communication_policy(update(0, false))
                .is_err()
        );
        assert_eq!(settings, before);
        settings
            .update_communication_policy(update(1, false))
            .unwrap();
        assert!(!settings.communication_handoff_enabled());
        assert!(!settings.communication_handoff);
        // The communication update never touches the master switch.
        assert!(settings.enabled);
        settings.revision = u64::MAX;
        let before = settings.clone();
        assert!(
            settings
                .update_communication_policy(update(u64::MAX, true))
                .is_err()
        );
        assert_eq!(settings, before);
    }

    #[test]
    fn defaults_enable_desktop_and_browser_capabilities_but_not_communication() {
        let settings = ComputerUseSettings::default();
        assert!(settings.enabled);
        assert!(settings.observe);
        assert!(settings.observation_enabled());
        assert_eq!(settings.revision, 0);
        assert!(settings.office_semantic);
        assert!(settings.iwork_semantic);
        assert!(settings.generic_semantic_ui);
        assert!(settings.raw_input_fallback);
        assert!(settings.browser_semantic);
        assert!(!settings.communication_handoff);
        assert!(!settings.communication_handoff_enabled());
        assert!(settings.desktop_unattended_enabled);
        assert!(settings.output_input_unattended_enabled);
        assert!(settings.desktop_unattended_allowed());
        assert!(settings.output_input_unattended_allowed());
        assert!(settings.allowed_application_paths.is_empty());
        let switches = settings.switches();
        assert!(
            switches.enabled
                && switches.observe
                && switches.office_semantic
                && switches.iwork_semantic
                && switches.generic_semantic_ui
                && switches.raw_input_fallback
                && switches.desktop_unattended_enabled
                && switches.output_input_unattended_enabled
        );
        let mut disabled = settings.clone();
        disabled.enabled = false;
        assert!(!disabled.desktop_unattended_allowed());
        assert!(!disabled.output_input_unattended_allowed());
        let explicit_off: ComputerUseSettings = serde_json::from_str(
            r#"{"desktop_unattended_enabled":false,"output_input_unattended_enabled":false}"#,
        )
        .unwrap();
        assert!(!explicit_off.desktop_unattended_enabled);
        assert!(!explicit_off.output_input_unattended_enabled);
        assert!(!explicit_off.desktop_unattended_allowed());
        assert!(!explicit_off.output_input_unattended_allowed());
        assert_eq!(
            serde_json::from_str::<ComputerUseSettings>("{}").unwrap(),
            settings
        );
    }

    #[test]
    fn switches_are_explicit_cas_and_preserve_the_communication_switches() {
        let mut settings = ComputerUseSettings {
            browser_semantic: true,
            communication_handoff: true,
            ..Default::default()
        };
        let update = |revision, enabled| ComputerUseSwitchesUpdate {
            expected_revision: revision,
            enabled,
            observe: true,
            office_semantic: false,
            iwork_semantic: false,
            generic_semantic_ui: true,
            raw_input_fallback: false,
            desktop_unattended_enabled: None,
            output_input_unattended_enabled: None,
        };
        settings.update_switches(update(0, false)).unwrap();
        assert!(!settings.enabled && settings.observe && settings.generic_semantic_ui);
        assert!(settings.browser_semantic && settings.communication_handoff);
        assert_eq!(settings.revision, 1);
        let before = settings.clone();
        assert!(settings.update_switches(update(0, true)).is_err());
        assert_eq!(settings, before);
        let switches = settings.switches();
        assert_eq!(switches.revision, 1);
        assert_eq!(switches.platform, std::env::consts::OS);
        assert!(!switches.enabled);
    }

    #[test]
    fn the_input_monitor_runs_only_for_interactive_capabilities() {
        // Generic UI is on by default, so a new device allows the monitor.
        let mut settings = ComputerUseSettings::default();
        assert!(settings.input_monitor_wanted());
        settings.enabled = false;
        assert!(!settings.input_monitor_wanted());

        // With only the master switch on, application launch needs no monitor.
        let master_only = || ComputerUseSettings {
            enabled: true,
            observe: false,
            office_semantic: false,
            iwork_semantic: false,
            browser_semantic: false,
            communication_handoff: false,
            generic_semantic_ui: false,
            raw_input_fallback: false,
            ..Default::default()
        };
        settings = master_only();
        assert!(!settings.input_monitor_wanted());
        settings.generic_semantic_ui = true;
        assert!(settings.input_monitor_wanted());

        let platform = |change: fn(&mut ComputerUseSettings)| {
            let mut settings = master_only();
            change(&mut settings);
            settings.input_monitor_wanted()
        };
        assert!(platform(|settings| settings.browser_semantic = true));
        assert_eq!(
            platform(|settings| settings.raw_input_fallback = true),
            cfg!(any(windows, target_os = "macos"))
        );
        assert!(!platform(|settings| settings.office_semantic = true));
        assert_eq!(
            platform(|settings| settings.communication_handoff = true),
            cfg!(windows)
        );
        assert_eq!(
            platform(|settings| settings.iwork_semantic = true),
            cfg!(target_os = "macos")
        );
        assert!(!platform(|settings| settings.observe = true));
    }

    #[test]
    fn a_config_file_keeps_its_stated_master_switch() {
        // A missing key takes the default; an existing install's explicit
        // `false` stays off.
        let missing: ComputerUseSettings = toml::from_str("observe = true").unwrap();
        assert!(missing.enabled);
        let off: ComputerUseSettings = toml::from_str("enabled = false").unwrap();
        assert!(!off.enabled);
        let written = toml::to_string(&off).unwrap();
        assert!(written.contains("enabled = false"));
        assert!(
            !toml::from_str::<ComputerUseSettings>(&written)
                .unwrap()
                .enabled
        );
        // The same holds for each capability: a saved `false` stays off while
        // missing keys take the default-on value.
        let observe_off: ComputerUseSettings = toml::from_str("observe = false").unwrap();
        assert!(!observe_off.observe && observe_off.generic_semantic_ui);
        let written = toml::to_string(&observe_off).unwrap();
        assert!(written.contains("observe = false"));
        assert!(
            !toml::from_str::<ComputerUseSettings>(&written)
                .unwrap()
                .observe
        );
    }

    #[test]
    fn master_switch_dominates_observe() {
        let mut settings = ComputerUseSettings {
            enabled: false,
            observe: true,
            ..Default::default()
        };
        assert!(!settings.observation_enabled());
        settings.enabled = true;
        assert!(settings.observation_enabled());
    }

    #[test]
    fn application_allowlist_is_exact() {
        let path = std::env::current_exe()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let settings = ComputerUseSettings {
            allowed_application_paths: vec![path.clone()],
            ..Default::default()
        };
        assert!(settings.application_allowed(&path));
        assert!(!settings.application_allowed(&format!("{path}-copy")));
    }

    #[test]
    fn optional_policy_validates_identity_and_tightening_is_immediate() {
        let path = std::env::current_exe()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let mut settings = ComputerUseSettings::default();
        assert!(settings.application_allowed(&path));
        for invalid in ["", "relative", "/", "/a/../b", "/a\nb"] {
            assert!(!settings.application_allowed(invalid));
        }
        settings
            .update_application_policy(ComputerUseApplicationPolicyUpdate {
                expected_revision: 0,
                allowed_application_paths: vec![format!("{path}-other")],
            })
            .unwrap();
        assert!(!settings.application_allowed(&path));
        // The application restriction never changes the capability switches.
        assert!(settings.observation_enabled());
        assert!(
            settings
                .update_application_policy(ComputerUseApplicationPolicyUpdate {
                    expected_revision: 0,
                    allowed_application_paths: vec![],
                })
                .is_err()
        );
        for paths in [
            vec!["relative".into()],
            vec![path.clone(); 129],
            vec!["/".repeat(4097)],
            vec![format!("/{}", "x".repeat(4095)); 9],
        ] {
            let before = settings.clone();
            assert!(
                settings
                    .update_application_policy(ComputerUseApplicationPolicyUpdate {
                        expected_revision: 1,
                        allowed_application_paths: paths,
                    })
                    .is_err()
            );
            assert_eq!(settings, before);
        }
        settings
            .update_application_policy(ComputerUseApplicationPolicyUpdate {
                expected_revision: 1,
                allowed_application_paths: vec![],
            })
            .unwrap();
        assert!(settings.application_allowed(&path));
    }
}
