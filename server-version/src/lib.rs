/// The current Server API version supported by this library.
pub const SERVER_API_VERSION: i32 = 1;

/// Minimum Server API version supported by current clients and hosts.
pub const MIN_SERVER_API_VERSION: i32 = 1;

/// Minimum Client API version accepted by Manager and OSS Signal hosts.
pub const MIN_CLIENT_API_VERSION: i32 = 1;

/// The minimum [`SERVER_API_VERSION`] a desk server must report for the host to
/// dispatch an agentic edge execution to it. The host checks the target
/// connection's reported `api_version` against this floor **before** sending,
/// so an incompatible server is rejected rather than sent an unsupported payload.
pub const EDGE_EXEC_MIN_SERVER_API_VERSION: i32 = 1;

/// Minimum [`SERVER_API_VERSION`] required to dispatch Computer Use actions.
pub const COMPUTER_USE_MIN_SERVER_API_VERSION: i32 = 1;

/// Minimum [`SERVER_API_VERSION`] required to dispatch remote read-tool calls.
pub const REMOTE_TOOL_MIN_SERVER_API_VERSION: i32 = 1;

/// Whether a reported desk-server API version supports the confirmed-exec
/// signaling contract.
pub const fn supports_edge_exec(api_version: i32) -> bool {
    api_version >= EDGE_EXEC_MIN_SERVER_API_VERSION
}

/// Whether a reported desk-server API version supports Computer Use dispatch.
pub const fn supports_computer_use(api_version: i32) -> bool {
    api_version >= COMPUTER_USE_MIN_SERVER_API_VERSION
}

/// Whether a reported desk-server API version supports remote tool dispatch.
pub const fn supports_remote_tool(api_version: i32) -> bool {
    api_version >= REMOTE_TOOL_MIN_SERVER_API_VERSION
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn v1_contract_baseline_and_feature_gates() {
        assert_eq!(SERVER_API_VERSION, 1);
        assert_eq!(MIN_SERVER_API_VERSION, 1);
        assert_eq!(MIN_CLIENT_API_VERSION, 1);
        assert_eq!(EDGE_EXEC_MIN_SERVER_API_VERSION, 1);
        assert_eq!(COMPUTER_USE_MIN_SERVER_API_VERSION, 1);
        assert_eq!(REMOTE_TOOL_MIN_SERVER_API_VERSION, 1);

        for unsupported in [-1, 0] {
            assert!(!supports_edge_exec(unsupported));
            assert!(!supports_computer_use(unsupported));
            assert!(!supports_remote_tool(unsupported));
        }
        for supported in [1, 2] {
            assert!(supports_edge_exec(supported));
            assert!(supports_computer_use(supported));
            assert!(supports_remote_tool(supported));
        }
    }
}
