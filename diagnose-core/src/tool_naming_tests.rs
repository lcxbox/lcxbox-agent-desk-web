//! Closed-loop registry, metadata isomorphism, anti-drift, and operation-level
//! security invariant tests for the standardized 85-tool naming contract.

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

use desk_agent_protocol::capability_provider::ExecutionLocality;
use desk_agent_protocol::tool_names::{ALL_TOOL_NAMES, BUILTIN_TOOL_NAMES, PROVIDER_TOOL_NAMES};
use serde_json::json;

use crate::chat::ToolCall;
use crate::redaction::KnownSecrets;
use crate::secret_admission::{SecretAdmissionError, admit};

/// All 89 deprecated tool names removed or renamed during standardization.
/// The 5 intentionally unchanged names (`browser_fill_form`, `browser_upload_file`,
/// `browser_activate_element`, `ask_user`, `describe_tools`) are excluded.
const DEPRECATED_TOOL_NAMES: &[&str] = &[
    // system
    "read_system_info",
    "read_process_list",
    "read_network_ports",
    "read_service_status",
    "read_container_list",
    // command & background
    "exec_command",
    "read_task_output",
    "stop_task",
    "wait_for_task",
    // app
    "list_applications",
    "launch_application",
    // desktop
    "inspect_desktop_session",
    "inspect_desktop_ui",
    "read_current_screen",
    "preview_computer_action",
    "execute_ui_actions",
    "send_background_input",
    "send_raw_input",
    "execute_wayland_output_input",
    // terminal
    "read_terminal_output",
    // directory
    "request_directory",
    "create_work_directory",
    // file
    "inspect_files",
    "search_text_files",
    "read_text_file",
    "create_text_file",
    "update_text_file",
    "delete_text_file",
    "restore_changes",
    // spreadsheet
    "inspect_live_spreadsheet",
    "patch_live_spreadsheet_cell",
    "inspect_spreadsheets",
    "inspect_spreadsheet_cell",
    "patch_spreadsheet_copy",
    "preview_spreadsheet_merge",
    "create_workbook",
    "create_formula_workbook",
    // document
    "inspect_live_document",
    "replace_live_document_body",
    "inspect_document_file",
    "replace_document_copy_body",
    "create_word_report",
    "preview_document",
    "convert_document",
    // presentation
    "inspect_live_presentation",
    "patch_live_presentation_slide",
    "inspect_presentation_file",
    "patch_presentation_copy",
    // browser
    "browser_open_page",
    "browser_navigate_page",
    "browser_take_snapshot",
    "browser_wait_for",
    // web
    "fetch_public_web_page",
    "search_public_web",
    // draft
    "create_local_message_draft",
    "prepare_outlook_draft",
    // issue
    "call_external_tool",
    "prepare_issue_reply",
    // conversation
    "load_conversation_history",
    "read_conversation_attachment",
    "search_conversations",
    "read_conversation",
    // memory
    "search_memories",
    "read_memories",
    "read_memory_history",
    "read_memory_source",
    "manage_memories",
    // plan / goal / schedule
    "update_task_status",
    "request_goal",
    "control_goal",
    "request_scheduled_task",
    "list_scheduled_tasks",
    "cancel_scheduled_task",
    // skill
    "load_skill",
    "propose_skill",
    "propose_skill_removal",
    "materialize_skill_bundle",
    // subagent
    "create_subagent",
    "update_subagent",
    "list_subagents",
    "list_subagent_tasks",
    "assign_subagent_task",
    "cancel_subagent_task",
    "message_subagent",
    "wait_subagent_updates",
    "update_assigned_task",
    "message_main",
    "list_my_tasks",
    "wait_for_subagent_device",
];

fn collect_all_builtin_tools() -> Vec<crate::chat::ToolSpec> {
    let limits = desk_agent_protocol::ai_agent::limits::AgentDataLimits::default();
    let issue_access = vec![crate::external_tools::IssueAccess {
        connection_ref: "conn-1".into(),
        target: crate::external_tools::IssueTarget {
            platform: desk_agent_protocol::external_tools::IssuePlatform::Github,
            instance: "https://github.com".into(),
            account_id: 1,
            repository_id: 1,
            owner: "org".into(),
            repository: "repo".into(),
            issue_number: 1,
            issue_id: 1,
            private: false,
            internal: false,
        },
    }];
    let catalog = crate::skills::SkillCatalog::default();
    let skill_state = crate::skills::SkillState::default();
    let mut specs: Vec<crate::chat::ToolSpec> =
        crate::capability_disclosure::capability_discovery_tool_registry()
            .into_iter()
            .chain(crate::task_status_tools::task_status_tool_registry())
            .chain(crate::subagent::tools::registry())
            .chain(crate::goal_tools::registry())
            .chain(crate::goal_tools::open_registry())
            .chain(crate::owner_question::registry())
            .chain(crate::directory_tools::registry())
            .chain(crate::schedule::proposal::registry())
            .chain(crate::skills::authoring::registry())
            .chain(crate::conversation_history::conversation_history_tool_registry())
            .chain(crate::wait_tools::wait_tool_registry())
            .chain(crate::ai_agent::data_tools::memory_registry(&limits))
            .chain(crate::ai_agent::data_tools::conversation_registry(&limits))
            .chain(crate::external_tools::read_tool(&issue_access).unwrap())
            .chain(crate::issue_reply::tool(&issue_access).unwrap())
            .map(|tool| tool.spec)
            .chain(crate::schedule::management_tools::specs())
            .collect();
    specs.push(skill_state.tool(1, &catalog).spec);
    specs
}

fn expected_capability_id(tool_name: &str) -> String {
    let mut dots = 0;
    tool_name
        .chars()
        .map(|ch| {
            if ch == '_' && dots < 2 {
                dots += 1;
                '.'
            } else {
                ch
            }
        })
        .collect()
}

fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn find_whole_word(haystack: &str, needle: &str) -> bool {
    let h = haystack.as_bytes();
    let n = needle.as_bytes();
    if n.is_empty() || n.len() > h.len() {
        return false;
    }
    let mut start = 0;
    while start + n.len() <= h.len() {
        if &h[start..start + n.len()] == n {
            let before_ok = start == 0 || !is_ident_byte(h[start - 1]);
            let after_ok = start + n.len() == h.len() || !is_ident_byte(h[start + n.len()]);
            if before_ok && after_ok {
                return true;
            }
        }
        start += 1;
    }
    false
}

#[test]
fn closed_loop_registry_matches_all_85_tool_names() {
    let provider_registry = crate::ai_agent::ai_agent_provider_registry();
    let provider_tools: BTreeSet<String> = provider_registry
        .registered_tools()
        .into_iter()
        .map(|t| t.spec.name)
        .collect();
    let builtin_tools: BTreeSet<String> = collect_all_builtin_tools()
        .into_iter()
        .map(|s| s.name)
        .collect();

    let expected_provider: BTreeSet<String> = PROVIDER_TOOL_NAMES
        .iter()
        .map(|s| (*s).to_string())
        .collect();
    let expected_builtin: BTreeSet<String> = BUILTIN_TOOL_NAMES
        .iter()
        .map(|s| (*s).to_string())
        .collect();
    let expected_all: BTreeSet<String> = ALL_TOOL_NAMES.iter().map(|s| (*s).to_string()).collect();

    assert_eq!(provider_tools.len(), 54);
    assert_eq!(builtin_tools.len(), 31);
    assert_eq!(provider_tools, expected_provider);
    assert_eq!(builtin_tools, expected_builtin);

    let overlap: Vec<&String> = provider_tools.intersection(&builtin_tools).collect();
    assert!(overlap.is_empty(), "provider/builtin overlap: {overlap:?}");

    let union: BTreeSet<String> = provider_tools.union(&builtin_tools).cloned().collect();
    assert_eq!(union, expected_all);
    assert!(!union.contains("request_permissions"));
    assert!(!union.contains("tool_search"));
}

#[test]
fn provider_metadata_isomorphism_and_edge_coverage() {
    let providers = crate::ai_agent::ai_agent_provider_registry();
    let edge_registry = crate::ai_agent::ai_agent_edge_adapter_registry();
    let edge_capabilities: BTreeSet<&str> = edge_registry
        .adapters()
        .flat_map(|adapter| adapter.capability_ids.iter().map(String::as_str))
        .collect();

    assert!(providers.provider("file.artifact").is_some());
    assert!(providers.provider("skill.bundle").is_some());
    assert!(providers.provider("directory.work").is_some());

    for wire_provider in providers.wire_inventory() {
        assert_eq!(
            wire_provider.display_name_key,
            format!("agent.provider.{}", wire_provider.provider_id)
        );
        for cap in &wire_provider.capabilities {
            assert_eq!(
                cap.capability_id,
                expected_capability_id(&cap.tool_name),
                "capability_id mismatch for {}",
                cap.tool_name
            );
            assert_eq!(
                cap.display_name_key,
                format!("agent.capability.{}", cap.tool_name),
                "display_name_key mismatch for {}",
                cap.tool_name
            );
        }
    }

    for provider in providers.providers() {
        for cap in &provider.capabilities {
            if cap.wire.execution_locality != ExecutionLocality::Central {
                assert!(
                    edge_capabilities.contains(cap.wire.capability_id.as_str()),
                    "non-central capability {} missing edge adapter",
                    cap.wire.capability_id
                );
            }
        }
    }
}

#[test]
fn deprecated_tool_names_do_not_drift_in_prompts_descriptions_or_skills() {
    assert_eq!(DEPRECATED_TOOL_NAMES.len(), 89);

    let mut texts: Vec<(String, String)> = Vec::new();
    for locale in [Some("zh-CN"), Some("en-US"), None] {
        let msg = crate::agentic_prompt::build_agentic_system_message(locale);
        texts.push((format!("system_prompt({locale:?})"), msg.text));
    }
    texts.push((
        "system_prompt_without_content_policy".into(),
        crate::agentic_prompt::build_agentic_system_message_without_content_policy(Some("en-US"))
            .text,
    ));

    let provider_registry = crate::ai_agent::ai_agent_provider_registry();
    for tool in provider_registry.registered_tools() {
        texts.push((
            format!("provider_desc:{}", tool.spec.name),
            tool.spec.description,
        ));
    }
    for spec in collect_all_builtin_tools() {
        texts.push((format!("builtin_desc:{}", spec.name), spec.description));
    }

    let skills_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("skills");
    for entry in fs::read_dir(&skills_root).expect("read skills dir") {
        let skill_md = entry.expect("skill entry").path().join("SKILL.md");
        if skill_md.is_file() {
            let content = fs::read_to_string(&skill_md).expect("read SKILL.md");
            texts.push((skill_md.display().to_string(), content));
        }
    }

    let mut violations = Vec::new();
    for (source, text) in &texts {
        for &old in DEPRECATED_TOOL_NAMES {
            // `message_main` is retained as an operation enum value on `subagent_report`.
            if source == "builtin_desc:subagent_report" && old == "message_main" {
                continue;
            }
            if find_whole_word(text, old) {
                violations.push(format!("{source} contains deprecated tool name `{old}`"));
            }
        }
    }
    assert!(
        violations.is_empty(),
        "deprecated tool name drift detected:\n{}",
        violations.join("\n")
    );
}

#[test]
fn browser_navigate_and_spreadsheet_classification_invariants() {
    assert!(crate::browser_model_ids::is_browser_tool(
        crate::tool_names::BROWSER_NAVIGATE
    ));
    assert!(!crate::browser_model_ids::is_browser_tool(
        crate::tool_names::SPREADSHEET_CREATE_FILE
    ));

    let no_page = json!({"url": "https://example.com"});
    assert!(!crate::browser_model_ids::has_page_key(
        no_page.as_object().unwrap()
    ));

    for bad in [
        json!({"url": "https://example.com", "page": null}),
        json!({"url": "https://example.com", "page_id": null}),
        json!({"url": "https://example.com", "page_id": ""}),
        json!({"url": "https://example.com", "page": {"page_id": "p999"}}),
    ] {
        assert!(
            crate::browser_model_ids::has_page_key(bad.as_object().unwrap()),
            "explicit page key must be recognized and never silently treated as OpenPage: {bad}"
        );
    }
}

#[test]
fn spreadsheet_formula_allowlist_and_column_boundaries() {
    let sheets = vec!["Merged".to_string()];
    assert!(
        crate::spreadsheet_formula::validate_formula_patch(
            "=SUM(Merged!A2:B2)",
            "Merged!C2",
            "en-US-a1",
            &sheets,
        )
        .is_ok()
    );
    for forbidden in [
        "=WEBSERVICE(\"https://evil.example\")",
        "=EXEC(\"calc.exe\")",
        "=IMPORTXML(\"https://evil.example\",\"//a\")",
    ] {
        assert!(
            crate::spreadsheet_formula::validate_formula_patch(
                forbidden,
                "Merged!C2",
                "en-US-a1",
                &sheets,
            )
            .is_err(),
            "forbidden formula must be rejected: {forbidden}"
        );
    }
}

#[test]
fn memory_read_requires_explicit_target_variant() {
    let call_missing = ToolCall {
        id: "m0".into(),
        name: crate::tool_names::MEMORY_READ.into(),
        arguments_json: json!({"memory_ids": ["mem1"]}).to_string(),
    };
    assert!(crate::ai_agent::data_tools::parse(&call_missing).is_err());

    let mem_id = crate::native_ids::stable(crate::native_ids::Kind::Memory, &"naming-test-mem");
    let call_current = ToolCall {
        id: "m1".into(),
        name: crate::tool_names::MEMORY_READ.into(),
        arguments_json: json!({"target": "current", "memory_ids": [mem_id]}).to_string(),
    };
    assert!(crate::ai_agent::data_tools::parse(&call_current).is_ok());

    let src_id = crate::native_ids::fixture_source_id(&"naming-test-src");
    let call_source = ToolCall {
        id: "m2".into(),
        name: crate::tool_names::MEMORY_READ.into(),
        arguments_json: json!({"target": "source", "source_id": src_id, "max_bytes": 1024})
            .to_string(),
    };
    assert!(crate::ai_agent::data_tools::parse(&call_source).is_ok());
}

#[test]
fn subagent_secret_passthrough_is_scoped_by_operation() {
    let known = KnownSecrets::new(std::iter::empty());
    let placeholder = "<secret:abcdefghijklmnop>";

    for (tool, args) in [
        (
            crate::tool_names::SUBAGENT_MANAGE_TASK,
            json!({"operation": "assign", "subagent_id": "s1", "instruction": placeholder}),
        ),
        (
            crate::tool_names::SUBAGENT_MANAGE_TASK,
            json!({"operation": "message", "task_id": "t1", "text": placeholder}),
        ),
        (
            crate::tool_names::SUBAGENT_REPORT,
            json!({"operation": "message_main", "text": placeholder}),
        ),
    ] {
        assert_eq!(admit(tool, &args, &known), Ok(()), "{tool} {args}");
    }

    for (tool, args) in [
        (
            crate::tool_names::SUBAGENT_MANAGE_TASK,
            json!({"operation": "cancel", "task_id": "t1", "reason": placeholder}),
        ),
        (
            crate::tool_names::SUBAGENT_REPORT,
            json!({"operation": "update_task", "task_id": "t1", "summary": placeholder}),
        ),
    ] {
        assert_eq!(
            admit(tool, &args, &known),
            Err(SecretAdmissionError::NotAllowedHere),
            "{tool} {args}"
        );
    }
}
