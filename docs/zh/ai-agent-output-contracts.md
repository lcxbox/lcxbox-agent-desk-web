# AI 智能体出参契约目录

由 `diagnose-core/src/output_contracts.rs` 生成。目录版本是映射版本，并不表示每个业务对象都有 `schema_version` 字段。错误可能以安全文本返回；结果外置时须先读取附件，再判断业务内容。

智能体以紧凑文本树查看 `desktop_inspect_ui` 的成功结果，节点保留可用的短引用。设备和控制端继续使用结构化结果。需要查看带历史引用的观察详情时，可在授权范围内调用 `conversation_load_history` 并指定 `field=nodes`。模型每次看到的控件树文本最多为 32 KiB。`cut=1` 表示设备采集不完整，`shown_cut=1` 表示模型只看到部分结果。后续使用同一 `root_id` 查询成功时，即使筛选条件不同，也可能收起之前的控件树。要确认当前状态，请重新查询目标。

`ask_user` 的 `answered` 结果按原题顺序逐项返回答案，每项类型为 `choice`、`text` 或 `skipped`。用户关闭提问卡时返回 `declined`。开始作答后，目标提问会保持打开，等待用户提交、关闭或停止工作。一直未操作且等待到期时返回 `timed_out`，并附上 `reason` 字段，其值为 `user may be away`。

`subagent_list` 和 `subagent_list_my_tasks` 返回 `AiAgentSubAgentTaskPage`，任务按创建时间由新到旧排列：标题、说明、验收标准、状态、版本号和子智能体报告的结果，并给出下一页游标。结果是子智能体自己的报告，不是已核验的事实。

`web_fetch_page` 返回 `FetchOutput`：请求与最终 URL、找到时的标题与发布时间、读取时间、媒体类型、下载字节数及其 SHA-256、表示下载或输出达到上限的 `truncated`，以及由网页或文档转换得到、不可信的 Markdown `excerpt`。读取 PDF 时另有 `document`，给出原文页数与已转换页数。

模型结果保留业务正文、结果、时间、覆盖范围和可用引用。内部来源定位、校验摘要、幂等键和控制代次保存在原始结果中。历史会话使用 `cv1` 等别名；来源 ID 可继续读取，更新和遗忘记忆仍保留记忆版本。实时文档引用、JSON 附件分页与内联结果使用相同视图。工具正常返回本身不代表动作已完成或验证成功。

| 工具 | 业务出参类型 | 目录版本 | 可能的投递形态 |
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
