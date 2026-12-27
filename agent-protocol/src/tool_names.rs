//! Single source of truth for all model-facing agent tool names.
//!
//! All 85 tool names are compile-time static constants validated by `const`
//! assertions for format, controlled domain/verb vocabulary, and uniqueness.

pub const DOMAINS: [&str; 22] = [
    "system",
    "command",
    "background",
    "app",
    "desktop",
    "terminal",
    "directory",
    "file",
    "spreadsheet",
    "document",
    "presentation",
    "browser",
    "web",
    "draft",
    "issue",
    "conversation",
    "memory",
    "plan",
    "goal",
    "schedule",
    "skill",
    "subagent",
];

pub const VERBS: [&str; 32] = [
    "read",
    "list",
    "search",
    "inspect",
    "capture",
    "fetch",
    "load",
    "snapshot",
    "preview",
    "create",
    "update",
    "replace",
    "delete",
    "restore",
    "convert",
    "run",
    "launch",
    "send",
    "stop",
    "cancel",
    "manage",
    "control",
    "materialize",
    "navigate",
    "fill",
    "upload",
    "activate",
    "request",
    "propose",
    "prepare",
    "wait",
    "report",
];

pub const META_TOOLS: [&str; 2] = [ASK_USER, DESCRIBE_TOOLS];

macro_rules! define_tool_names {
    (
        provider: [$( $p_const:ident = $p_val:literal ),+ $(,)?],
        builtin: [$( $b_const:ident = $b_val:literal ),+ $(,)?]
    ) => {
        $( pub const $p_const: &str = $p_val; )+
        $( pub const $b_const: &str = $b_val; )+

        pub const PROVIDER_TOOL_NAMES: [&str; 54] = [ $( $p_const ),+ ];
        pub const BUILTIN_TOOL_NAMES: [&str; 31] = [ $( $b_const ),+ ];
        pub const ALL_TOOL_NAMES: [&str; 85] = [ $( $p_const ),+, $( $b_const ),+ ];
    };
}

define_tool_names! {
    provider: [
        // system (5)
        SYSTEM_READ_INFO = "system_read_info",
        SYSTEM_LIST_PROCESSES = "system_list_processes",
        SYSTEM_LIST_NETWORK_PORTS = "system_list_network_ports",
        SYSTEM_LIST_SERVICES = "system_list_services",
        SYSTEM_LIST_CONTAINERS = "system_list_containers",
        // command (1)
        COMMAND_RUN = "command_run",
        // app (2)
        APP_LIST = "app_list",
        APP_LAUNCH = "app_launch",
        // desktop (8)
        DESKTOP_INSPECT_SESSION = "desktop_inspect_session",
        DESKTOP_INSPECT_UI = "desktop_inspect_ui",
        DESKTOP_CAPTURE_SCREEN = "desktop_capture_screen",
        DESKTOP_PREVIEW_ACTION = "desktop_preview_action",
        DESKTOP_RUN_UI_ACTIONS = "desktop_run_ui_actions",
        DESKTOP_SEND_BACKGROUND_INPUT = "desktop_send_background_input",
        DESKTOP_SEND_RAW_INPUT = "desktop_send_raw_input",
        DESKTOP_SEND_OUTPUT_INPUT = "desktop_send_output_input",
        // terminal (1)
        TERMINAL_READ_OUTPUT = "terminal_read_output",
        // directory (1)
        DIRECTORY_CREATE = "directory_create",
        // file (7)
        FILE_LIST = "file_list",
        FILE_SEARCH_TEXT = "file_search_text",
        FILE_READ_TEXT = "file_read_text",
        FILE_CREATE_TEXT = "file_create_text",
        FILE_UPDATE_TEXT = "file_update_text",
        FILE_DELETE_TEXT = "file_delete_text",
        FILE_RESTORE_CHANGES = "file_restore_changes",
        // spreadsheet (7)
        SPREADSHEET_INSPECT_LIVE = "spreadsheet_inspect_live",
        SPREADSHEET_UPDATE_LIVE = "spreadsheet_update_live",
        SPREADSHEET_INSPECT_FILES = "spreadsheet_inspect_files",
        SPREADSHEET_INSPECT_CELL = "spreadsheet_inspect_cell",
        SPREADSHEET_UPDATE_COPY = "spreadsheet_update_copy",
        SPREADSHEET_PREVIEW_MERGE = "spreadsheet_preview_merge",
        SPREADSHEET_CREATE_FILE = "spreadsheet_create_file",
        // document (7)
        DOCUMENT_INSPECT_LIVE = "document_inspect_live",
        DOCUMENT_REPLACE_LIVE_BODY = "document_replace_live_body",
        DOCUMENT_INSPECT_FILE = "document_inspect_file",
        DOCUMENT_REPLACE_COPY_BODY = "document_replace_copy_body",
        DOCUMENT_CREATE_REPORT = "document_create_report",
        DOCUMENT_PREVIEW = "document_preview",
        DOCUMENT_CONVERT = "document_convert",
        // presentation (4)
        PRESENTATION_INSPECT_LIVE = "presentation_inspect_live",
        PRESENTATION_UPDATE_LIVE = "presentation_update_live",
        PRESENTATION_INSPECT_FILE = "presentation_inspect_file",
        PRESENTATION_UPDATE_COPY = "presentation_update_copy",
        // browser (6)
        BROWSER_NAVIGATE = "browser_navigate",
        BROWSER_SNAPSHOT_PAGE = "browser_snapshot_page",
        BROWSER_WAIT = "browser_wait",
        BROWSER_FILL_FORM = "browser_fill_form",
        BROWSER_UPLOAD_FILE = "browser_upload_file",
        BROWSER_ACTIVATE_ELEMENT = "browser_activate_element",
        // web (2)
        WEB_FETCH_PAGE = "web_fetch_page",
        WEB_SEARCH = "web_search",
        // draft (2)
        DRAFT_CREATE_LOCAL = "draft_create_local",
        DRAFT_PREPARE_EMAIL = "draft_prepare_email",
        // skill (1)
        SKILL_MATERIALIZE_BUNDLE = "skill_materialize_bundle",
    ],
    builtin: [
        // command (2)
        COMMAND_READ_OUTPUT = "command_read_output",
        COMMAND_STOP = "command_stop",
        // background (1)
        BACKGROUND_WAIT_TASK = "background_wait_task",
        // directory (1)
        DIRECTORY_REQUEST = "directory_request",
        // issue (2)
        ISSUE_READ = "issue_read",
        ISSUE_PREPARE_REPLY = "issue_prepare_reply",
        // conversation (4)
        CONVERSATION_LOAD_HISTORY = "conversation_load_history",
        CONVERSATION_READ_ATTACHMENT = "conversation_read_attachment",
        CONVERSATION_SEARCH = "conversation_search",
        CONVERSATION_READ = "conversation_read",
        // memory (3)
        MEMORY_SEARCH = "memory_search",
        MEMORY_READ = "memory_read",
        MEMORY_MANAGE = "memory_manage",
        // plan (1)
        PLAN_UPDATE = "plan_update",
        // goal (2)
        GOAL_REQUEST = "goal_request",
        GOAL_CONTROL = "goal_control",
        // schedule (3)
        SCHEDULE_REQUEST = "schedule_request",
        SCHEDULE_LIST = "schedule_list",
        SCHEDULE_CANCEL = "schedule_cancel",
        // skill (3)
        SKILL_LOAD = "skill_load",
        SKILL_PROPOSE = "skill_propose",
        SKILL_PROPOSE_REMOVAL = "skill_propose_removal",
        // subagent (7)
        SUBAGENT_MANAGE = "subagent_manage",
        SUBAGENT_LIST = "subagent_list",
        SUBAGENT_MANAGE_TASK = "subagent_manage_task",
        SUBAGENT_WAIT = "subagent_wait",
        SUBAGENT_REPORT = "subagent_report",
        SUBAGENT_LIST_MY_TASKS = "subagent_list_my_tasks",
        SUBAGENT_WAIT_DEVICE = "subagent_wait_device",
        // meta (2)
        ASK_USER = "ask_user",
        DESCRIBE_TOOLS = "describe_tools",
    ]
}

const fn bytes_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut i = 0;
    while i < a.len() {
        if a[i] != b[i] {
            return false;
        }
        i += 1;
    }
    true
}

const fn contains_str(list: &[&str], target: &[u8]) -> bool {
    let mut i = 0;
    while i < list.len() {
        if bytes_eq(list[i].as_bytes(), target) {
            return true;
        }
        i += 1;
    }
    false
}

const fn slice_range(bytes: &[u8], start: usize, end: usize) -> &[u8] {
    let len = end - start;
    let (_, rest) = bytes.split_at(start);
    let (mid, _) = rest.split_at(len);
    mid
}

/// Validates one tool name against format (`^[a-z][a-z0-9_]{0,63}$`, no `__`,
/// no trailing `_`) and either meta-tool membership or `<domain>_<verb>[_<obj>]`.
const fn validate_tool_name_format(name: &str) -> Result<(), &'static str> {
    let bytes = name.as_bytes();
    if bytes.is_empty() || bytes.len() > 64 {
        return Err("tool name length must be in 1..=64");
    }
    if !bytes[0].is_ascii_lowercase() {
        return Err("tool name must start with an ASCII lowercase letter");
    }
    if bytes[bytes.len() - 1] == b'_' {
        return Err("tool name must not end with '_'");
    }
    let mut i = 0;
    let mut prev_underscore = false;
    while i < bytes.len() {
        let b = bytes[i];
        let ok = b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_';
        if !ok {
            return Err("tool name contains invalid character");
        }
        if b == b'_' {
            if prev_underscore {
                return Err("tool name must not contain '__'");
            }
            prev_underscore = true;
        } else {
            prev_underscore = false;
        }
        i += 1;
    }
    Ok(())
}

const fn validate_tool_name_const(name: &str) -> Result<(), &'static str> {
    if let Err(err) = validate_tool_name_format(name) {
        return Err(err);
    }
    let bytes = name.as_bytes();
    if contains_str(&META_TOOLS, bytes) {
        return Ok(());
    }
    let mut first_sep = None;
    let mut second_sep = None;
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'_' {
            if first_sep.is_none() {
                first_sep = Some(i);
            } else if second_sep.is_none() {
                second_sep = Some(i);
                break;
            }
        }
        i += 1;
    }
    let Some(first) = first_sep else {
        return Err("non-meta tool name must follow <domain>_<verb>[_<object>]");
    };
    let domain = slice_range(bytes, 0, first);
    if !contains_str(&DOMAINS, domain) {
        return Err("tool name domain is not in controlled DOMAINS");
    }
    let verb_end = match second_sep {
        Some(second) => second,
        None => bytes.len(),
    };
    let verb = slice_range(bytes, first + 1, verb_end);
    if !contains_str(&VERBS, verb) {
        return Err("tool name verb is not in controlled VERBS");
    }
    Ok(())
}

const fn validate_all_tool_names(names: &[&str]) -> Result<(), &'static str> {
    let mut i = 0;
    while i < names.len() {
        if let Err(err) = validate_tool_name_const(names[i]) {
            return Err(err);
        }
        let mut j = i + 1;
        while j < names.len() {
            if bytes_eq(names[i].as_bytes(), names[j].as_bytes()) {
                return Err("duplicate tool name");
            }
            j += 1;
        }
        i += 1;
    }
    Ok(())
}

const _: () = {
    if let Err(err) = validate_all_tool_names(&ALL_TOOL_NAMES) {
        panic!("{}", err);
    }
    assert!(PROVIDER_TOOL_NAMES.len() + BUILTIN_TOOL_NAMES.len() == ALL_TOOL_NAMES.len());
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validator_accepts_valid_names_and_rejects_invalid_boundaries() {
        assert!(validate_tool_name_const("system_read_info").is_ok());
        assert!(validate_tool_name_const("app_list").is_ok());
        assert!(validate_tool_name_const("ask_user").is_ok());
        assert!(validate_tool_name_const("describe_tools").is_ok());
        assert!(validate_tool_name_const("desktop_send_output_input").is_ok());
        assert!(validate_tool_name_const("").is_err());
        assert!(validate_tool_name_const("A_read").is_err());
        assert!(validate_tool_name_const("1_read").is_err());
        assert!(validate_tool_name_const("system__read").is_err());
        assert!(validate_tool_name_const("system_read_").is_err());
        assert!(validate_tool_name_const("system-read").is_err());
        assert!(validate_tool_name_const("unknown_read_info").is_err());
        assert!(validate_tool_name_const("system_unknown_info").is_err());
        assert!(validate_tool_name_const("system").is_err());
        let too_long = format!("system_read_{}", "a".repeat(53));
        assert_eq!(too_long.len(), 65);
        assert!(validate_tool_name_const(&too_long).is_err());
        let exact_64 = format!("system_read_{}", "a".repeat(52));
        assert_eq!(exact_64.len(), 64);
        assert!(validate_tool_name_const(&exact_64).is_ok());
        assert!(validate_all_tool_names(&["app_list", "app_list"]).is_err());
    }

    #[test]
    fn max_tool_name_length_matches_budget() {
        let max_len = ALL_TOOL_NAMES.iter().map(|n| n.len()).max().unwrap();
        assert_eq!(max_len, 29);
    }
}
