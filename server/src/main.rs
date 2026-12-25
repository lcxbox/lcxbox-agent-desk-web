use clap::Parser as _;
use desk_utils::host_data_paths::HostDataPaths;
use lcxbox_agent_desk_server::model::settings::{Args, StartupMode};
use std::path::PathBuf;

/// Parse startup and service management arguments together before dispatch.
#[derive(clap::Parser, Debug, Default)]
#[command(version, about, long_about = None)]
struct ServerArgs {
    #[command(flatten)]
    startup: Args,

    /// Install the OS system service (requires elevation)
    #[cfg(any(target_os = "windows", target_os = "linux"))]
    #[arg(long)]
    install_service: bool,

    /// Uninstall the OS system service (requires elevation)
    #[cfg(any(target_os = "windows", target_os = "linux"))]
    #[arg(long)]
    uninstall_service: bool,

    /// Update the installed Windows service in place with this build
    /// (requires elevation). Keeps its directory and config; restores the
    /// previous build if the new one does not start.
    #[cfg(target_os = "windows")]
    #[arg(long)]
    update_service: bool,

    /// Target installation directory for --install-service
    #[cfg(any(target_os = "windows", target_os = "linux"))]
    #[arg(long)]
    install_path: Option<String>,

    /// Also stage the LcxboxVirtualDisplay IDD driver during
    /// `--install-service`. Ignored unless `--install-service` is set.
    #[cfg(any(target_os = "windows", target_os = "linux"))]
    #[arg(long)]
    install_idd_driver: bool,
}

/// Offline OpenAPI dump command. Parsed only when `argv[1]` is exactly
/// `dump-openapi`, before server startup or any infrastructure setup.
#[derive(clap::Parser, Debug)]
struct DumpOpenapiCli {
    /// Output path for the generated `openapi.json`.
    #[arg(long, default_value = "openapi.json")]
    out: String,
}

/// Manage Chrome Native Messaging host manifest registration.
#[derive(clap::Parser, Debug)]
struct BrowserHostCli {
    #[command(subcommand)]
    command: BrowserHostCommand,
}

#[derive(clap::Subcommand, Debug)]
enum BrowserHostCommand {
    /// Register the current executable as a Chrome Native Messaging host.
    Register,
    /// Print Native Messaging host registration status as JSON.
    Status,
    /// Remove the Native Messaging host registration.
    Uninstall,
    /// Print (and sync if bundled) the local browser extension directory path.
    ExtensionPath {
        /// Print the expected user extension directory without syncing or requiring it to exist.
        #[arg(long)]
        print_only: bool,
    },
}

/// One-shot local remote-access controls. These commands only talk to the
/// daemon's authenticated native endpoint; they never start HTTP/signaling.
#[derive(clap::Parser, Debug)]
struct AccessCli {
    /// Config path used to locate the daemon's native control endpoint.
    #[arg(short, long)]
    config_file_path: Option<PathBuf>,

    #[command(subcommand)]
    command: AccessCommand,
}

#[derive(clap::Subcommand, Debug)]
enum AccessCommand {
    /// Print the durable local remote-access state as JSON.
    Status,
    /// Disconnect every current remote session and lock new admissions.
    Lock,
    /// Unlock after local OS elevation. Defaults to the current state version.
    Unlock {
        #[arg(long)]
        expected_version: Option<u64>,
    },
    /// Disconnect one current remote session without locking the host.
    Disconnect { connection_id: String },
}

fn run_access_cli(cli: AccessCli) -> anyhow::Result<()> {
    use lcxbox_agent_desk_server::daemon::local_access_control::HostAccessControlAction;
    use lcxbox_agent_desk_server::daemon::local_access_control_transport::{
        endpoint_for_paths, execute_native, query_native,
    };

    let paths = HostDataPaths::resolve_current(cli.config_file_path.as_deref())?;
    let endpoint = endpoint_for_paths(&paths);
    actix_web::rt::System::new().block_on(async move {
        if matches!(cli.command, AccessCommand::Status) {
            let status = match query_native(&endpoint).await {
                Ok(status) => status,
                Err(_) => {
                    let state = lcxbox_agent_desk_server::daemon::remote_access::RemoteAccessStateStore::new(
                        paths.remote_access_state_file().to_path_buf(),
                    )
                    .load_read_only();
                    (&state).into()
                }
            };
            println!("{}", serde_json::to_string_pretty(&status)?);
            return Ok(());
        }

        let action = match cli.command {
            AccessCommand::Status => unreachable!(),
            AccessCommand::Lock => {
                confirm_cli_lock()?;
                HostAccessControlAction::LockAll
            }
            AccessCommand::Unlock { expected_version } => {
                let expected_version = match expected_version {
                    Some(version) => version,
                    None => query_native(&endpoint).await?.state_version,
                };
                HostAccessControlAction::Unlock { expected_version }
            }
            AccessCommand::Disconnect { connection_id } => {
                HostAccessControlAction::DisconnectConnection { connection_id }
            }
        };
        let result = execute_native(&endpoint, uuid::Uuid::new_v4().to_string(), action).await?;
        println!("{}", serde_json::to_string_pretty(&result)?);
        Ok(())
    })
}

fn confirm_cli_lock() -> anyhow::Result<()> {
    use std::io::{IsTerminal as _, Write as _};

    if !std::io::stdin().is_terminal() {
        anyhow::bail!("access lock requires an interactive local terminal");
    }
    eprint!("Disconnect all remote sessions and lock new remote access? [y/N] ");
    std::io::stderr().flush()?;
    let mut answer = String::new();
    std::io::stdin().read_line(&mut answer)?;
    if !matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
        anyhow::bail!("lock cancelled");
    }
    Ok(())
}

fn main() {
    // Before anything else: the sandbox child's stdout carries only its frame.
    if let Some(code) = desk_utils::process_sandbox::run_child_if_requested(&[
        desk_document_conversion::sandbox::SERVICE,
    ]) {
        std::process::exit(code);
    }
    // The Windows command-sandbox launcher keeps the full 32-bit exit code.
    #[cfg(windows)]
    if let Some(code) = lcxbox_agent_desk_server::exec_sandbox_launcher::run_if_requested() {
        std::process::exit(code);
    }
    #[cfg(windows)]
    if let Some(code) = lcxbox_agent_desk_server::windows_application_host::run_if_requested() {
        std::process::exit(code);
    }
    // This private launcher is entered before clap, logging, settings, or any
    // network/runtime initialization. Its stdin/stdout are a bounded binary
    // control pipe owned by the root ServiceDaemon; argv never carries the
    // approved command, environment, or credentials.
    #[cfg(target_os = "linux")]
    {
        let mut launcher_args = std::env::args_os();
        let _program = launcher_args.next();
        if launcher_args.next().as_deref() == Some(std::ffi::OsStr::new("exec-pty-launcher"))
            && launcher_args.next().is_none()
        {
            let code = lcxbox_agent_desk_server::daemon::linux_exec_pty::run_launcher_mode();
            std::process::exit(code);
        }
    }

    #[cfg(target_os = "linux")]
    if std::env::args().nth(1).as_deref() == Some("ai-input-control") {
        if let Err(error) = lcxbox_agent_desk_server::worker::agent::run_linux_input_control_cli() {
            eprintln!("ai-input-control: {error}");
            std::process::exit(1);
        }
        return;
    }

    {
        use lcxbox_agent_desk_server::worker::agent::browser_extension_bridge::{
            native_host, native_manifest,
        };
        let expected_origin = format!(
            "chrome-extension://{}/",
            native_manifest::DEFAULT_EXTENSION_ID
        );
        let mut args = std::env::args().skip(1);
        let first = args.next();
        if first.as_deref() == Some("browser-native-host")
            || first.as_deref() == Some(expected_origin.as_str())
            || args.any(|arg| arg == expected_origin)
        {
            std::process::exit(native_host::run());
        }
    }

    if std::env::args().nth(1).as_deref() == Some("browser-host") {
        use lcxbox_agent_desk_server::worker::agent::browser_extension_bridge::{
            bundled_extension, native_manifest,
        };
        let cli = BrowserHostCli::parse_from(std::env::args().skip(1));
        match cli.command {
            BrowserHostCommand::Register => match native_manifest::register_current_executable() {
                Ok(paths) => {
                    for path in paths {
                        println!("{}", path.display());
                    }
                    if let Err(error) = bundled_extension::sync_for_current_user() {
                        eprintln!("browser-host register: bundled extension sync skipped: {error}");
                    }
                }
                Err(error) => {
                    eprintln!("browser-host register: {error}");
                    std::process::exit(1);
                }
            },
            BrowserHostCommand::Status => match native_manifest::status() {
                Ok(statuses) => match serde_json::to_string_pretty(&statuses) {
                    Ok(json) => println!("{json}"),
                    Err(error) => {
                        eprintln!("browser-host status: {error}");
                        std::process::exit(1);
                    }
                },
                Err(error) => {
                    eprintln!("browser-host status: {error}");
                    std::process::exit(1);
                }
            },
            BrowserHostCommand::Uninstall => match native_manifest::uninstall() {
                Ok(removed) => println!("removed {removed} registration entry(s)"),
                Err(error) => {
                    eprintln!("browser-host uninstall: {error}");
                    std::process::exit(1);
                }
            },
            BrowserHostCommand::ExtensionPath { print_only } => {
                match bundled_extension::resolve_or_sync_extension_path(print_only) {
                    Ok(path) => println!("{}", path.display()),
                    Err(error) => {
                        eprintln!("browser-host extension-path: {error}");
                        std::process::exit(1);
                    }
                }
            }
        }
        return;
    }

    if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("reset-password")) {
        #[derive(clap::Parser)]
        #[command(about = "Reset this running host's login password from a local terminal")]
        struct ResetPasswordCli {
            #[arg(short, long)]
            config_file_path: Option<PathBuf>,
        }
        let cli = ResetPasswordCli::parse_from(std::env::args_os().skip(1));
        if let Err(error) =
            lcxbox_agent_desk_server::service::recovery::native::run(cli.config_file_path)
        {
            eprintln!("reset-password: {error:#}");
            std::process::exit(1);
        }
        return;
    }

    // Handle local access control before startup parsing or server initialization.
    if std::env::args().nth(1).as_deref() == Some("access") {
        let cli = AccessCli::parse_from(std::env::args().skip(1));
        if let Err(error) = run_access_cli(cli) {
            eprintln!("access: {error:#}");
            std::process::exit(1);
        }
        return;
    }

    // Offline OpenAPI dump: handled first, on every platform, before any other
    // argv parsing or startup. Gated on an exact `argv[1] == "dump-openapi"`
    // match so it never interferes with `--startup-mode` / `--pipe` / Windows
    // service flags. `parse_from(args().skip(1))` makes `dump-openapi` occupy
    // clap's ignored bin-name slot, leaving only `--out` to parse.
    if std::env::args().nth(1).as_deref() == Some("dump-openapi") {
        let cli = DumpOpenapiCli::parse_from(std::env::args().skip(1));
        let spec = lcxbox_agent_desk_server::build_openapi();
        match spec.to_json() {
            Ok(json) => {
                if let Err(e) = std::fs::write(&cli.out, json) {
                    eprintln!("dump-openapi: failed to write {}: {e}", cli.out);
                    std::process::exit(1);
                }
                eprintln!("Wrote OpenAPI spec to {}", cli.out);
            }
            Err(e) => {
                eprintln!("dump-openapi: failed to serialize spec: {e}");
                std::process::exit(1);
            }
        }
        return;
    }

    let server_args = ServerArgs::parse();
    // Handle one-shot service management flags before entering any startup mode.
    // Use plain println!/eprintln! — no logging framework is initialised yet.
    #[cfg(target_os = "windows")]
    {
        if server_args.install_service {
            use lcxbox_agent_desk_server::daemon::windows_service::{
                default_install_dir, install_service,
            };
            let default_dir = default_install_dir();
            let dir = server_args.install_path.as_deref().unwrap_or(&default_dir);
            if let Err(e) = install_service(
                dir,
                server_args.install_idd_driver,
                server_args.startup.config_file_path.as_deref(),
            ) {
                eprintln!("Failed to install service: {e}");
                std::process::exit(1);
            }
            println!("Service installed successfully");
            return;
        }
        if server_args.update_service {
            use lcxbox_agent_desk_server::daemon::windows_service::update_service;
            if let Err(e) = update_service(
                server_args.install_path.as_deref(),
                server_args.install_idd_driver,
                server_args.startup.config_file_path.as_deref(),
            ) {
                eprintln!("Failed to update service: {e}");
                std::process::exit(1);
            }
            return;
        }
        if server_args.uninstall_service {
            use lcxbox_agent_desk_server::daemon::windows_service::uninstall_service;
            if let Err(e) = uninstall_service() {
                eprintln!("Failed to uninstall service: {e}");
                std::process::exit(1);
            }
            println!("Service uninstalled successfully");
            // Best effort: the uninstalling user's sandbox labels. Labels of
            // other users are revoked by their own workers or stay until
            // those users run the revocation themselves.
            let (revoked, in_use) =
                lcxbox_agent_desk_server::exec_sandbox_launcher::revoke_current_user_labels();
            if revoked + in_use > 0 {
                println!("Revoked {revoked} command sandbox label(s); {in_use} still in use");
            }
            return;
        }
    }

    #[cfg(target_os = "linux")]
    {
        if server_args.install_service {
            use lcxbox_agent_desk_server::daemon::linux_service::install_service;
            let default_dir =
                lcxbox_agent_desk_server::daemon::windows_service::default_install_dir();
            let dir = server_args.install_path.as_deref().unwrap_or(&default_dir);
            if server_args.install_idd_driver {
                eprintln!("--install-idd-driver is unsupported on Linux");
                std::process::exit(2);
            }
            if let Err(error) =
                install_service(dir, server_args.startup.config_file_path.as_deref())
            {
                eprintln!("Failed to install service: {error}");
                std::process::exit(linux_service_exit_code(error.as_ref()));
            }
            println!("Service installed successfully");
            return;
        }
        if server_args.uninstall_service {
            if let Err(error) = lcxbox_agent_desk_server::daemon::linux_service::uninstall_service()
            {
                eprintln!("Failed to uninstall service: {error}");
                std::process::exit(linux_service_exit_code(error.as_ref()));
            }
            println!("Service uninstalled successfully");
            return;
        }
    }

    let args = server_args.startup;

    match args.startup_mode {
        StartupMode::Default | StartupMode::Signaling | StartupMode::DeskServer => {
            // telemetry::init_telemetry() inside run() owns all logging for this path.
            // Do NOT initialise any logger here — it would conflict.
            // The embedded signal polls on the system thread; a Windows main
            // thread has only 1 MiB of stack.
            let exit_code = lcxbox_agent_desk_server::daemon::run_daemon_system(|| {
                lcxbox_agent_desk_server::daemon::run_actix_system(async {
                    match lcxbox_agent_desk_server::run().await {
                        Ok((server, _telemetry_guard)) => {
                            // Hold _telemetry_guard until server.await completes;
                            // dropping earlier closes the non-blocking log writer
                            // thread and silently discards all subsequent lines.
                            let result = server.await;
                            desk_signal::model_metrics::runtime::shutdown().await;
                            if let Err(e) = result {
                                eprintln!("Server error: {e}");
                                1
                            } else {
                                0
                            }
                        }
                        Err(e) => {
                            eprintln!("Failed to start server: {e}");
                            1
                        }
                    }
                })
            });
            std::process::exit(exit_code);
        }
        StartupMode::ServiceDaemon => {
            if let Err(e) = lcxbox_agent_desk_server::daemon::run_service_daemon(args) {
                eprintln!("ServiceDaemon failed: {e}");
                std::process::exit(1);
            }
        }
        StartupMode::SessionWorker => {
            let pipe_name = args.pipe.clone().unwrap_or_else(|| {
                eprintln!("--pipe argument is required for SessionWorker mode");
                std::process::exit(1);
            });
            if let Err(e) = lcxbox_agent_desk_server::worker::run_session_worker(args, &pipe_name) {
                eprintln!("SessionWorker failed: {e}");
                std::process::exit(1);
            }
        }
    }
}

#[cfg(target_os = "linux")]
fn linux_service_exit_code(error: &(dyn std::error::Error + 'static)) -> i32 {
    if error.is::<lcxbox_agent_desk_server::daemon::linux_service::ServiceOperationBusy>() {
        lcxbox_agent_desk_server::daemon::linux_service::SERVICE_OPERATION_BUSY_EXIT_CODE
    } else {
        1
    }
}

#[cfg(test)]
mod tests {
    use super::ServerArgs;
    use super::{AccessCli, AccessCommand, DumpOpenapiCli};
    use clap::Parser as _;

    /// Mirrors the gate in `main`: only an exact `dump-openapi` first argument
    /// (after the program name) enters the offline-dump branch.
    fn is_dump_invocation(argv: &[&str]) -> bool {
        argv.get(1).copied() == Some("dump-openapi")
    }

    // `parse_from` treats the first element as the (ignored) bin-name slot, so
    // these mirror the real `parse_from(std::env::args().skip(1))` call.
    #[test]
    fn dump_cli_defaults_out_to_openapi_json() {
        let cli = DumpOpenapiCli::parse_from(["dump-openapi"]);
        assert_eq!(cli.out, "openapi.json");
    }

    #[test]
    fn dump_cli_accepts_explicit_out() {
        let cli = DumpOpenapiCli::parse_from(["dump-openapi", "--out", "foo.json"]);
        assert_eq!(cli.out, "foo.json");
    }

    #[test]
    fn startup_rejects_removed_mode_and_lists_only_supported_modes() {
        use clap::CommandFactory;
        for args in [["--startup-mode", "mcp-stdio"], ["-s", "unknown"]] {
            let error = ServerArgs::try_parse_from(["server", args[0], args[1]]).unwrap_err();
            assert_eq!(error.kind(), clap::error::ErrorKind::InvalidValue);
        }
        let help = ServerArgs::command().render_long_help().to_string();
        assert!(!help.contains("mcp-stdio"));
        for name in [
            "default",
            "signaling",
            "desk-server",
            "service-daemon",
            "session-worker",
        ] {
            assert!(help.contains(name));
            assert_eq!(
                ServerArgs::try_parse_from(["server", "--startup-mode", name])
                    .unwrap()
                    .startup
                    .startup_mode
                    .as_ref(),
                name
            );
        }
    }

    #[test]
    fn dump_cli_rejects_unknown_flag() {
        assert!(DumpOpenapiCli::try_parse_from(["dump-openapi", "--nope"]).is_err());
    }

    #[test]
    fn legacy_argv_does_not_enter_dump_branch() {
        assert!(!is_dump_invocation(&[
            "server",
            "--startup-mode",
            "session-worker",
            "--pipe",
            "p",
        ]));
        assert!(!is_dump_invocation(&["server", "--install-service"]));
        assert!(is_dump_invocation(&["server", "dump-openapi"]));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_service_install_requires_no_experimental_opt_in() {
        let cli = ServerArgs::try_parse_from(["server", "--install-service"]).unwrap();
        assert!(cli.install_service);
    }

    #[test]
    fn access_cli_parses_all_commands_strictly() {
        let cli = AccessCli::try_parse_from(["access", "lock"]).unwrap();
        assert!(matches!(cli.command, AccessCommand::Lock));

        let cli = AccessCli::try_parse_from([
            "access",
            "--config-file-path",
            "state/config",
            "unlock",
            "--expected-version",
            "7",
        ])
        .unwrap();
        assert!(matches!(
            cli.command,
            AccessCommand::Unlock {
                expected_version: Some(7)
            }
        ));

        let cli = AccessCli::try_parse_from(["access", "disconnect", "peer-1"]).unwrap();
        assert!(matches!(
            cli.command,
            AccessCommand::Disconnect { connection_id } if connection_id == "peer-1"
        ));
        assert!(AccessCli::try_parse_from(["access", "--unknown"]).is_err());
    }
}
