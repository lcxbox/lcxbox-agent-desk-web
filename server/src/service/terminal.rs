use crate::model::security_approval::{SecurityPermissionType, check_security_permission};
use crate::service::signaling::{DeskSession, DeskSessionMessage};
use bytestring::ByteString;
use desk_signal_facade::model::signal::{PeerSignalingSender, SignalingModel, SignalingType};
use desk_signal_facade::model::terminal::{
    StartTerminalSession, TerminalInputData, TerminalOutputData, TerminalResizeData,
};
use desk_utils::error::DeskErrorCode;
use portable_pty::{Child, CommandBuilder, MasterPty, PtySize, native_pty_system};
use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use actix_web::web;
use desk_signal_facade::model::terminal::TerminalList;
use regex::Regex;

use crate::{error::DeskError, model::settings::SharedSettings};

/// Inner function to fetch terminal list based on provided shell names and regex patterns
pub async fn inner_fetch_terminal_list(
    settings: web::Data<SharedSettings>,
    shell_list: &[&'static str],
    shell_regexe_list: &[&'static str],
) -> Result<TerminalList, DeskError> {
    let shell_list = shell_list.to_owned();
    let shell_regexe_list = shell_regexe_list.to_owned();
    let terminal_list = tokio::task::spawn_blocking(move || -> Result<_, DeskError> {
        let mut terminal_list = Vec::<Vec<String>>::new();

        for shell in shell_list {
            if let Ok(path) = which::which(shell) {
                terminal_list.push(vec![path.to_string_lossy().into_owned()]);
            }
        }

        for regex in shell_regexe_list {
            if let Ok(paths) = which::which_re(Regex::new(regex)?) {
                for path in paths {
                    terminal_list.push(vec![path.to_string_lossy().into_owned()]);
                }
            }
        }

        Ok(terminal_list)
    })
    .await??;
    let settings = &settings.read().await.terminal;
    Ok(terminal_list_from_commands(
        terminal_list,
        settings.current_terminal.as_deref(),
    ))
}

fn terminal_list_from_commands(
    mut commands: Vec<Vec<String>>,
    current_terminal: Option<&[String]>,
) -> TerminalList {
    // Repeated PATH directories and overlapping probes can return the same
    // command more than once. Preserve first-occurrence order and distinct
    // executable paths or arguments, including separate virtual environments.
    let mut seen = HashSet::new();
    commands.retain(|command| seen.insert(command.clone()));

    // Resolve the saved command only after deduplication changes the indices.
    let current = current_terminal
        .and_then(|saved| commands.iter().position(|command| command == saved))
        .unwrap_or(0);

    TerminalList { commands, current }
}

/// Fetches the list of available terminals on a Windows
/// see alse: https://github.com/microsoft/vscode/blob/main/src/vs/platform/terminal/node/windowsShellHelper.ts
#[cfg(target_os = "windows")]
pub async fn fetch_terminal_list(
    settings: web::Data<SharedSettings>,
) -> Result<TerminalList, DeskError> {
    let shell_list = [
        "cmd",
        "pwsh",
        "powershell",
        "bash",
        "wsl",
        "WindowsTerminal",
        "node",
        "julia",
    ];
    let shell_regexe_list = [r"python(\d(\.\d{0,2})?)?\.exe"];
    inner_fetch_terminal_list(settings, &shell_list, &shell_regexe_list).await
}

#[cfg(not(target_os = "windows"))]
pub async fn fetch_terminal_list(
    settings: web::Data<SharedSettings>,
) -> Result<TerminalList, DeskError> {
    let shell_list = ["bash", "csh", "fish", "ksh", "sh", "zsh", "pwsh"];
    let shell_regexe_list = [r"python(\d(\.\d{0,2})?)?"];
    inner_fetch_terminal_list(settings, &shell_list, &shell_regexe_list).await
}

static NEXT_TERMINAL_INSTANCE_ID: AtomicU64 = AtomicU64::new(1);

/// Incremental UTF-8 decoder that buffers trailing incomplete multibyte code
/// points across PTY `read()` boundaries so CJK/emoji characters never split
/// into replacement characters.
struct Utf8StreamDecoder {
    pending: Vec<u8>,
}

impl Utf8StreamDecoder {
    fn new() -> Self {
        Self {
            pending: Vec::with_capacity(4),
        }
    }

    fn push(&mut self, chunk: &[u8]) -> String {
        self.pending.extend_from_slice(chunk);
        let mut out = String::new();
        loop {
            match std::str::from_utf8(&self.pending) {
                Ok(valid) => {
                    out.push_str(valid);
                    self.pending.clear();
                    break;
                }
                Err(error) => {
                    let valid_up_to = error.valid_up_to();
                    if valid_up_to > 0 {
                        // Safe because `from_utf8` verified the prefix.
                        let valid =
                            std::str::from_utf8(&self.pending[..valid_up_to]).unwrap_or_default();
                        out.push_str(valid);
                    }
                    match error.error_len() {
                        Some(invalid_len) => {
                            out.push('\u{FFFD}');
                            self.pending.drain(..valid_up_to + invalid_len);
                        }
                        None => {
                            self.pending.drain(..valid_up_to);
                            break;
                        }
                    }
                }
            }
        }
        out
    }

    fn finish(&mut self) -> String {
        if self.pending.is_empty() {
            return String::new();
        }
        let flushed = String::from_utf8_lossy(&self.pending).into_owned();
        self.pending.clear();
        flushed
    }
}

/// Running terminal model
pub struct RunningTerminal {
    pub instance_id: u64,
    pub replaced: Arc<AtomicBool>,
    pub master: Box<dyn MasterPty + Send>,
    pub child: Arc<std::sync::Mutex<Box<dyn Child + Send + Sync>>>,
    pub writer: Box<dyn Write + Send>,
}

fn terminate_terminal(terminal: RunningTerminal) {
    terminal.replaced.store(true, Ordering::Release);
    let child_arc = terminal.child.clone();
    drop(terminal);
    if let Ok(mut child) = child_arc.lock() {
        if let Some(pid) = child.process_id() {
            force_kill_terminal_process(pid);
        }
        let _ = child.kill();
    }
}

fn remove_terminal_if_instance(
    map: &std::sync::Mutex<HashMap<String, RunningTerminal>>,
    connection_id: &str,
    instance_id: u64,
) -> Option<RunningTerminal> {
    let mut guard = map.lock().ok()?;
    if guard
        .get(connection_id)
        .is_some_and(|entry| entry.instance_id == instance_id)
    {
        guard.remove(connection_id)
    } else {
        None
    }
}

/// Helper function to kill a terminal process and all its descendants grouped by OS session ID.
pub fn force_kill_terminal_process(root_pid: u32) {
    let mut sys = sysinfo::System::new();
    sys.refresh_processes(sysinfo::ProcessesToUpdate::All, true);
    let target_sid = sysinfo::Pid::from_u32(root_pid);
    for (pid, proc) in sys.processes() {
        if proc.session_id() == Some(target_sid) {
            let result = proc.kill();
            log::info!(
                "Try to kill process, os_session_id={}, pid={}, result={}",
                target_sid.as_u32(),
                pid.as_u32(),
                result
            );
        }
    }
}

pub async fn handle_manager_terminal_start(
    desk_session: &mut DeskSession,
    signaling_model: &SignalingModel,
) -> Result<(), DeskError> {
    let from_connection_id = signaling_model.check_and_get_from_connection_id()?;

    // Value and stamp together: the answer is filed under the same reading of
    // the policy it was decided from.
    let terminal = desk_session
        .policy
        .capability(SecurityPermissionType::Terminal);
    let allow_terminal = desk_session
        .effective_permission(from_connection_id, terminal.permission, |c| {
            c.allow_terminal
        })
        .await;
    // Capped grant / code-session: honor the prompt but never persist it to the
    // owner's global allow_terminal.
    let suppress_remember = desk_session
        .connection_ceilings
        .get(from_connection_id)
        .await
        .is_some();
    let approved = check_security_permission(
        &desk_session.policy,
        &desk_session.host_control_hub,
        allow_terminal,
        terminal.generation,
        SecurityPermissionType::Terminal,
        Some(from_connection_id.to_string()),
        suppress_remember,
    )
    .await;

    if !approved {
        desk_session
            .session
            .send_error(
                &signaling_model.request_id,
                SignalingType::TerminalStarted,
                Some(from_connection_id.to_string()),
                DeskErrorCode::PERMISSION_ERROR,
                "Terminal access denied by security settings or user",
            )
            .await?;
        return Ok(());
    }

    // The from_connection_id IS the terminal_connection_id generated by the controller.
    let start_terminal_session = signaling_model.get_data::<StartTerminalSession>()?;
    let command = start_terminal_session.command;
    if command.is_empty() {
        return DeskError::custom_error(DeskErrorCode::INVALID_PARAMS, "Missing command");
    }

    let terminal_command_list: Vec<&str> = command.split(",").collect();
    let execute_file_path = terminal_command_list[0];
    let args_list = &terminal_command_list[1..];

    // Kill any existing terminal for this connection before starting its replacement
    // so the old monitor/reader cannot linger or collide with the new instance.
    let previous = desk_session
        .terminal_map
        .lock()
        .ok()
        .and_then(|mut map| map.remove(from_connection_id));
    if let Some(old_terminal) = previous {
        terminate_terminal(old_terminal);
    }

    let instance_id = NEXT_TERMINAL_INSTANCE_ID.fetch_add(1, Ordering::Relaxed);
    let replaced = Arc::new(AtomicBool::new(false));
    let terminal_map = Arc::clone(&desk_session.terminal_map);

    // PTY setup
    let pty_system = native_pty_system();
    let pair = pty_system.openpty(PtySize {
        rows: 24,
        cols: 80,
        pixel_width: 0,
        pixel_height: 0,
    })?;

    let mut cmd = CommandBuilder::new(execute_file_path);
    cmd.args(args_list);
    if cfg!(unix) {
        cmd.env("TERM", "xterm-256color");
    }

    let child = pair.slave.spawn_command(cmd)?;

    // Wrap child in Arc<Mutex> for shared access
    let child = Arc::new(std::sync::Mutex::new(child));
    let child_clone = child.clone();

    // Spawn reader
    let mut reader = pair.master.try_clone_reader()?;
    let writer = pair.master.take_writer()?;
    if let Ok(mut map) = terminal_map.lock() {
        map.insert(
            from_connection_id.to_owned(),
            RunningTerminal {
                instance_id,
                replaced: Arc::clone(&replaced),
                master: pair.master,
                child,
                writer,
            },
        );
    }

    let session_sender = desk_session.session.clone();
    let terminal_connection_id = from_connection_id.to_owned();
    crate::worker::agent::terminal_reference_store::reset_terminal(&terminal_connection_id);

    // Monitor task for process exit (using tokio::spawn for coroutine)
    let monitor_sender = desk_session.session.clone();
    let monitor_connection_id = from_connection_id.to_owned();
    let monitor_replaced = Arc::clone(&replaced);
    let monitor_map = Arc::clone(&terminal_map);
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_millis(100)).await;
            if monitor_replaced.load(Ordering::Acquire) {
                break;
            }
            let exited = {
                if let Ok(mut child) = child_clone.lock() {
                    match child.try_wait() {
                        Ok(Some(_)) => true,
                        Ok(None) => false,
                        Err(e) => {
                            log::warn!("Failed to wait child: {}", e);
                            true // Assume exited on error
                        }
                    }
                } else {
                    true // Poisioned mutex
                }
            };

            if exited {
                // Free PTY master/writer FDs only if this exact instance is still
                // registered, so exiting an old shell never deletes a replacement.
                let removed =
                    remove_terminal_if_instance(&monitor_map, &monitor_connection_id, instance_id);
                drop(removed);
                if monitor_replaced.load(Ordering::Acquire) {
                    break;
                }
                log::info!(
                    "Process exited, sending TerminalClosed to {}",
                    monitor_connection_id
                );
                let model = SignalingModel::new_request::<()>(
                    SignalingType::TerminalClosed,
                    Some(monitor_connection_id.to_string()),
                    None,
                );
                if let Ok(model) = model
                    && let Ok(text) = serde_json::to_string(&model)
                    && let Err(e) = monitor_sender
                        .sender
                        .send(DeskSessionMessage::Text(ByteString::from(text)))
                {
                    log::warn!(
                        "Failed to send TerminalClosed to {}: {}",
                        monitor_connection_id,
                        e
                    );
                }
                break;
            }
        }
    });

    let reader_replaced = Arc::clone(&replaced);
    std::thread::spawn(move || {
        let mut buf = [0u8; 1024];
        let mut decoder = Utf8StreamDecoder::new();
        loop {
            match reader.read(&mut buf) {
                Ok(n) => {
                    if n == 0 {
                        let tail = decoder.finish();
                        if !tail.is_empty() && !reader_replaced.load(Ordering::Acquire) {
                            let agent_object_ref =
                                crate::worker::agent::terminal_reference_store::append_and_issue(
                                    &terminal_connection_id,
                                    &tail,
                                )
                                .ok();
                            let data = TerminalOutputData {
                                content: tail,
                                agent_object_ref,
                            };
                            if let Ok(model) = SignalingModel::new_request(
                                SignalingType::TerminalOutputProduced,
                                Some(terminal_connection_id.to_owned()),
                                Some(&data),
                            ) && let Ok(text) = serde_json::to_string(&model)
                            {
                                let _ = session_sender
                                    .sender
                                    .send(DeskSessionMessage::Text(ByteString::from(text)));
                            }
                        }
                        break;
                    }
                    if reader_replaced.load(Ordering::Acquire) {
                        break;
                    }
                    let content = decoder.push(&buf[..n]);
                    if content.is_empty() {
                        continue;
                    }
                    let agent_object_ref =
                        crate::worker::agent::terminal_reference_store::append_and_issue(
                            &terminal_connection_id,
                            &content,
                        )
                        .ok();
                    let data = TerminalOutputData {
                        content,
                        agent_object_ref,
                    };
                    let model = SignalingModel::new_request(
                        SignalingType::TerminalOutputProduced,
                        Some(terminal_connection_id.to_owned()),
                        Some(&data),
                    );
                    if let Ok(model) = model
                        && let Ok(text) = serde_json::to_string(&model)
                    {
                        let _ = session_sender
                            .sender
                            .send(DeskSessionMessage::Text(ByteString::from(text)));
                    }
                }
                Err(e) => {
                    log::warn!(
                        "Failed to read from terminal, connection id: {}, error: {}",
                        terminal_connection_id,
                        e
                    );
                    break;
                }
            }
        }
        if !reader_replaced.load(Ordering::Acquire) {
            // Send close message
            let data = TerminalOutputData {
                content: "\r\n\x1b[33m[Process exited]\x1b[0m\r\n".to_string(),
                agent_object_ref: None,
            };

            let model = SignalingModel::new_request(
                SignalingType::TerminalOutputProduced,
                Some(terminal_connection_id.to_owned()),
                Some(&data),
            );

            if let Ok(model) = model
                && let Ok(text) = serde_json::to_string(&model)
            {
                let _ = session_sender
                    .sender
                    .send(DeskSessionMessage::Text(ByteString::from(text)));
            }
            crate::worker::agent::terminal_reference_store::close_terminal(&terminal_connection_id);
        }
    });

    // send terminal started signal
    let model = SignalingModel::success_response::<()>(
        &signaling_model.request_id,
        SignalingType::TerminalStarted,
        None,
        Some(from_connection_id.to_owned()),
        None,
    );
    if let Ok(model) = model
        && let Ok(text) = serde_json::to_string(&model)
    {
        let _ = desk_session
            .session
            .sender
            .send(DeskSessionMessage::Text(ByteString::from(text)));
    }
    Ok(())
}

pub async fn handle_manager_terminal_data(
    desk_session: &mut DeskSession,
    signaling_model: &SignalingModel,
) -> Result<(), DeskError> {
    let from_connection_id = signaling_model.check_and_get_from_connection_id()?;
    let data_value = if let Some(v) = signaling_model.get_data_with_type::<TerminalInputData>()? {
        v
    } else {
        return Ok(()); // Ignore empty
    };

    if let Ok(mut map) = desk_session.terminal_map.lock()
        && let Some(terminal) = map.get_mut(from_connection_id)
    {
        let writer = &mut terminal.writer;
        if let Err(e) = writer.write_all(data_value.content.as_bytes()) {
            log::warn!("Failed to write to pty: {}", e);
        }
    }
    Ok(())
}

pub async fn handle_manager_terminal_resize(
    desk_session: &mut DeskSession,
    signaling_model: &SignalingModel,
) -> Result<(), DeskError> {
    let from_connection_id = signaling_model.check_and_get_from_connection_id()?;
    let data_value = if let Some(v) = signaling_model.get_data_with_type::<TerminalResizeData>()? {
        v
    } else {
        return Ok(());
    };

    if let Ok(mut map) = desk_session.terminal_map.lock()
        && let Some(terminal) = map.get_mut(from_connection_id)
    {
        let rows = data_value.rows;
        let cols = data_value.cols;
        if let Err(e) = terminal.master.resize(PtySize {
            rows,
            cols,
            pixel_width: 0,
            pixel_height: 0,
        }) {
            log::warn!("Failed to resize pty: {}", e);
        }
    }
    Ok(())
}

pub async fn handle_manager_terminal_close(
    desk_session: &mut DeskSession,
    signaling_model: &SignalingModel,
) -> Result<(), DeskError> {
    log::info!(
        "handle_manager_terminal_close, signaling_model: {:?}",
        signaling_model
    );
    let from_connection_id = signaling_model.check_and_get_from_connection_id()?;
    let removed = desk_session
        .terminal_map
        .lock()
        .ok()
        .and_then(|mut map| map.remove(from_connection_id));
    if let Some(terminal) = removed {
        terminate_terminal(terminal);
    }
    Ok(())
}

pub async fn handle_list_terminals(
    desk_session: &mut DeskSession,
    signaling_model: &SignalingModel,
) -> Result<(), DeskError> {
    let from_connection_id = signaling_model.from_connection_id.clone();

    // Terminal listing is part of the terminal capability: a redeemed-grant
    // session whose ceiling denies (or does not grant) `terminal` must not be able
    // to enumerate open terminals. Gate on meet(ceiling.terminal, global);
    // connection-less (HTTP-API / owner) requests use the global verbatim.
    let terminal = desk_session
        .policy
        .capability(SecurityPermissionType::Terminal);
    let allow_terminal = match from_connection_id.as_deref() {
        Some(cid) => {
            desk_session
                .effective_permission(cid, terminal.permission, |c| c.allow_terminal)
                .await
        }
        None => terminal.permission,
    };
    // Capped grant / code-session: honor the prompt but never persist it to the
    // owner's global allow_terminal. Connection-less (HTTP-API / owner) requests
    // carry no ceiling.
    let suppress_remember = match from_connection_id.as_deref() {
        Some(cid) => desk_session.connection_ceilings.get(cid).await.is_some(),
        None => false,
    };
    let approved = check_security_permission(
        &desk_session.policy,
        &desk_session.host_control_hub,
        allow_terminal,
        terminal.generation,
        SecurityPermissionType::Terminal,
        from_connection_id.clone(),
        suppress_remember,
    )
    .await;
    if !approved {
        desk_session
            .session
            .send_error(
                &signaling_model.request_id,
                SignalingType::TerminalCommandsListed,
                from_connection_id,
                DeskErrorCode::PERMISSION_ERROR,
                "Terminal access denied by security settings or user",
            )
            .await?;
        return Ok(());
    }

    let terminals = fetch_terminal_list(desk_session.settings.clone()).await?;
    desk_session
        .session
        .send_response(
            &signaling_model.request_id,
            SignalingType::TerminalCommandsListed,
            from_connection_id,
            &terminals,
        )
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {

    use crate::model::settings::Settings;

    use super::*;

    #[test]
    fn repeated_python_paths_appear_once_in_discovery_order() {
        let bash = vec!["/bin/bash".to_string()];
        let python = vec!["/local/bin/python3.12".to_string()];
        let system_python = vec!["/usr/bin/python3".to_string()];
        let result = terminal_list_from_commands(
            vec![
                bash.clone(),
                python.clone(),
                python.clone(),
                python.clone(),
                python.clone(),
                system_python.clone(),
            ],
            Some(&python),
        );

        assert_eq!(result.commands, vec![bash, python, system_python]);
        assert_eq!(result.current, 1);
    }

    #[test]
    fn saved_terminal_index_is_resolved_after_deduplication() {
        let bash = vec!["/bin/bash".to_string()];
        let python = vec!["/local/bin/python3.12".to_string()];
        let zsh = vec!["/bin/zsh".to_string()];
        let result = terminal_list_from_commands(
            vec![bash.clone(), python.clone(), bash, python, zsh.clone()],
            Some(&zsh),
        );

        assert_eq!(result.current, 2);
        assert_eq!(result.commands[result.current], zsh);
    }

    #[test]
    fn different_executable_paths_and_arguments_remain_selectable() {
        let commands = vec![
            vec!["/usr/bin/python3".to_string()],
            vec!["/project/.venv/bin/python3".to_string()],
            vec!["/usr/bin/python3".to_string(), "-q".to_string()],
        ];
        let result = terminal_list_from_commands(commands.clone(), Some(&commands[2]));

        assert_eq!(result.commands, commands);
        assert_eq!(result.current, 2);
    }

    #[test]
    fn absent_or_unavailable_saved_terminal_falls_back_to_zero() {
        let commands = vec![vec!["/bin/bash".to_string()]];
        let missing = vec!["/missing/python3".to_string()];

        for saved in [None, Some(missing.as_slice())] {
            let result = terminal_list_from_commands(commands.clone(), saved);
            assert_eq!(result.commands, commands);
            assert_eq!(result.current, 0);

            let empty = terminal_list_from_commands(Vec::new(), saved);
            assert!(empty.commands.is_empty());
            assert_eq!(empty.current, 0);
        }
    }

    #[tokio::test]
    async fn test_fetch_terminal_list() -> Result<(), DeskError> {
        let settings = web::Data::new(SharedSettings::from(Settings::default()));
        let result = fetch_terminal_list(settings).await?;
        let unique: HashSet<_> = result.commands.iter().collect();
        assert_eq!(unique.len(), result.commands.len());
        assert!(!result.commands.is_empty()); // Ensure that the terminal list is not empty
        Ok(())
    }

    #[test]
    fn utf8_stream_decoder_preserves_split_cjk_and_emoji_and_recovers_from_invalid_bytes() {
        let sample = "你好世界🚀ok";
        let bytes = sample.as_bytes();
        let mut dec = Utf8StreamDecoder::new();
        let mut rebuilt = String::new();
        for chunk in bytes.chunks(1) {
            rebuilt.push_str(&dec.push(chunk));
        }
        rebuilt.push_str(&dec.finish());
        assert_eq!(rebuilt, sample);

        let mut dec2 = Utf8StreamDecoder::new();
        let mut mixed = String::new();
        // Invalid lone continuation byte followed by split 3-byte CJK character.
        mixed.push_str(&dec2.push(&[0x80, 0xE4, 0xBD]));
        mixed.push_str(&dec2.push(&[0xA0]));
        mixed.push_str(&dec2.finish());
        assert_eq!(mixed, "\u{FFFD}你");
    }

    #[test]
    fn stale_terminal_exit_does_not_remove_rebuilt_instance() {
        use std::io::Write;
        struct DummyChild;
        impl portable_pty::ChildKiller for DummyChild {
            fn kill(&mut self) -> std::io::Result<()> {
                Ok(())
            }
            fn clone_killer(&self) -> Box<dyn portable_pty::ChildKiller + Send + Sync> {
                Box::new(DummyKiller)
            }
        }
        #[derive(Debug)]
        struct DummyKiller;
        impl portable_pty::ChildKiller for DummyKiller {
            fn kill(&mut self) -> std::io::Result<()> {
                Ok(())
            }
            fn clone_killer(&self) -> Box<dyn portable_pty::ChildKiller + Send + Sync> {
                Box::new(DummyKiller)
            }
        }
        impl std::fmt::Debug for DummyChild {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("DummyChild")
            }
        }
        impl portable_pty::Child for DummyChild {
            fn try_wait(&mut self) -> std::io::Result<Option<portable_pty::ExitStatus>> {
                Ok(None)
            }
            fn wait(&mut self) -> std::io::Result<portable_pty::ExitStatus> {
                Ok(portable_pty::ExitStatus::with_exit_code(0))
            }
            fn process_id(&self) -> Option<u32> {
                None
            }
        }
        struct DummyMaster;
        impl portable_pty::MasterPty for DummyMaster {
            fn resize(&self, _size: PtySize) -> anyhow::Result<()> {
                Ok(())
            }
            fn get_size(&self) -> anyhow::Result<PtySize> {
                Ok(PtySize::default())
            }
            fn try_clone_reader(&self) -> anyhow::Result<Box<dyn std::io::Read + Send>> {
                Ok(Box::new(std::io::empty()))
            }
            fn take_writer(&self) -> anyhow::Result<Box<dyn Write + Send>> {
                Ok(Box::new(std::io::sink()))
            }
            #[cfg(unix)]
            fn process_group_leader(&self) -> Option<i32> {
                None
            }
            #[cfg(unix)]
            fn as_raw_fd(&self) -> Option<std::os::fd::RawFd> {
                None
            }
            #[cfg(unix)]
            fn tty_name(&self) -> Option<std::path::PathBuf> {
                None
            }
        }

        let map = std::sync::Mutex::new(HashMap::new());
        map.lock().unwrap().insert(
            "conn-1".to_string(),
            RunningTerminal {
                instance_id: 2,
                replaced: Arc::new(AtomicBool::new(false)),
                master: Box::new(DummyMaster),
                child: Arc::new(std::sync::Mutex::new(Box::new(DummyChild))),
                writer: Box::new(std::io::sink()),
            },
        );
        // Old instance 1 exiting must leave instance 2 untouched.
        assert!(remove_terminal_if_instance(&map, "conn-1", 1).is_none());
        assert_eq!(map.lock().unwrap().len(), 1);
        // Matching instance 2 is removed so its FDs are released.
        assert!(remove_terminal_if_instance(&map, "conn-1", 2).is_some());
        assert!(map.lock().unwrap().is_empty());
    }
}
