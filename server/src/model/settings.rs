use std::{ops::Deref, sync::Arc};

use config::{Config, Environment, File, Source};
use desk_signal_facade::model::{
    desk_settings::DeskSettings, security_settings::SecuritySettings, terminal::TerminalSettings,
};
use desk_turn::model::TurnSettings;
use desk_utils::host_data_paths::HostDataPaths;
use log::{debug, info};
use serde::{Deserialize, Serialize};
use tokio::sync::RwLock;
use uuid::Uuid;

use crate::durable_file::FileMode;
use crate::error::DeskError;
use desk_utils::durable_file::durable_atomic_write_with_status;

mod ai_agent;
mod ai_policy;
mod collection_policy;
mod computer_use;
pub mod encoder_overrides;
mod host_desk;
mod log_config;
mod system;
mod turn_client;
mod user;
mod virtual_display;

pub use ai_agent::*;
pub use ai_policy::*;
pub use collection_policy::*;
pub use computer_use::*;
pub use log_config::*;
pub use system::*;
pub use turn_client::*;
pub use user::*;
pub use virtual_display::*;

/// The central configuration sections have exactly one source: the file.
#[derive(Clone, Debug)]
struct HostEnvironment;

impl Source for HostEnvironment {
    fn clone_into_box(&self) -> Box<dyn Source + Send + Sync> {
        Box::new(self.clone())
    }
    fn collect(&self) -> Result<config::Map<String, config::Value>, config::ConfigError> {
        let mut values = Environment::with_prefix("LAD").collect()?;
        retain_host_environment(&mut values);
        Ok(values)
    }
}

fn retain_host_environment(values: &mut config::Map<String, config::Value>) {
    values.retain(|key, _| {
        !["user", desk_signal::config::SECRET_STORE_SECTION]
            .into_iter()
            .chain(desk_signal::config::SECTION_NAMES.iter().copied())
            .any(|section| {
                key == section
                    || key.starts_with(&format!("{section}."))
                    || key.starts_with(&format!("{section}_"))
            })
    });
}

#[derive(Clone, Debug)]
pub struct SettingsStore {
    paths: Arc<HostDataPaths>,
    writer: Option<Arc<std::fs::File>>,
}

impl SettingsStore {
    pub fn resolve(args: &Args) -> Result<Self, std::io::Error> {
        let paths = HostDataPaths::resolve_current(args.config_file_path.as_deref())
            .map_err(|error| std::io::Error::other(error.to_string()))?;
        Self::new(paths)
    }

    pub fn new(mut paths: HostDataPaths) -> Result<Self, std::io::Error> {
        paths
            .ensure_directories()
            .map_err(|error| std::io::Error::other(error.to_string()))?;
        paths.resolve_config_parent()?;
        Ok(Self {
            paths: Arc::new(paths),
            writer: None,
        })
    }

    pub fn paths(&self) -> &HostDataPaths {
        &self.paths
    }
}

#[derive(Clone, Debug, Default)]
pub struct OutboundVersions {
    pub signaling: u64,
    pub manager: u64,
}
impl OutboundVersions {
    pub fn revision(&self, manager: bool) -> String {
        // Bind revisions to the upstream even when both sequence numbers match.
        static BOOT: std::sync::LazyLock<[uuid::Uuid; 2]> =
            std::sync::LazyLock::new(|| [uuid::Uuid::new_v4(), uuid::Uuid::new_v4()]);
        format!(
            "{}:{}",
            BOOT[usize::from(manager)],
            if manager {
                self.manager
            } else {
                self.signaling
            }
        )
    }
}

/// Desk Settings
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default)]
pub struct Settings {
    /// System settings
    pub system: SystemSettings,
    #[serde(skip)]
    pub outbound_versions: OutboundVersions,
    /// Log settings
    pub log: LogSettings,
    /// User settings
    pub user: UserSettings,
    /// Turn server settings
    pub turn: TurnSettings,
    /// Turn client settings(desk server as a turn client)
    pub turn_client: TurnClientSettings,
    /// Desk settings
    #[serde(with = "host_desk")]
    pub desk: DeskSettings,
    /// Host-only sparse values, resolved when an encoder is constructed.
    #[serde(skip_serializing_if = "encoder_overrides::EncoderOverrides::is_empty")]
    pub encoder_overrides: encoder_overrides::EncoderOverrides,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enable_d3d_debug: Option<bool>,

    /// Terminal settings
    pub terminal: TerminalSettings,
    /// Security settings for remote access permissions
    #[serde(default)]
    pub security: SecuritySettings,
    /// Virtual display (Windows IDD) settings
    #[serde(default)]
    pub virtual_display: VirtualDisplaySettings,
    /// Edge-local AI execution policy: the local command switch and the limits
    /// on the commands it lets through. Model provider credentials live on the
    /// central signaling brain, not here.
    #[serde(default)]
    pub ai_policy: AiExecutionPolicy,

    /// Edge-side gate on what evidence may leave this host for an AI model
    /// (`allow_logs` / `allow_screen`). Separate from `ai_policy` so a thin edge
    /// keeps the data-egress gate independently of the command switch; applied
    /// locally on every collection. Default fail-closed (both `false`).
    #[serde(default)]
    pub collection_policy: CollectionPolicySettings,

    /// Device-local Computer Use ceiling. This is loaded from the trusted local
    /// settings store and is never widened by a signaling request.
    #[serde(default)]
    pub computer_use: ComputerUseSettings,

    /// Device-owned product-level gate for the complete AI Agent.
    /// This is intentionally separate from the narrower Computer Use safety
    /// ceilings above and defaults enabled for a new device configuration.
    #[serde(default = "default_ai_agent_settings")]
    pub ai_agent: AiAgentSettings,

    /// File-owned central settings, also carried by the existing worker Init.
    #[serde(flatten)]
    pub global_config: desk_signal::config::GlobalConfig,

    /// Command line arguments, come from clap and do not load from or save to config file
    #[serde(skip)]
    pub args: Args,

    #[serde(skip)]
    store: Option<SettingsStore>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            system: Default::default(),
            outbound_versions: Default::default(),
            log: Default::default(),
            user: Default::default(),
            turn: Default::default(),
            turn_client: Default::default(),
            desk: Default::default(),
            encoder_overrides: Default::default(),
            enable_d3d_debug: None,
            terminal: Default::default(),
            security: Default::default(),
            virtual_display: Default::default(),
            ai_policy: Default::default(),
            collection_policy: Default::default(),
            computer_use: Default::default(),
            ai_agent: default_ai_agent_settings(),
            global_config: Default::default(),
            args: Default::default(),
            store: None,
        }
    }
}

impl Settings {
    /// Acquire ownership before loading or repairing a running host configuration.
    pub fn open_host(args: &Args) -> Result<Self, DeskError> {
        let mut store = SettingsStore::resolve(args)?;
        let path = store.paths().config_file();
        if path.is_symlink() {
            return Err(std::io::Error::other("Host configuration must be a regular file").into());
        }
        let file = std::fs::File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path.with_extension("host.lock"))?;
        file.try_lock().map_err(|e| match e {
            std::fs::TryLockError::WouldBlock => std::io::Error::new(
                std::io::ErrorKind::WouldBlock,
                "This configuration already has a running host",
            ),
            std::fs::TryLockError::Error(error) => error,
        })?;
        store.writer = Some(Arc::new(file));
        Self::new_with_store(args, store)
    }

    pub fn open_reader(args: &Args) -> Result<Self, DeskError> {
        let paths = HostDataPaths::resolve_current(args.config_file_path.as_deref())
            .map_err(std::io::Error::other)?;
        let store = SettingsStore {
            paths: Arc::new(paths),
            writer: None,
        };
        Self::load_readonly_from_store(args, store)
    }
    #[cfg(test)]
    pub fn new(args: &Args) -> Result<Self, DeskError> {
        let store = SettingsStore::resolve(args)?;
        Self::new_with_store(args, store)
    }

    #[allow(clippy::result_large_err)]
    fn new_with_store(args: &Args, store: SettingsStore) -> Result<Self, DeskError> {
        info!(
            "Loading config file from: {}",
            store.paths().config_file().display()
        );
        let config = Config::builder()
            .add_source(File::from(store.paths().config_file()).required(false))
            .add_source(HostEnvironment)
            .build()
            .map_err(|_| {
                DeskError::new_custom_error(
                    desk_utils::error::DeskErrorCode::INVALID_PARAMS,
                    "Cannot load host configuration",
                )
            })?;
        let mut settings = config.try_deserialize::<Settings>().map_err(|_| {
            DeskError::new_custom_error(
                desk_utils::error::DeskErrorCode::INVALID_PARAMS,
                "Invalid host configuration fields",
            )
        })?;
        settings.args = args.clone();
        settings.store = Some(store);
        // Validate and persist file identity before any generated host setting
        // can cause the complete document to be saved.
        let stale_code = settings.user.password_reset_code.take().is_some();
        if settings.global_config.initialize_metadata().map_err(|_| {
            DeskError::new_custom_error(
                desk_utils::error::DeskErrorCode::INVALID_PARAMS,
                "invalid OSS file configuration",
            )
        })? || stale_code
        {
            settings.save()?;
        }
        if settings.system.get_client_id().is_err() {
            settings.system.generate_client_id();
            settings.save()?;
        }

        if settings.turn.static_auth_secret.is_none() {
            let new_secret = Uuid::new_v4().to_string().replace("-", "");
            info!("Generated new TURN static_auth_secret");
            settings.turn.static_auth_secret = Some(new_secret);
            settings.save()?;
        }

        if settings.system.tauri_ipc_token.is_none() {
            let token = Uuid::new_v4().to_string();
            info!("Generated new tauri_ipc_token");
            settings.system.tauri_ipc_token = Some(token);
            settings.save()?;
        }

        if settings.system.session_secret_key.is_none() {
            // Build 144+ bytes of entropy from 4 UUIDs; Key::derive_from handles the rest
            let key_material = format!(
                "{}{}{}{}",
                Uuid::new_v4(),
                Uuid::new_v4(),
                Uuid::new_v4(),
                Uuid::new_v4()
            );
            info!("Generated new session_secret_key");
            settings.system.session_secret_key = Some(key_material);
            settings.save()?;
        }

        let configured_locale = settings.system.locale.take();
        settings.system.locale = configured_locale
            .as_deref()
            .and_then(crate::locale::canonicalize)
            .map(str::to_string);
        if configured_locale.is_some() && settings.system.locale.is_none() {
            log::warn!(
                "Unsupported configured locale {:?}; falling back to {}",
                configured_locale,
                crate::locale::DEFAULT_LOCALE
            );
        }
        if configured_locale.as_deref() != settings.system.locale.as_deref()
            && settings.system.locale.is_some()
        {
            settings.save()?;
        }
        let locale = crate::locale::set_global_locale(
            settings
                .system
                .locale
                .as_deref()
                .unwrap_or(crate::locale::DEFAULT_LOCALE),
        )
        .expect("Settings locale was normalized");
        info!("Locale set to: {locale}");

        // Clamp hand-edited adaptive-resolution knobs to a safe range
        // (warn-log per clamped field). Must happen before any caller
        // hands the settings to the daemon / router / RemoteAccessInitialized response so the
        // browser only ever sees sanitised values.
        settings.virtual_display.sanitize();

        Ok(settings)
    }

    #[cfg(test)]
    /// Load settings from the config file **without** the token-generation /
    /// save side effects of [`Settings::new`]. Used where a fresh read of the
    /// persisted policy is needed without writing any changes.
    pub fn load_readonly(args: &Args) -> Result<Self, DeskError> {
        let store = SettingsStore::resolve(args)?;
        Self::load_readonly_from_store(args, store)
    }

    #[allow(clippy::result_large_err)]
    pub fn load_readonly_from_store(args: &Args, store: SettingsStore) -> Result<Self, DeskError> {
        let config = Config::builder()
            .add_source(File::from(store.paths().config_file()).required(false))
            .add_source(HostEnvironment)
            .build()
            .map_err(|_| {
                DeskError::new_custom_error(
                    desk_utils::error::DeskErrorCode::INVALID_PARAMS,
                    "Cannot load host configuration",
                )
            })?;
        let mut settings = config.try_deserialize::<Settings>().map_err(|_| {
            DeskError::new_custom_error(
                desk_utils::error::DeskErrorCode::INVALID_PARAMS,
                "Invalid host configuration fields",
            )
        })?;
        settings.args = args.clone();
        settings.store = Some(store);
        Ok(settings)
    }

    pub fn store(&self) -> &SettingsStore {
        self.store
            .as_ref()
            .expect("Settings loaded for runtime must have a SettingsStore")
    }

    pub fn paths(&self) -> &HostDataPaths {
        self.store().paths()
    }

    #[cfg(test)]
    pub(crate) fn for_test_config(path: &std::path::Path) -> Self {
        let args = Args {
            config_file_path: Some(path.to_path_buf()),
            ..Args::default()
        };
        let paths = HostDataPaths::resolve_current(args.config_file_path.as_deref())
            .expect("test config path must resolve");
        Self {
            args,
            store: Some(SettingsStore {
                paths: Arc::new(paths),
                writer: None,
            }),
            ..Self::default()
        }
    }

    pub fn save(&self) -> Result<(), DeskError> {
        self.save_with_status()?.map_err(DeskError::from)
    }

    pub(crate) fn save_with_status(&self) -> Result<std::io::Result<()>, DeskError> {
        let store = self.store();
        let config_file_path = store.paths().config_file();

        // One process writes this file at a time. The daemon owns the security
        // policy and the locale, and a session worker no longer writes either,
        // so there is nothing left to merge — but the lock still keeps two
        // concurrent saves from interleaving. The lock file is intentionally
        // stable and retained.
        let lock_file = std::fs::File::options()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(store.paths().config_lock_file())?;
        lock_file.lock()?;

        let toml_str = toml::to_string(self)?;

        // Only the path is logged: the serialized TOML carries secrets
        // (api_key, signaling/manager tokens, session key) and would bypass the
        // per-field `Debug` redaction if printed in full.
        debug!("Saving config to: {}", config_file_path.display());
        // Replaced rather than truncated in place, so a failed save leaves the
        // previous configuration on disk instead of an empty or partial file —
        // every caller that reports failure relies on that. `Preserve` keeps the
        // file reachable by whichever role wrote it first: the daemon runs as
        // SYSTEM / root while a portable host runs as the desktop user, and both
        // read this same path.
        if self.user.password_reset_code.is_some() {
            crate::service::recovery::check_config_delivery(config_file_path).map_err(|_| {
                DeskError::new_custom_error(desk_utils::error::DeskErrorCode::PERMISSION_ERROR, "A private configuration file and directory outside the static directory are required")
            })?;
        }
        Ok(durable_atomic_write_with_status(
            config_file_path,
            toml_str.as_bytes(),
            FileMode::Preserve,
        )?)
    }
}

#[derive(Debug)]
pub struct SharedSettings(pub RwLock<Settings>);

impl SharedSettings {
    pub fn from(setting: Settings) -> Self {
        SharedSettings(RwLock::new(setting))
    }
}

impl Deref for SharedSettings {
    type Target = RwLock<Settings>;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn central_sections_are_file_only_and_host_environment_is_preserved() {
        let mut values = config::Map::new();
        for section in desk_signal::config::SECTION_NAMES
            .into_iter()
            .chain([desk_signal::config::SECRET_STORE_SECTION])
        {
            values.insert(section.to_owned(), config::Value::from("ignored"));
            values.insert(format!("{section}.enabled"), config::Value::from(true));
            values.insert(format!("{section}_enabled"), config::Value::from(true));
        }
        for key in [
            "user",
            "user.login_password_hash",
            "user_auth_revision",
            "user_password_reset_code",
        ] {
            values.insert(key.into(), config::Value::from("ignored"));
        }
        values.insert("system_port".into(), config::Value::from(8082));
        retain_host_environment(&mut values);
        assert_eq!(values.len(), 1);
        assert!(values.contains_key("system_port"));
    }

    #[test]
    fn config_owner_clears_abandoned_codes_only_after_handoff() {
        let dir = tempfile::tempdir().unwrap();
        let template = Settings::for_test_config(&dir.path().join("host.toml"));
        let args = template.args.clone();
        let first = Settings::open_host(&args).unwrap();
        let path = first.paths().config_file().to_owned();
        let file = std::fs::read_to_string(&path)
            .unwrap()
            .replace("[user]", "[user]\npassword_reset_code = '01234567'");
        std::fs::write(&path, file).unwrap();
        assert!(Settings::open_host(&args).is_err());
        assert_eq!(
            Settings::open_reader(&args)
                .unwrap()
                .user
                .password_reset_code
                .as_deref(),
            Some("01234567")
        );
        drop(first);
        let next = Settings::open_host(&args).unwrap();
        assert!(next.user.password_reset_code.is_none());
        assert!(
            !std::fs::read_to_string(path)
                .unwrap()
                .contains("password_reset_code")
        );
    }

    #[test]
    fn malformed_or_plaintext_account_fails_without_echo() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("host.toml");
        let settings = Settings::for_test_config(&path);
        for invalid in [
            "login_password = 'private-test-value'",
            "login_password_hash = 'private-test-value",
        ] {
            std::fs::write(&path, format!("[user]\n{invalid}")).unwrap();
            let error = Settings::open_reader(&settings.args).unwrap_err();
            assert!(!format!("{error:?}").contains("private-test-value"));
        }
    }

    /// Host overrides are read from `LAD_`-prefixed process variables.
    #[test]
    fn host_environment_reads_the_lad_prefix() {
        const NAME: &str = "LAD_HOST_ENVIRONMENT_PREFIX_PROBE";
        // SAFETY: the variable name is unique to this test and nothing else reads it.
        unsafe { std::env::set_var(NAME, "present") };
        let values = HostEnvironment.collect().unwrap();
        // SAFETY: as above.
        unsafe { std::env::remove_var(NAME) };
        assert_eq!(
            values
                .get("host_environment_prefix_probe")
                .map(|value| value.to_string()),
            Some("present".to_owned())
        );
    }

    fn settings_at(path: &std::path::Path, locale: &str) -> Settings {
        let mut settings = Settings::for_test_config(path);
        settings.system.locale = Some(locale.to_string());
        settings
    }

    /// A save writes what the caller holds, locale included. The daemon is the
    /// only writer of the locale now, so there is no second process whose stale
    /// copy this would have to defend against — the previous read-back-and-keep
    /// behaviour would instead make a genuine change silently not stick.
    #[test]
    fn a_save_persists_the_locale_it_carries() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config");
        settings_at(&path, "en-US").save().unwrap();

        let mut next = settings_at(&path, "zh-CN");
        next.log.log_level = "debug".to_string();
        next.save().unwrap();

        let loaded = Settings::load_readonly(&next.args).unwrap();
        assert_eq!(loaded.system.locale.as_deref(), Some("zh-CN"));
        assert_eq!(loaded.log.log_level, "debug");
    }

    /// STUN stopped being separately switchable, so configuration files written
    /// earlier still carry an `enable_stun` key. Loading one must ignore the
    /// stale key rather than fail — a rejected `[turn]` section would silently
    /// put the host back on default TURN settings.
    #[test]
    fn a_config_carrying_the_removed_stun_switch_still_loads() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config");
        std::fs::write(
            path.with_extension("toml"),
            r#"
[turn]
realm = "example.org"
enable_stun = false
enable_turn = false
"#,
        )
        .unwrap();

        let args = Args {
            config_file_path: Some(path.to_path_buf()),
            ..Args::default()
        };
        let loaded = Settings::load_readonly(&args).unwrap();

        assert_eq!(loaded.turn.realm, "example.org");
        assert!(
            !loaded.turn.enable_turn,
            "the switch that survived must still apply"
        );
    }

    /// The TURN switch decides whether a host relays, and it is read at startup,
    /// so a configuration that never mentions it has to land on "on".
    #[test]
    fn a_config_without_a_turn_section_enables_turn() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config");
        std::fs::write(path.with_extension("toml"), "[system]\nport = 8080\n").unwrap();

        let args = Args {
            config_file_path: Some(path.to_path_buf()),
            ..Args::default()
        };
        let loaded = Settings::load_readonly(&args).unwrap();

        assert!(loaded.turn.enable_turn);
    }

    #[test]
    fn computer_use_communication_handoff_survives_config_and_worker_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config");
        std::fs::write(
            path.with_extension("toml"),
            r#"
[computer_use]
revision = 7
enabled = true
communication_handoff = true
"#,
        )
        .unwrap();

        let args = Args {
            config_file_path: Some(path.to_path_buf()),
            ..Args::default()
        };
        let loaded = Settings::load_readonly(&args).unwrap();
        assert!(loaded.computer_use.communication_handoff_enabled());

        let worker_json = serde_json::to_string(&loaded).unwrap();
        let worker_settings = serde_json::from_str::<Settings>(&worker_json).unwrap();
        assert_eq!(worker_settings.computer_use.revision, 7);
        assert!(worker_settings.computer_use.communication_handoff_enabled());
    }

    /// Callers treat a failed `save` as "nothing changed" — the settings
    /// controllers report the error and leave the live values alone. That only
    /// holds if the file on disk is still the previous configuration rather
    /// than the empty file a truncating write would leave behind.
    #[test]
    fn a_failed_save_leaves_the_previous_configuration_on_disk() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;

            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("config");
            let committed = settings_at(&path, "en-US");
            committed.save().unwrap();
            let before = std::fs::read_to_string(path.with_extension("toml")).unwrap();

            // An unwritable directory stands in for the disk filling up: the
            // replacement cannot be created, so the save has to fail.
            std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o555)).unwrap();
            // Root ignores directory permissions, so the save would succeed and
            // the assertion below would prove nothing.
            let ignores_permissions = std::fs::File::create(dir.path().join("probe")).is_ok();

            let outcome = if ignores_permissions {
                None
            } else {
                let mut changed = settings_at(&path, "en-US");
                changed.log.log_level = "trace".to_string();
                Some(changed.save())
            };

            std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o755)).unwrap();

            if let Some(outcome) = outcome {
                assert!(
                    outcome.is_err(),
                    "an unwritable directory must fail the save"
                );
                assert_eq!(
                    std::fs::read_to_string(path.with_extension("toml")).unwrap(),
                    before,
                    "the configuration file must survive a failed save intact"
                );
            }
        }
    }

    #[test]
    fn ordinary_save_does_not_change_the_process_locale() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config");
        let committed = settings_at(&path, "en-US");
        committed.save().unwrap();
        crate::locale::set_global_locale("en-US").unwrap();

        let stale = settings_at(&path, "zh-CN");
        stale.save().unwrap();

        assert_eq!(crate::locale::current_locale(), "en-US");
    }
}

impl Settings {
    /// Reuse the persisted host secret so restarting does not invalidate logins.
    pub(crate) fn session_cookie_key(&self) -> actix_web::cookie::Key {
        self.system
            .session_secret_key
            .as_deref()
            .filter(|secret| secret.len() >= 32)
            .map(|secret| actix_web::cookie::Key::derive_from(secret.as_bytes()))
            .unwrap_or_else(actix_web::cookie::Key::generate)
    }
}

#[cfg(test)]
mod session_cookie_tests {
    use super::*;

    #[test]
    fn session_cookie_key_survives_reload_and_is_host_specific() {
        let mut settings = Settings::default();
        settings.system.session_secret_key = Some("a".repeat(64));
        let reloaded = settings.clone();
        assert_eq!(
            settings.session_cookie_key().master(),
            reloaded.session_cookie_key().master()
        );
        settings.system.session_secret_key = Some("b".repeat(64));
        assert_ne!(
            settings.session_cookie_key().master(),
            reloaded.session_cookie_key().master()
        );
        settings.system.session_secret_key = None;
        assert_ne!(
            settings.session_cookie_key().master(),
            settings.session_cookie_key().master()
        );
    }
}
