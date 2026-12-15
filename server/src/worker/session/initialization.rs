//! Worker-local initialization after the daemon handshake.
use super::*;

pub(super) async fn settings(
    init: &WorkerInitPayload,
    event_tx: &dyn EventSender<WorkerToService>,
) -> Result<Settings, Box<dyn std::error::Error>> {
    let settings = match serde_json::from_str::<Settings>(&init.config_json) {
        Ok(mut s) => {
            #[cfg(windows)]
            crate::worker::exec_sandbox::set_idle_minutes(
                s.ai_policy.windows_sandbox_label_idle_minutes(),
            );
            // Args is #[serde(skip)] so it defaults to Args::default() after
            // deserialization. SessionWorker always acts as a pure desk server,
            // so set the mode explicitly to satisfy DeskServer-specific checks
            // (e.g. TURN ICE server inclusion in signaling.rs).
            s.args.startup_mode = StartupMode::DeskServer;
            s.desk.enable_d3d_debug = s.enable_d3d_debug.unwrap_or(s.desk.enable_d3d_debug);
            s
        }
        Err(e) => {
            error!("Failed to parse config from Init payload: {}", e);
            let err_msg = WorkerToService::Error(desk_ipc_protocol::message::ErrorPayload {
                code: -1,
                message: format!("Failed to parse config: {}", e),
                recoverable: false,
                connection_id: None,
            });
            let _ = event_tx.send(err_msg).await;
            return Err(Box::new(e));
        }
    };
    Ok(settings)
}

pub(super) async fn data_directory(
    init_payload: &WorkerInitPayload,
    worker_profile: WorkerProfile,
    _shared_broker: bool,
) -> Option<std::path::PathBuf> {
    let worker_data_dir = init_payload
        .data_dir
        .as_deref()
        .map(std::path::PathBuf::from);
    #[cfg(windows)]
    let worker_data_dir = if worker_profile == WorkerProfile::SessionUser && !_shared_broker {
        if let Some(configured) = worker_data_dir {
            match tokio::task::spawn_blocking(move || {
                super::windows_user_paths::prepare(&configured)
            })
            .await
            {
                Ok(Ok(path)) => Some(path),
                _ => {
                    warn!(
                        "Private user-worker storage is unavailable; user data capabilities remain unavailable"
                    );
                    None
                }
            }
        } else {
            None
        }
    } else {
        worker_data_dir
    };
    #[cfg(unix)]
    let worker_data_dir = match worker_data_dir {
        Some(configured) if worker_profile == WorkerProfile::SessionUser => {
            match tokio::task::spawn_blocking(move || {
                super::unix_user_paths::prepare(&configured).map(|()| configured)
            })
            .await
            {
                Ok(Ok(path)) => Some(path),
                _ => {
                    warn!(
                        "Private user-worker storage is unavailable; user data capabilities remain unavailable"
                    );
                    None
                }
            }
        }
        other => other,
    };

    worker_data_dir
}

pub(super) fn set_locale(settings: &Settings) {
    let worker_locale = settings
        .system
        .locale
        .as_deref()
        .unwrap_or(crate::locale::DEFAULT_LOCALE);
    if let Err(error) = crate::locale::set_global_locale(worker_locale) {
        warn!(
            "Worker Init contained invalid locale {worker_locale:?}: {error}; using {}",
            crate::locale::DEFAULT_LOCALE
        );
        let _ = crate::locale::set_global_locale(crate::locale::DEFAULT_LOCALE);
    }
}
