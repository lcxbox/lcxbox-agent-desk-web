# AI Agent output contracts

Generated from `diagnose-core/src/output_contracts.rs`. Catalog version describes this mapping, not a payload schema field. All errors may instead be returned as safe text; an externalized attachment must be read before interpreting its business payload.

The Agent sees successful `desktop_inspect_ui` observations as a compact text tree. Each node keeps its short reference when available. Device and controller results stay structured. Use `conversation_load_history` with `field=nodes` for authorized details of a referenced observation. The model sees up to 32 KiB per tree. `cut=1` marks an incomplete device observation and `shown_cut=1` marks a shortened display. A later successful query with the same `root_id` can hide earlier trees even if filters differ. Inspect the target again for its current state.

`ask_user` returns `answered` with one entry per question in the original order. An entry has kind `choice`, `text` or `skipped`. Closing the card returns `declined`. Once the owner starts answering, the goal question stays open until they respond or stop the work. An untouched goal question that expires returns `timed_out` with the reason `user may be away`.

`subagent_list` and `subagent_list_my_tasks` return an `AiAgentSubAgentTaskPage` with tasks newest first: title, details, acceptance criteria, state, revision and the result the subagent reported, with a next cursor. A result is the subagent's own report, not a verified fact.

`web_fetch_page` returns a `FetchOutput`: the requested and final URL, title and publication time when found, fetch time, media type, the size and SHA-256 of the downloaded bytes, a `truncated` flag for a download or output limit, and an untrusted Markdown `excerpt` converted from the page or document. A PDF read also has `document` with its source and converted page counts.

Model results retain business text, outcomes, times, coverage and usable references. Internal source locators, verification hashes, idempotency keys and control generations stay in the original stored result. History uses conversation aliases such as `cv1`; source IDs remain readable, and memory update/forget keeps the memory revision. Live document references and JSON attachment pages use the same view as inline results. A successful tool return does not by itself prove that an action completed or was verified.

| Tool | Business output type | Catalog version | Possible delivery |
|---|---|---:|---|
| `subagent_manage` | `AiAgentSubAgentSummary` | 1 | inline |
| `subagent_list` | `AiAgentSubAgentList / AiAgentSubAgentTaskPage` | 1 | inline |
| `subagent_manage_task` | `AiAgentSubAgentTask / SubAgentMessageReceipt` | 1 | inline |
| `subagent_wait` | `SubAgentWaitReceipt` | 1 | inline |
| `subagent_report` | `AiAgentSubAgentTask / SubAgentMessageReceipt` | 1 | inline |
| `subagent_list_my_tasks` | `AiAgentSubAgentTaskPage` | 1 | inline |
| `subagent_wait_device` | `SubAgentWaitReceipt` | 1 | inline |
| `plan_update` | `TaskStatusUpdateReceipt` | 1 | inline |
| `ask_user` | `OwnerQuestionResult` | 1 | inline |
| `goal_control` | `GoalControlReceipt` | 1 | inline |
| `goal_request` | `GoalRequestReceipt` | 1 | inline |
| `directory_request` | `DirectoryRequestReceipt` | 1 | inline |
| `schedule_request` | `ScheduledTaskRequestReceipt` | 1 | inline |
| `schedule_list` | `ScheduledTaskList` | 1 | inline |
| `schedule_cancel` | `ScheduledTaskCancellationReceipt` | 1 | inline |
| `describe_tools` | `ToolDescriptionList` | 1 | inline |
| `skill_load` | `SkillLoadReceipt` | 1 | inline |
| `conversation_read_attachment` | `ReadPage` | 1 | inline |
| `conversation_load_history` | `HistoryPage / HistoricalResultPage` | 1 | inline |
| `memory_read` | `MemoryReadResult / MemoryHistoryResult / AgentSourceResolution` | 1 | inline |
| `memory_search` | `MemorySearchResult` | 1 | inline |
| `memory_manage` | `MemoryWriteResult` | 1 | inline |
| `conversation_search` | `ConversationSearchResult` | 1 | inline |
| `conversation_read` | `ConversationReadResult` | 1 | inline |
| `background_wait_task` | `TaskWaitReceipt + original typed result` | 1 | inline | externalized_attachment |
| `system_read_info` | `ReadContext.SystemInfo` | 1 | inline |
| `system_list_processes` | `ReadContext.ProcessList` | 1 | inline |
| `system_list_network_ports` | `ReadContext.NetworkPorts` | 1 | inline |
| `system_list_services` | `ReadContext.ServiceStatus` | 1 | inline |
| `system_list_containers` | `ReadContext.ContainerList` | 1 | inline |
| `command_run` | `ExecOutput` | 1 | inline | background_completion | externalized_attachment |
| `terminal_read_output` | `ReadContext.TerminalOutputInspect` | 1 | inline | externalized_attachment |
| `app_list` | `ApplicationCatalogPage` | 1 | inline |
| `app_launch` | `ComputerActionCompleted<LaunchApplicationResult>` | 1 | inline | background_completion | externalized_attachment |
| `desktop_inspect_session` | `ReadContext.DesktopSessionInspect` | 1 | inline |
| `desktop_inspect_ui` | `ReadContext.DesktopUiInspect` | 1 | inline |
| `desktop_capture_screen` | `ReadContext.ScreenCaptureCurrent` | 1 | inline | externalized_attachment |
| `desktop_run_ui_actions` | `ApplicationBatchDispatchReceipt` | 1 | inline | background_completion | externalized_attachment |
| `desktop_send_background_input` | `ApplicationBatchDispatchReceipt` | 1 | inline | background_completion | externalized_attachment |
| `desktop_send_raw_input` | `ComputerActionCompleted` | 1 | inline | background_completion | externalized_attachment |
| `desktop_send_output_input` | `ComputerActionCompleted` | 1 | inline | background_completion | externalized_attachment |
| `desktop_preview_action` | `ComputerActionDraft` | 1 | inline |
| `browser_navigate` | `BrowserActionResult / ComputerActionCompleted<BrowserActionResult>` | 1 | inline | background_completion | externalized_attachment |
| `browser_snapshot_page` | `BrowserActionResult / ComputerActionCompleted<BrowserActionResult>` | 1 | inline | background_completion | externalized_attachment |
| `browser_wait` | `BrowserActionResult / ComputerActionCompleted<BrowserActionResult>` | 1 | inline | background_completion | externalized_attachment |
| `browser_fill_form` | `BrowserActionResult / ComputerActionCompleted<BrowserActionResult>` | 1 | inline | background_completion | externalized_attachment |
| `browser_upload_file` | `BrowserActionResult / ComputerActionCompleted<BrowserActionResult>` | 1 | inline | background_completion | externalized_attachment |
| `browser_activate_element` | `BrowserActionResult / ComputerActionCompleted<BrowserActionResult>` | 1 | inline | background_completion | externalized_attachment |
| `file_list` | `ReadContext.FileMetadataInspect` | 1 | inline |
| `file_search_text` | `ReadContext.FileContentSearch` | 1 | inline |
| `file_read_text` | `ReadContext.FileContentRead` | 1 | inline |
| `directory_create` | `ComputerActionCompleted<FileDirectoryResolveOutput>` | 1 | inline | background_completion | externalized_attachment |
| `file_create_text` | `ComputerActionCompleted<TextCreateOutput>` | 1 | inline | background_completion | externalized_attachment |
| `file_update_text` | `ComputerActionCompleted<TextFileMutationOutput>` | 1 | inline | background_completion | externalized_attachment |
| `file_delete_text` | `ComputerActionCompleted<TextFileMutationOutput>` | 1 | inline | background_completion | externalized_attachment |
| `file_restore_changes` | `ComputerActionCompleted<RestoreChangesOutput>` | 1 | inline | background_completion | externalized_attachment |
| `spreadsheet_inspect_files` | `ReadContext.SpreadsheetFileInspect` | 1 | inline |
| `spreadsheet_preview_merge` | `ReadContext.SpreadsheetMergePreview` | 1 | inline |
| `spreadsheet_create_file` | `ComputerActionCompleted<CreatedFileArtifactOutput>` | 1 | inline | background_completion | externalized_attachment |
| `document_create_report` | `ComputerActionCompleted<CreatedFileArtifactOutput>` | 1 | inline | background_completion | externalized_attachment |
| `document_preview` | `ReadContext.DocumentPreview` | 1 | inline | externalized_attachment |
| `document_convert` | `ComputerActionCompleted<DocumentArtifactOutput>` | 1 | inline | background_completion | externalized_attachment |
| `spreadsheet_inspect_live` | `ReadContext.SpreadsheetLiveInspect` | 1 | inline |
| `document_inspect_live` | `ReadContext.DocumentLiveInspect` | 1 | inline |
| `presentation_inspect_live` | `ReadContext.PresentationLiveInspect` | 1 | inline |
| `spreadsheet_update_live` | `ComputerActionCompleted` | 1 | inline | background_completion | externalized_attachment |
| `document_replace_live_body` | `ComputerActionCompleted` | 1 | inline | background_completion | externalized_attachment |
| `presentation_update_live` | `ComputerActionCompleted` | 1 | inline | background_completion | externalized_attachment |
| `spreadsheet_inspect_cell` | `ReadContext.SpreadsheetCopyInspect` | 1 | inline |
| `document_inspect_file` | `ReadContext.DocumentCopyInspect` | 1 | inline |
| `presentation_inspect_file` | `ReadContext.PresentationCopyInspect` | 1 | inline |
| `spreadsheet_update_copy` | `ComputerActionCompleted<CreatedFileArtifactOutput>` | 1 | inline | background_completion | externalized_attachment |
| `document_replace_copy_body` | `ComputerActionCompleted<CreatedFileArtifactOutput>` | 1 | inline | background_completion | externalized_attachment |
| `presentation_update_copy` | `ComputerActionCompleted<CreatedFileArtifactOutput>` | 1 | inline | background_completion | externalized_attachment |
| `web_fetch_page` | `FetchOutput` | 1 | inline | externalized_attachment |
| `web_search` | `SearchOutput` | 1 | inline | externalized_attachment |
| `draft_create_local` | `ComputerActionCompleted<CreatedFileArtifactOutput>` | 1 | inline | background_completion | externalized_attachment |
| `skill_materialize_bundle` | `ComputerActionCompleted<MaterializedSkillBundleOutput>` | 1 | inline | background_completion | externalized_attachment |
| `draft_prepare_email` | `CommunicationDraftHandoff` | 1 | inline | background_completion | externalized_attachment |
