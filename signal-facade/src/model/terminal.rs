use desk_agent_protocol::computer_use::ObjectRef;
use serde::{Deserialize, Serialize};
use utoipa::{IntoParams, ToSchema};

#[derive(
    Debug, Clone, Serialize, Deserialize, IntoParams, wincode::SchemaWrite, wincode::SchemaRead,
)]
pub struct StartTerminalSession {
    /// Explicit organization context; never falls back to another scope.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub org_id: Option<i32>,
    /// The command to start the terminal session. with the format of "path/to/executable,arg1,arg2"
    pub command: String,
    /// Opaque daemon-issued session target. Omitted only for the single-ready-
    /// worker auto-selection case.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_target_id: Option<String>,
    /// Target device handle (UUID; manager multi-instance addressing). The manager
    /// routes by this; the OSS single-instance signal leaves it `None` and routes
    /// by the path `connection_id` (dual-target wire model).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_id: Option<String>,
    /// Browser-supplied (untrusted) grant-session selector, mirroring
    /// `RequestRemoteModel::grant_session_id`. A capability-scoped code-session
    /// carries the grant it redeemed so the central can look up and stamp the
    /// code's capability ceiling onto the `StartTerminal` frame (the terminal WS is
    /// a distinct connection that never does a `RequestRemoteAccess`, so it cannot inherit
    /// the control session's stamp). It is only a lookup key: the authorization fact
    /// is the server-side principal / target / generation check. `None` for an owner
    /// session (stamped with no ceiling).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grant_session_id: Option<String>,
}

/// Terminal list
#[derive(
    Debug, Clone, Serialize, Deserialize, ToSchema, wincode::SchemaWrite, wincode::SchemaRead,
)]
pub struct TerminalList {
    /// terminal command list
    pub commands: Vec<Vec<String>>,

    /// current terminal index
    pub current: usize,
}

/// Terminal settings
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default)]
#[derive(Default)]
pub struct TerminalSettings {
    pub current_terminal: Option<Vec<String>>,
}

/// List terminal query path
#[derive(Clone, Debug, Deserialize, Serialize, IntoParams, ToSchema)]
pub struct ListTerminalPath {
    /// connection id
    pub connection_id: String,
}

/// List terminal query string. Carries the optional target device key so the
/// enterprise manager can route the request to the instance owning the
/// connection (multi-instance addressing). The OSS single-instance signal
/// ignores it and routes by the path `connection_id` (dual-target wire model).
#[derive(Clone, Debug, Default, Deserialize, Serialize, IntoParams, ToSchema)]
pub struct ListTerminalQuery {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub org_id: Option<i32>,
    /// Target device handle (UUID; manager multi-instance addressing); `None` on
    /// the OSS single-instance signal.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_id: Option<String>,
    /// Browser-supplied (untrusted) grant-session selector for finite
    /// capability-scoped sessions, mirroring `StartTerminalSession::grant_session_id`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grant_session_id: Option<String>,
}

/// Start terminal query path
#[derive(Clone, Debug, Deserialize, Serialize, IntoParams, ToSchema)]
pub struct StartTerminalPath {
    /// connection id
    pub connection_id: String,
}

/// SignalingType::SendTerminalInput
#[derive(
    Debug, Clone, Serialize, Deserialize, ToSchema, wincode::SchemaWrite, wincode::SchemaRead,
)]
pub struct TerminalInputData {
    pub content: String,
}

#[derive(
    Debug, Clone, Serialize, Deserialize, ToSchema, wincode::SchemaWrite, wincode::SchemaRead,
)]
pub struct TerminalOutputData {
    pub content: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_object_ref: Option<ObjectRef>,
}

#[derive(
    Debug, Clone, Serialize, Deserialize, ToSchema, wincode::SchemaWrite, wincode::SchemaRead,
)]
pub struct TerminalResizeData {
    pub rows: u16,
    pub cols: u16,
}

#[cfg(test)]
mod wincode_tests {
    use super::*;
    use wincode::config::{Configuration, PREALLOCATION_SIZE_LIMIT_DISABLED};

    fn unbounded_config() -> Configuration<true, PREALLOCATION_SIZE_LIMIT_DISABLED> {
        Configuration::new()
    }

    #[test]
    fn start_terminal_session_round_trips_wincode() {
        let original = StartTerminalSession {
            org_id: None,
            command: r"C:\Windows\System32\cmd.exe,/k,echo,hello".to_string(),
            session_target_id: Some("22222222-2222-4222-8222-222222222222".to_string()),
            device_id: Some("11111111-1111-4111-8111-111111111111".to_string()),
            grant_session_id: Some("GRANTSESSION00000000000000000000".to_string()),
        };
        let config = unbounded_config();
        let bytes = wincode::config::serialize(&original, config).expect("encode");
        let back: StartTerminalSession =
            wincode::config::deserialize(&bytes, config).expect("decode");
        assert_eq!(back.command, original.command);
        assert_eq!(back.session_target_id, original.session_target_id);
        assert_eq!(back.device_id, original.device_id);
        assert_eq!(back.grant_session_id, original.grant_session_id);
    }

    #[test]
    fn terminal_list_round_trips_wincode() {
        let original = TerminalList {
            commands: vec![
                vec![r"C:\Windows\System32\cmd.exe".to_string()],
                vec![r"C:\Program Files\PowerShell\7\pwsh.exe".to_string()],
            ],
            current: 1,
        };
        let config = unbounded_config();
        let bytes = wincode::config::serialize(&original, config).expect("encode");
        let back: TerminalList = wincode::config::deserialize(&bytes, config).expect("decode");
        assert_eq!(back.commands.len(), 2);
        assert_eq!(back.commands[0][0], r"C:\Windows\System32\cmd.exe");
        assert_eq!(back.current, 1);
    }

    /// PTY content frequently carries escape codes — verify they
    /// survive wincode round-trip verbatim. A regression here would
    /// silently corrupt terminal output in the `TerminalOutputProduced`
    /// IPC payload.
    #[test]
    fn terminal_input_data_preserves_escape_sequences() {
        let original = TerminalInputData {
            content: "ls -la\n\x1b[1;31mred\x1b[0m\n".to_string(),
        };
        let config = unbounded_config();
        let bytes = wincode::config::serialize(&original, config).expect("encode");
        let back: TerminalInputData = wincode::config::deserialize(&bytes, config).expect("decode");
        assert_eq!(back.content, original.content);
    }

    #[test]
    fn list_terminal_query_parses_and_omits_device_id() {
        // The manager routes by device_id; the OSS signal leaves it absent. The
        // query must parse with it present and serialize without it when None so
        // an OSS request carries no stray field (dual-target wire model).
        let with_device: ListTerminalQuery =
            serde_json::from_str(r#"{"device_id":"11111111-1111-4111-8111-111111111111"}"#)
                .unwrap();
        assert_eq!(
            with_device.device_id.as_deref(),
            Some("11111111-1111-4111-8111-111111111111")
        );

        let empty: ListTerminalQuery = serde_json::from_str("{}").unwrap();
        assert!(empty.device_id.is_none());
        assert!(empty.grant_session_id.is_none());
        assert_eq!(serde_json::to_string(&empty).unwrap(), "{}");

        let with_grant: ListTerminalQuery =
            serde_json::from_str(r#"{"grant_session_id":"GRANTSESSION123"}"#).unwrap();
        assert_eq!(
            with_grant.grant_session_id.as_deref(),
            Some("GRANTSESSION123")
        );
        assert!(with_grant.device_id.is_none());
        assert_eq!(
            serde_json::to_string(&with_grant).unwrap(),
            r#"{"grant_session_id":"GRANTSESSION123"}"#
        );
    }

    #[test]
    fn terminal_resize_data_preserves_field_order() {
        // 50 rows × 200 cols — picked so that swapped fields would
        // surface as obviously incorrect dimensions.
        let original = TerminalResizeData {
            rows: 50,
            cols: 200,
        };
        let config = unbounded_config();
        let bytes = wincode::config::serialize(&original, config).expect("encode");
        let back: TerminalResizeData =
            wincode::config::deserialize(&bytes, config).expect("decode");
        assert_eq!(back.rows, 50);
        assert_eq!(back.cols, 200);
    }
}
