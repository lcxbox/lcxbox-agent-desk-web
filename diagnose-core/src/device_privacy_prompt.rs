//! Server-authored directory access guidance shared by both signaling hosts.
use desk_utils::error::DeskErrorCode;
use std::time::Duration;

pub struct DirectoryPrivacyMessage {
    pub model: &'static str,
    pub owner: &'static str,
}

pub fn directory_message(code: Option<i32>) -> Option<DirectoryPrivacyMessage> {
    let code = code?;
    if code == DeskErrorCode::MAC_PRIVACY_PROMPT_PENDING.code() {
        Some(DirectoryPrivacyMessage {
            model: "A device access to the protected location containing this path has been waiting for 5 seconds. macOS may be showing a permission dialog on the device screen while a user is logged in to the desktop. A slow or unresponsive volume can also cause this delay. Tell the user to check the dialog on the device itself and verify the app and location before answering. Allowing access can give that app access to the named folder or volume category after this conversation ends. After the user says it was answered, call request_directory once more with the same arguments. If this result repeats, ask the user how to proceed.",
            owner: "macOS may be waiting for a permission dialog on the device screen. Check the app and the folder or volume category it names before allowing access, then add the directory again. A slow volume can also cause this delay.",
        })
    } else if code == DeskErrorCode::MAC_PRIVACY_ACCESS_DENIED.code() {
        Some(DirectoryPrivacyMessage {
            model: "The device was refused access to this location. It may be protected by macOS privacy settings or by an administrator policy on a managed Mac. Tell the user to check the app and location in System Settings > Privacy & Security on the device. Do not retry until the user says it is allowed.",
            owner: "The device was refused access to this location. Check the app and location in System Settings > Privacy & Security. On a managed Mac an administrator policy may apply.",
        })
    } else {
        None
    }
}

pub enum Waiter {
    Device,
    RequestingServer,
}

pub fn remote_wait_timeout(waiter: Waiter, operation: &str, duration: Duration) -> String {
    let action = match waiter {
        Waiter::Device => "The server did not receive the device's",
        Waiter::RequestingServer => "The requesting server did not obtain the",
    };
    format!(
        "{action} {operation} result within {} seconds. The outcome is unknown.",
        duration.as_secs_f64()
    )
}

/// Replace device text only at a directory resolution boundary.
pub fn owner_error(mut error: desk_agent_protocol::AgentError) -> desk_agent_protocol::AgentError {
    if let Some(message) = directory_message(error.error_code) {
        error.message = message.owner.to_owned();
    }
    error
}

pub fn read_operation(kind: &desk_agent_protocol::ContextKind) -> &'static str {
    use desk_agent_protocol::ContextKind;
    match kind {
        ContextKind::FileDirectoryResolve(_) => "directory resolution",
        ContextKind::ApplicationLaunchResolve(_) => "application resolution",
        ContextKind::DocumentPreviewPage(_) => "document preview page",
        _ => "remote read",
    }
}
