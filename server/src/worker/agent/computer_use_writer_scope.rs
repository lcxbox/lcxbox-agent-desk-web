//! Dispatcher-owned classification. A remote plan cannot choose its lease scope.
use super::WriterLeaseScope;
use desk_agent_protocol::computer_use::{ComputerActionKind, ComputerUseAdapterRef};

pub(crate) fn scope_for_action(
    action: &ComputerActionKind,
    adapter: &ComputerUseAdapterRef,
) -> WriterLeaseScope {
    match action {
        ComputerActionKind::BackgroundInput { .. } => WriterLeaseScope::BackgroundApplication,
        ComputerActionKind::File(_)
        | ComputerActionKind::DocumentConversion(_)
        | ComputerActionKind::LaunchApplication(_) => WriterLeaseScope::FileWorker,
        _ if is_file_batch(action, adapter) => WriterLeaseScope::FileWorker,
        _ => WriterLeaseScope::InteractiveSession,
    }
}

/// How much an action depends on the input-ownership monitor.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum InputMonitorNeed {
    /// Background, file and launch work survives a person's input.
    None,
    /// Interactive writers yield to a person through the monitor, but run as
    /// before when it cannot start.
    BestEffort,
    /// Generic UI and raw input refuse to act without the monitor.
    Required,
}

fn input_monitor_need(
    action: &ComputerActionKind,
    adapter: &ComputerUseAdapterRef,
) -> InputMonitorNeed {
    match action {
        ComputerActionKind::UiInApplication { .. } | ComputerActionKind::RawInput(_) => {
            InputMonitorNeed::Required
        }
        // Linux Wayland output input has its own input control.
        ComputerActionKind::WaylandOutputInput(_) => InputMonitorNeed::None,
        _ if scope_for_action(action, adapter) == WriterLeaseScope::InteractiveSession => {
            InputMonitorNeed::BestEffort
        }
        _ => InputMonitorNeed::None,
    }
}

/// The strongest need among a plan's steps; an application batch needs the
/// monitor when any step is generic UI.
pub(crate) fn plan_input_monitor_need(
    plan: &desk_agent_protocol::computer_use::SealedComputerActionPlan,
) -> InputMonitorNeed {
    plan.actions
        .iter()
        .map(|step| input_monitor_need(&step.action, &plan.adapter))
        .max()
        .unwrap_or(InputMonitorNeed::None)
}

#[cfg(windows)]
fn is_file_batch(action: &ComputerActionKind, adapter: &ComputerUseAdapterRef) -> bool {
    use desk_agent_protocol::computer_use::office_batch;
    match action {
        ComputerActionKind::SpreadsheetLiveBatch(_) => office_batch::is_xlsx(adapter),
        ComputerActionKind::DocumentLiveBatch(_) => office_batch::is_docx(adapter),
        ComputerActionKind::PresentationLiveBatch(_) => office_batch::is_pptx(adapter),
        _ => false,
    }
}

#[cfg(not(windows))]
fn is_file_batch(_: &ComputerActionKind, _: &ComputerUseAdapterRef) -> bool {
    // macOS iWork batch actions still automate an interactive application.
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use desk_agent_protocol::computer_use::*;

    #[test]
    fn only_matching_windows_file_batch_adapters_use_file_worker() {
        let output = BatchDocumentOutput {
            destination_parent: ObjectRef {
                token: "directory".into(),
                snapshot_id: "snapshot".into(),
                object_kind: ObjectKind::Directory,
                expires_at: "2099-01-01T00:00:00Z".into(),
            },
            native_file_name: "copy".into(),
        };
        let cases = [
            (
                ComputerActionKind::SpreadsheetLiveBatch(SpreadsheetLiveBatchPatchAction {
                    output: output.clone(),
                    action: SpreadsheetLivePatchAction::SetCellNumber { value: "1".into() },
                }),
                ComputerUseAdapterKind::OfficeExcel,
                office_batch::XLSX_ADAPTER_VERSION,
            ),
            (
                ComputerActionKind::DocumentLiveBatch(DocumentLiveBatchPatchAction {
                    output: output.clone(),
                    action: DocumentLivePatchAction::ReplaceBodyText {
                        text: "copy".into(),
                    },
                }),
                ComputerUseAdapterKind::OfficeWord,
                office_batch::DOCX_ADAPTER_VERSION,
            ),
            (
                ComputerActionKind::PresentationLiveBatch(PresentationLiveBatchPatchAction {
                    output,
                    action: PresentationLivePatchAction::SetPresenterNotes {
                        text: "copy".into(),
                    },
                }),
                ComputerUseAdapterKind::OfficePowerPoint,
                office_batch::PPTX_ADAPTER_VERSION,
            ),
        ];
        for (action, kind, version) in cases {
            let adapter = ComputerUseAdapterRef {
                kind,
                version: version.into(),
            };
            assert_eq!(
                scope_for_action(&action, &adapter),
                if cfg!(windows) {
                    WriterLeaseScope::FileWorker
                } else {
                    WriterLeaseScope::InteractiveSession
                }
            );
            for other in [
                ComputerUseAdapterRef {
                    kind: adapter.kind,
                    version: "live/v1".into(),
                },
                ComputerUseAdapterRef {
                    kind: ComputerUseAdapterKind::FileSystem,
                    version: version.into(),
                },
            ] {
                assert_eq!(
                    scope_for_action(&action, &other),
                    WriterLeaseScope::InteractiveSession
                );
            }
            let live = ComputerActionKind::DocumentLive(DocumentLivePatchAction::ReplaceBodyText {
                text: "live".into(),
            });
            assert_eq!(
                scope_for_action(&live, &adapter),
                WriterLeaseScope::InteractiveSession
            );
        }
    }

    fn step(action: ComputerActionKind) -> ComputerActionStep {
        ComputerActionStep {
            target: ObjectRef {
                token: "target".into(),
                snapshot_id: "snapshot".into(),
                object_kind: ObjectKind::UiElement,
                expires_at: String::new(),
            },
            action,
            before_summary: "before".into(),
            after_intent: "after".into(),
            verification: "verify".into(),
        }
    }

    fn plan(
        adapter: ComputerUseAdapterRef,
        actions: Vec<ComputerActionKind>,
    ) -> SealedComputerActionPlan {
        SealedComputerActionPlan {
            schema_version: COMPUTER_USE_SCHEMA_VERSION,
            work_id: "work".into(),
            action_request_id: "action".into(),
            execution_generation: "generation".into(),
            device_id: "device".into(),
            interactive_session_incarnation: "session".into(),
            adapter,
            approval_id: "approval".into(),
            approved_actor_id: "actor".into(),
            draft_hash: "a".repeat(64),
            expires_at: "2099-01-01T00:00:00Z".into(),
            timeout_ms: 1000,
            actions: actions.into_iter().map(step).collect(),
            turn_scope: None,
        }
    }

    #[test]
    fn each_action_kind_declares_its_input_monitor_need() {
        use desk_agent_protocol::background_input::BackgroundInputAction;
        use desk_agent_protocol::browser_control::*;
        let application = ObjectRef {
            token: "app".into(),
            snapshot_id: "native".into(),
            object_kind: ObjectKind::Application,
            expires_at: String::new(),
        };
        let ui = || ComputerActionKind::UiInApplication {
            application: application.clone(),
            action: UiSemanticAction::Invoke,
        };
        let background = || ComputerActionKind::BackgroundInput {
            application: application.clone(),
            input: BackgroundInputAction::Click {
                position: None,
                element: None,
            },
            geometry: None,
        };
        let adapter = |kind, version: &str| ComputerUseAdapterRef {
            kind,
            version: version.into(),
        };
        let output = BatchDocumentOutput {
            destination_parent: ObjectRef {
                token: "directory".into(),
                snapshot_id: "snapshot".into(),
                object_kind: ObjectKind::Directory,
                expires_at: "2099-01-01T00:00:00Z".into(),
            },
            native_file_name: "copy".into(),
        };
        let spreadsheet_batch =
            ComputerActionKind::SpreadsheetLiveBatch(SpreadsheetLiveBatchPatchAction {
                output,
                action: SpreadsheetLivePatchAction::SetCellNumber { value: "1".into() },
            });
        let ui_adapter = adapter(ComputerUseAdapterKind::WindowsUia, "uia/v1");
        let cases = [
            (
                plan(ui_adapter.clone(), vec![ui()]),
                InputMonitorNeed::Required,
            ),
            (
                plan(ui_adapter.clone(), vec![background()]),
                InputMonitorNeed::None,
            ),
            // An application batch needs the monitor as soon as one step is UI.
            (
                plan(ui_adapter.clone(), vec![background(), ui()]),
                InputMonitorNeed::Required,
            ),
            (
                plan(
                    adapter(ComputerUseAdapterKind::BrowserExtension, "1"),
                    vec![ComputerActionKind::Browser(BrowserActionRequest {
                        schema_version: 1,
                        call_id: "call".into(),
                        action: BrowserAction::OpenPage {
                            target: BrowserNavigationTarget {
                                url: "https://example.com/".into(),
                                origin: BrowserOrigin {
                                    kind: BrowserOriginKind::Https,
                                    host_ascii: "example.com".into(),
                                    port: 443,
                                },
                            },
                        },
                    })],
                ),
                InputMonitorNeed::BestEffort,
            ),
            (
                plan(
                    adapter(ComputerUseAdapterKind::IworkNumbers, "live/v1"),
                    vec![ComputerActionKind::SpreadsheetLive(
                        SpreadsheetLivePatchAction::SetCellNumber { value: "1".into() },
                    )],
                ),
                InputMonitorNeed::BestEffort,
            ),
            (
                plan(
                    adapter(ComputerUseAdapterKind::FileSystem, "file-workspace/v1"),
                    vec![ComputerActionKind::File(
                        FilePatchAction::CreateTextArtifact {
                            file_name: "output.txt".into(),
                            content_utf8: "text".into(),
                        },
                    )],
                ),
                InputMonitorNeed::None,
            ),
            // A Windows Office file batch works on a copy; a macOS iWork batch
            // still automates the interactive application.
            (
                plan(
                    adapter(
                        ComputerUseAdapterKind::OfficeExcel,
                        office_batch::XLSX_ADAPTER_VERSION,
                    ),
                    vec![spreadsheet_batch.clone()],
                ),
                if cfg!(windows) {
                    InputMonitorNeed::None
                } else {
                    InputMonitorNeed::BestEffort
                },
            ),
            (
                plan(
                    adapter(ComputerUseAdapterKind::IworkNumbers, "live/v1"),
                    vec![spreadsheet_batch],
                ),
                InputMonitorNeed::BestEffort,
            ),
        ];
        for (plan, need) in cases {
            assert_eq!(plan_input_monitor_need(&plan), need, "{:?}", plan.actions);
        }
    }
}
