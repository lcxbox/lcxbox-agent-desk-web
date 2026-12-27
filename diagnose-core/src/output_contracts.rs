//! Internal output catalog. Input ToolSpec remains model-protocol compatible;
//! this table documents the business payload and delivery possibilities.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeliveryShape {
    Inline,
    InlineOrAttachment,
    InlineBackgroundOrAttachment,
}

impl DeliveryShape {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Inline => "inline",
            Self::InlineOrAttachment => "inline | externalized_attachment",
            Self::InlineBackgroundOrAttachment => {
                "inline | background_completion | externalized_attachment"
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OutputContract {
    pub tool: &'static str,
    pub business_type: &'static str,
    /// Version of this catalog entry, not an assertion that every payload has
    /// a schema_version field.
    pub contract_version: u16,
    pub delivery: DeliveryShape,
}

macro_rules! catalog {
    ($(($tool:literal, $ty:literal, $shape:ident)),+ $(,)?) => {
        pub const ALL: &[OutputContract] = &[
            $(OutputContract { tool: $tool, business_type: $ty, contract_version: 1,
                delivery: DeliveryShape::$shape }),+
        ];
    };
}

catalog!(
    ("subagent_manage", "AiAgentSubAgentSummary", Inline),
    (
        "subagent_list",
        "AiAgentSubAgentList / AiAgentSubAgentTaskPage",
        Inline
    ),
    (
        "subagent_manage_task",
        "AiAgentSubAgentTask / SubAgentMessageReceipt",
        Inline
    ),
    ("subagent_wait", "SubAgentWaitReceipt", Inline),
    (
        "subagent_report",
        "AiAgentSubAgentTask / SubAgentMessageReceipt",
        Inline
    ),
    ("subagent_list_my_tasks", "AiAgentSubAgentTaskPage", Inline),
    ("subagent_wait_device", "SubAgentWaitReceipt", Inline),
    ("plan_update", "TaskStatusUpdateReceipt", Inline),
    ("ask_user", "OwnerQuestionResult", Inline),
    ("goal_control", "GoalControlReceipt", Inline),
    ("goal_request", "GoalRequestReceipt", Inline),
    ("directory_request", "DirectoryRequestReceipt", Inline),
    ("schedule_request", "ScheduledTaskRequestReceipt", Inline),
    ("schedule_list", "ScheduledTaskList", Inline),
    (
        "schedule_cancel",
        "ScheduledTaskCancellationReceipt",
        Inline
    ),
    ("describe_tools", "ToolDescriptionList", Inline),
    ("skill_load", "SkillLoadReceipt", Inline),
    ("conversation_read_attachment", "ReadPage", Inline),
    (
        "conversation_load_history",
        "HistoryPage / HistoricalResultPage",
        Inline
    ),
    (
        "memory_read",
        "MemoryReadResult / MemoryHistoryResult / AgentSourceResolution",
        Inline
    ),
    ("memory_search", "MemorySearchResult", Inline),
    ("memory_manage", "MemoryWriteResult", Inline),
    ("conversation_search", "ConversationSearchResult", Inline),
    ("conversation_read", "ConversationReadResult", Inline),
    (
        "background_wait_task",
        "TaskWaitReceipt + original typed result",
        InlineOrAttachment
    ),
    ("system_read_info", "ReadContext.SystemInfo", Inline),
    ("system_list_processes", "ReadContext.ProcessList", Inline),
    (
        "system_list_network_ports",
        "ReadContext.NetworkPorts",
        Inline
    ),
    ("system_list_services", "ReadContext.ServiceStatus", Inline),
    (
        "system_list_containers",
        "ReadContext.ContainerList",
        Inline
    ),
    ("command_run", "ExecOutput", InlineBackgroundOrAttachment),
    (
        "terminal_read_output",
        "ReadContext.TerminalOutputInspect",
        InlineOrAttachment
    ),
    ("app_list", "ApplicationCatalogPage", Inline),
    (
        "app_launch",
        "ComputerActionCompleted<LaunchApplicationResult>",
        InlineBackgroundOrAttachment
    ),
    (
        "desktop_inspect_session",
        "ReadContext.DesktopSessionInspect",
        Inline
    ),
    ("desktop_inspect_ui", "ReadContext.DesktopUiInspect", Inline),
    (
        "desktop_capture_screen",
        "ReadContext.ScreenCaptureCurrent",
        InlineOrAttachment
    ),
    (
        "desktop_run_ui_actions",
        "ApplicationBatchDispatchReceipt",
        InlineBackgroundOrAttachment
    ),
    (
        "desktop_send_background_input",
        "ApplicationBatchDispatchReceipt",
        InlineBackgroundOrAttachment
    ),
    (
        "desktop_send_raw_input",
        "ComputerActionCompleted",
        InlineBackgroundOrAttachment
    ),
    (
        "desktop_send_output_input",
        "ComputerActionCompleted",
        InlineBackgroundOrAttachment
    ),
    ("desktop_preview_action", "ComputerActionDraft", Inline),
    (
        "browser_navigate",
        "BrowserActionResult / ComputerActionCompleted<BrowserActionResult>",
        InlineBackgroundOrAttachment
    ),
    (
        "browser_snapshot_page",
        "BrowserActionResult / ComputerActionCompleted<BrowserActionResult>",
        InlineBackgroundOrAttachment
    ),
    (
        "browser_wait",
        "BrowserActionResult / ComputerActionCompleted<BrowserActionResult>",
        InlineBackgroundOrAttachment
    ),
    (
        "browser_fill_form",
        "BrowserActionResult / ComputerActionCompleted<BrowserActionResult>",
        InlineBackgroundOrAttachment
    ),
    (
        "browser_upload_file",
        "BrowserActionResult / ComputerActionCompleted<BrowserActionResult>",
        InlineBackgroundOrAttachment
    ),
    (
        "browser_activate_element",
        "BrowserActionResult / ComputerActionCompleted<BrowserActionResult>",
        InlineBackgroundOrAttachment
    ),
    ("file_list", "ReadContext.FileMetadataInspect", Inline),
    ("file_search_text", "ReadContext.FileContentSearch", Inline),
    ("file_read_text", "ReadContext.FileContentRead", Inline),
    (
        "directory_create",
        "ComputerActionCompleted<FileDirectoryResolveOutput>",
        InlineBackgroundOrAttachment
    ),
    (
        "file_create_text",
        "ComputerActionCompleted<TextCreateOutput>",
        InlineBackgroundOrAttachment
    ),
    (
        "file_update_text",
        "ComputerActionCompleted<TextFileMutationOutput>",
        InlineBackgroundOrAttachment
    ),
    (
        "file_delete_text",
        "ComputerActionCompleted<TextFileMutationOutput>",
        InlineBackgroundOrAttachment
    ),
    (
        "file_restore_changes",
        "ComputerActionCompleted<RestoreChangesOutput>",
        InlineBackgroundOrAttachment
    ),
    (
        "spreadsheet_inspect_files",
        "ReadContext.SpreadsheetFileInspect",
        Inline
    ),
    (
        "spreadsheet_preview_merge",
        "ReadContext.SpreadsheetMergePreview",
        Inline
    ),
    (
        "spreadsheet_create_file",
        "ComputerActionCompleted<CreatedFileArtifactOutput>",
        InlineBackgroundOrAttachment
    ),
    (
        "document_create_report",
        "ComputerActionCompleted<CreatedFileArtifactOutput>",
        InlineBackgroundOrAttachment
    ),
    (
        "document_preview",
        "ReadContext.DocumentPreview",
        InlineOrAttachment
    ),
    (
        "document_convert",
        "ComputerActionCompleted<DocumentArtifactOutput>",
        InlineBackgroundOrAttachment
    ),
    (
        "spreadsheet_inspect_live",
        "ReadContext.SpreadsheetLiveInspect",
        Inline
    ),
    (
        "document_inspect_live",
        "ReadContext.DocumentLiveInspect",
        Inline
    ),
    (
        "presentation_inspect_live",
        "ReadContext.PresentationLiveInspect",
        Inline
    ),
    (
        "spreadsheet_update_live",
        "ComputerActionCompleted",
        InlineBackgroundOrAttachment
    ),
    (
        "document_replace_live_body",
        "ComputerActionCompleted",
        InlineBackgroundOrAttachment
    ),
    (
        "presentation_update_live",
        "ComputerActionCompleted",
        InlineBackgroundOrAttachment
    ),
    (
        "spreadsheet_inspect_cell",
        "ReadContext.SpreadsheetCopyInspect",
        Inline
    ),
    (
        "document_inspect_file",
        "ReadContext.DocumentCopyInspect",
        Inline
    ),
    (
        "presentation_inspect_file",
        "ReadContext.PresentationCopyInspect",
        Inline
    ),
    (
        "spreadsheet_update_copy",
        "ComputerActionCompleted<CreatedFileArtifactOutput>",
        InlineBackgroundOrAttachment
    ),
    (
        "document_replace_copy_body",
        "ComputerActionCompleted<CreatedFileArtifactOutput>",
        InlineBackgroundOrAttachment
    ),
    (
        "presentation_update_copy",
        "ComputerActionCompleted<CreatedFileArtifactOutput>",
        InlineBackgroundOrAttachment
    ),
    ("web_fetch_page", "FetchOutput", InlineOrAttachment),
    ("web_search", "SearchOutput", InlineOrAttachment),
    (
        "draft_create_local",
        "ComputerActionCompleted<CreatedFileArtifactOutput>",
        InlineBackgroundOrAttachment
    ),
    (
        "skill_materialize_bundle",
        "ComputerActionCompleted<MaterializedSkillBundleOutput>",
        InlineBackgroundOrAttachment
    ),
    (
        "draft_prepare_email",
        "CommunicationDraftHandoff",
        InlineBackgroundOrAttachment
    ),
);

pub fn for_tool(name: &str) -> Option<&'static OutputContract> {
    ALL.iter().find(|entry| entry.tool == name)
}

pub fn markdown() -> String {
    let mut document = String::from(
        "# AI Agent output contracts\n\nGenerated from `diagnose-core/src/output_contracts.rs`. Catalog version describes this mapping, not a payload schema field. All errors may instead be returned as safe text; an externalized attachment must be read before interpreting its business payload.\n\nThe Agent sees successful `desktop_inspect_ui` observations as a compact text tree. Each node keeps its short reference when available. Device and controller results stay structured. Use `conversation_load_history` with `field=nodes` for authorized details of a referenced observation. The model sees up to 32 KiB per tree. `cut=1` marks an incomplete device observation and `shown_cut=1` marks a shortened display. A later successful query with the same `root_id` can hide earlier trees even if filters differ. Inspect the target again for its current state.\n\n`ask_user` returns `answered` with one entry per question in the original order. An entry has kind `choice`, `text` or `skipped`. Closing the card returns `declined`. Once the owner starts answering, the goal question stays open until they respond or stop the work. An untouched goal question that expires returns `timed_out` with the reason `user may be away`.\n\n`subagent_list` and `subagent_list_my_tasks` return an `AiAgentSubAgentTaskPage` with tasks newest first: title, details, acceptance criteria, state, revision and the result the subagent reported, with a next cursor. A result is the subagent's own report, not a verified fact.\n\n`web_fetch_page` returns a `FetchOutput`: the requested and final URL, title and publication time when found, fetch time, media type, the size and SHA-256 of the downloaded bytes, a `truncated` flag for a download or output limit, and an untrusted Markdown `excerpt` converted from the page or document. A PDF read also has `document` with its source and converted page counts.\n\nModel results retain business text, outcomes, times, coverage and usable references. Internal source locators, verification hashes, idempotency keys and control generations stay in the original stored result. History uses conversation aliases such as `cv1`; source IDs remain readable, and memory update/forget keeps the memory revision. Live document references and JSON attachment pages use the same view as inline results. A successful tool return does not by itself prove that an action completed or was verified.\n\n| Tool | Business output type | Catalog version | Possible delivery |\n|---|---|---:|---|\n",
    );
    for contract in ALL {
        document.push_str(&format!(
            "| `{}` | `{}` | {} | {} |\n",
            contract.tool,
            contract.business_type,
            contract.contract_version,
            contract.delivery.label()
        ));
    }
    document
}

#[cfg(test)]
pub fn markdown_zh() -> String {
    let mut document = String::from(
        "# AI 智能体出参契约目录\n\n由 `diagnose-core/src/output_contracts.rs` 生成。目录版本是映射版本，并不表示每个业务对象都有 `schema_version` 字段。错误可能以安全文本返回；结果外置时须先读取附件，再判断业务内容。\n\n智能体以紧凑文本树查看 `desktop_inspect_ui` 的成功结果，节点保留可用的短引用。设备和控制端继续使用结构化结果。需要查看带历史引用的观察详情时，可在授权范围内调用 `conversation_load_history` 并指定 `field=nodes`。模型每次看到的控件树文本最多为 32 KiB。`cut=1` 表示设备采集不完整，`shown_cut=1` 表示模型只看到部分结果。后续使用同一 `root_id` 查询成功时，即使筛选条件不同，也可能收起之前的控件树。要确认当前状态，请重新查询目标。\n\n`ask_user` 的 `answered` 结果按原题顺序逐项返回答案，每项类型为 `choice`、`text` 或 `skipped`。用户关闭提问卡时返回 `declined`。开始作答后，目标提问会保持打开，等待用户提交、关闭或停止工作。一直未操作且等待到期时返回 `timed_out`，并附上 `reason` 字段，其值为 `user may be away`。\n\n`subagent_list` 和 `subagent_list_my_tasks` 返回 `AiAgentSubAgentTaskPage`，任务按创建时间由新到旧排列：标题、说明、验收标准、状态、版本号和子智能体报告的结果，并给出下一页游标。结果是子智能体自己的报告，不是已核验的事实。\n\n`web_fetch_page` 返回 `FetchOutput`：请求与最终 URL、找到时的标题与发布时间、读取时间、媒体类型、下载字节数及其 SHA-256、表示下载或输出达到上限的 `truncated`，以及由网页或文档转换得到、不可信的 Markdown `excerpt`。读取 PDF 时另有 `document`，给出原文页数与已转换页数。\n\n模型结果保留业务正文、结果、时间、覆盖范围和可用引用。内部来源定位、校验摘要、幂等键和控制代次保存在原始结果中。历史会话使用 `cv1` 等别名；来源 ID 可继续读取，更新和遗忘记忆仍保留记忆版本。实时文档引用、JSON 附件分页与内联结果使用相同视图。工具正常返回本身不代表动作已完成或验证成功。\n\n| 工具 | 业务出参类型 | 目录版本 | 可能的投递形态 |\n|---|---|---:|---|\n",
    );
    for contract in ALL {
        document.push_str(&format!(
            "| `{}` | `{}` | {} | {} |\n",
            contract.tool,
            contract.business_type,
            contract.contract_version,
            contract.delivery.label()
        ));
    }
    document
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn every_registered_tool_has_one_output_contract() {
        let mut seen = HashSet::new();
        for contract in ALL {
            assert!(seen.insert(contract.tool), "duplicate {}", contract.tool);
            assert!(!contract.business_type.is_empty());
            assert!(contract.contract_version > 0);
        }
        let registry = crate::ai_agent::ai_agent_provider_registry();
        for tool in registry.registered_tools() {
            assert!(
                for_tool(&tool.spec.name).is_some(),
                "missing {}",
                tool.spec.name
            );
        }
        for tool in crate::subagent::tools::registry() {
            assert!(for_tool(tool.name()).is_some(), "missing {}", tool.name());
        }
        for builtin in [
            "plan_update",
            "ask_user",
            "goal_control",
            "goal_request",
            "directory_request",
            "schedule_request",
            "schedule_list",
            "schedule_cancel",
            "describe_tools",
            "skill_load",
            "conversation_read_attachment",
            "conversation_load_history",
            "memory_search",
            "memory_read",
            "memory_manage",
            "conversation_search",
            "conversation_read",
            "background_wait_task",
        ] {
            assert!(for_tool(builtin).is_some());
        }
        assert_eq!(ALL.len(), 79);
    }

    #[test]
    fn generated_reference_is_current() {
        if std::env::var_os("UPDATE_AI_AGENT_OUTPUT_CONTRACTS").is_some() {
            std::fs::write(
                concat!(
                    env!("CARGO_MANIFEST_DIR"),
                    "/../docs/ai-agent-output-contracts.md"
                ),
                markdown(),
            )
            .unwrap();
            std::fs::write(
                concat!(
                    env!("CARGO_MANIFEST_DIR"),
                    "/../docs/zh/ai-agent-output-contracts.md"
                ),
                markdown_zh(),
            )
            .unwrap();
        }
        let expected = std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../docs/ai-agent-output-contracts.md"
        ))
        .unwrap()
        .replace("\r\n", "\n");
        assert_eq!(expected, markdown());
        let expected_zh = std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../docs/zh/ai-agent-output-contracts.md"
        ))
        .unwrap()
        .replace("\r\n", "\n");
        assert_eq!(expected_zh, markdown_zh());
    }
}
