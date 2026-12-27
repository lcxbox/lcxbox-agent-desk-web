//! Shared admission policy for the AI Agent observation transport.
//! This is not a grant and does not authorize direct device access.
use desk_agent_protocol::{AgentError, AgentErrorKind, Capability};

/// All capabilities must explicitly opt into or out of this transport.
/// Do not add a wildcard: new enum variants must fail compilation here until
/// their routing is reviewed. Dedicated read providers are not generic reads.
pub fn require_device_observation(capability: Capability) -> Result<(), AgentError> {
    match capability {
        Capability::DesktopInspectSession
        | Capability::AppList
        | Capability::DesktopInspectUi
        | Capability::SpreadsheetInspectCell
        | Capability::DocumentInspectFile
        | Capability::PresentationInspectFile
        | Capability::FileList
        | Capability::FileReadText
        | Capability::SpreadsheetInspectFiles
        | Capability::SpreadsheetPreviewMerge
        | Capability::TerminalReadOutput
        | Capability::DesktopCaptureScreen
        | Capability::SystemReadInfo
        | Capability::SystemListProcesses
        | Capability::SystemListNetworkPorts
        | Capability::SystemListServices
        | Capability::SystemListContainers
        | Capability::SpreadsheetInspectLive
        | Capability::DocumentInspectLive
        | Capability::PresentationInspectLive => Ok(()),
        Capability::DocumentPreview => Ok(()),
        // These capabilities are unsupported here or use a dedicated path,
        // even when their operation is itself read-only.
        Capability::SystemInspectContainer
        | Capability::SystemReadContainerLogs
        | Capability::SpreadsheetCreateFileConfirmed
        | Capability::DocumentCreateReportConfirmed
        | Capability::WebFetchPage
        | Capability::WebSearch
        | Capability::DesktopPreviewAction
        | Capability::CommandRunReadonly
        | Capability::CommandRunConfirmed
        | Capability::DesktopRunUiActionsConfirmed
        | Capability::DesktopSendBackgroundInputConfirmed
        | Capability::DesktopSendRawInputConfirmed
        | Capability::DesktopSendOutputInputConfirmed
        | Capability::SpreadsheetUpdateCopyConfirmed
        | Capability::DocumentReplaceCopyBodyConfirmed
        | Capability::PresentationUpdateCopyConfirmed
        | Capability::SpreadsheetUpdateLiveConfirmed
        | Capability::DocumentReplaceLiveBodyConfirmed
        | Capability::PresentationUpdateLiveConfirmed
        | Capability::FileUpdateTextConfirmed
        | Capability::FileCopyConfirmed
        | Capability::DirectoryCreateConfirmed
        | Capability::FileCreateTextConfirmed
        | Capability::DraftCreateLocalConfirmed
        | Capability::DraftPrepareEmailConfirmed
        | Capability::BrowserObserve
        | Capability::BrowserNavigateConfirmed
        | Capability::BrowserInputConfirmed
        | Capability::FileDeleteTextConfirmed
        | Capability::AppLaunchConfirmed
        | Capability::DocumentConvertConfirmed
        | Capability::SkillMaterializeBundleConfirmed => Err(AgentError {
            kind: AgentErrorKind::UnsupportedCapability,
            message: "AI Agent may only invoke selected read-only observations".into(),
            retryable: false,
            safe_for_model: true,
            error_code: None,
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generic_observations_do_not_admit_dedicated_execution_paths() {
        require_device_observation(Capability::AppList).unwrap();
        require_device_observation(Capability::DesktopInspectSession).unwrap();
        // Being read-only does not imply membership in the generic transport.
        for capability in [
            Capability::BrowserObserve,
            Capability::DesktopSendOutputInputConfirmed,
            Capability::WebFetchPage,
            Capability::CommandRunReadonly,
            Capability::AppLaunchConfirmed,
            Capability::FileDeleteTextConfirmed,
        ] {
            assert_eq!(
                require_device_observation(capability).unwrap_err().kind,
                AgentErrorKind::UnsupportedCapability,
            );
        }
    }
}
