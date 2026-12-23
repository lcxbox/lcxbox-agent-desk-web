use super::*;
use desk_agent_protocol::computer_use::*;

fn call(name: &str) -> ToolCall {
    ToolCall {
        id: "read".into(),
        name: name.into(),
        arguments_json: "{}".into(),
    }
}
fn reference() -> ObjectRef {
    ObjectRef {
        token: "original".into(),
        snapshot_id: "snapshot".into(),
        object_kind: ObjectKind::File,
        expires_at: "2026-09-01T00:00:00Z".into(),
    }
}
fn limit(bytes: u64, items: u32) -> CapabilityGrantLimits {
    CapabilityGrantLimits {
        max_bytes_per_call: bytes,
        max_items_per_call: items,
        max_calls: 1,
    }
}
fn output(value: ReadContextOutput) -> ToolRunOutput {
    ToolRunOutput {
        ui_retirements: vec![],
        directory_registration: false,
        authorization: None,
        format: crate::seam::ToolOutputFormat::Text,
        content: serde_json::to_string(&OperationOutput::ReadContext(value)).unwrap(),
        image_data_url: None,
        document_preview: None,
    }
}

#[test]
fn read_limits_narrow_typed_bounds_without_dropping_selected_roots() {
    let registry = crate::ai_agent::ai_agent_provider_registry();
    let call = call("inspect_files");
    let (_, mut input) = build_read_operation(&call).unwrap();
    let OperationInput::ReadContext(ref mut input_value) = input else {
        panic!()
    };
    let ContextKind::FileMetadataInspect(params) = &mut input_value.kind else {
        panic!()
    };
    params.roots = vec![reference(), reference()];
    assert!(
        bind(
            &registry,
            &call,
            &mut input,
            &limit(800, 1),
            UI_REMOTE_ENVELOPE_BYTES
        )
        .is_err()
    );
    bind(
        &registry,
        &call,
        &mut input,
        &limit(800, 2),
        UI_REMOTE_ENVELOPE_BYTES,
    )
    .unwrap();
    let OperationInput::ReadContext(input) = input else {
        panic!()
    };
    let ContextKind::FileMetadataInspect(params) = input.kind else {
        panic!()
    };
    assert_eq!(
        (params.max_bytes, params.max_entries, params.roots.len()),
        (800, 1, 2)
    );
}

#[test]
fn read_output_limits_count_wire_bytes_and_actual_projections() {
    let registry = crate::ai_agent::ai_agent_provider_registry();
    let text = output(ReadContextOutput::FileContentRead(FileContentReadOutput {
        segments: vec![],
        file: reference(),
        relative_path: None,
        display_name: "synthetic".into(),
        content_utf8: "中文".into(),
        byte_len: 6,
        sha256: format!(
            "{:x}",
            <sha2::Sha256 as sha2::Digest>::digest("中文".as_bytes())
        ),
        total_lines: 1,
        start_line: 1,
        end_line: 1,
        truncated: false,
        next_start_byte: None,
        matches: vec![],
    }));
    let text_call = call("read_text_file");
    let bytes = text.content.len() as u64;
    validate_output(&registry, &text_call, &text, &limit(bytes, 1)).unwrap();
    assert!(validate_output(&registry, &text_call, &text, &limit(bytes - 1, 1)).is_err());
    let mut image = text.clone();
    image.image_data_url = Some("data:image/png;base64,YQ==".into());
    assert!(validate_output(&registry, &text_call, &image, &limit(1024, 1)).is_err());
    assert!(
        validate_output(
            &registry,
            &call("read_terminal_output"),
            &text,
            &limit(1024, 1)
        )
        .is_err()
    );
    let projection = FileMetadataProjection {
        object_ref: reference(),
        display_name: "synthetic".into(),
        is_directory: false,
        byte_len: Some(1),
        modified_at: None,
    };
    let metadata = output(ReadContextOutput::FileMetadataInspect(
        FileMetadataInspectOutput {
            snapshot_id: "snapshot".into(),
            entries: vec![projection.clone(), projection],
            directory_entries: vec![],
            truncated: false,
            pagination_id: None,
            pagination_consistency: None,
            next_cursor: None,
        },
    ));
    let meta_call = call("inspect_files");
    assert!(validate_output(&registry, &meta_call, &metadata, &limit(4096, 1)).is_err());
    validate_output(&registry, &meta_call, &metadata, &limit(4096, 2)).unwrap();
    let screen = ToolRunOutput {
        ui_retirements: vec![],
        directory_registration: false,
        authorization: None,
        format: crate::seam::ToolOutputFormat::Text,
        content: "summary".into(),
        image_data_url: Some("data:image/png;base64,YQ==".into()),
        document_preview: None,
    };
    let screen_call = call("read_system_info");
    assert!(validate_output(&registry, &screen_call, &screen, &limit(7, 1)).is_err());
}

#[test]
fn desktop_ui_limits_narrow_request_and_count_returned_nodes() {
    let registry = crate::ai_agent::ai_agent_provider_registry();
    let mut ui_call = call("inspect_desktop_ui");
    ui_call.arguments_json = r#"{"allow_unfiltered":true}"#.into();
    let (_, mut input) = build_read_operation(&ui_call).unwrap();
    bind(
        &registry,
        &ui_call,
        &mut input,
        &limit(512, 1),
        UI_REMOTE_ENVELOPE_BYTES,
    )
    .unwrap();
    let OperationInput::ReadContext(input) = input else {
        panic!()
    };
    let ContextKind::DesktopUiInspect(params) = input.kind else {
        panic!()
    };
    assert_eq!(
        (params.max_bytes, params.max_nodes),
        (512 - UI_REMOTE_ENVELOPE_BYTES, 1)
    );

    let node = UiNodeProjection {
        location: Default::default(),
        application_state: None,
        element_id: None,
        collapsed_children: 0,
        ancestor_path: Vec::new(),
        native_id: None,
        object_ref: ObjectRef {
            object_kind: ObjectKind::UiElement,
            ..reference()
        },
        parent_index: None,
        role: "button".into(),
        name: Some("Apply".into()),
        value: None,
        is_protected: false,
        focused: None,
        selected: None,
        text_selection: None,
        editable: None,
        toggle_state: None,
        range: None,
        expansion: None,
        enabled: desk_agent_protocol::computer_use::UiEnabledState::Enabled,
        supported_actions: vec![],
    };
    let ui_output = output(ReadContextOutput::DesktopUiInspect(UiInspectOutput {
        retirements: vec![],
        application_token: None,
        wait: None,
        snapshot_id: "snapshot".into(),
        adapter: ComputerUseAdapterRef {
            kind: ComputerUseAdapterKind::MacosAccessibility,
            version: "1".into(),
        },
        nodes: vec![node.clone(), node],
        application_state: None,
        focus_node: None,
        context_ancestors: Vec::new(),
        context_edges: Vec::new(),
        owner_selectable_windows: vec![],
        truncated: false,
    }));
    assert!(validate_output(&registry, &ui_call, &ui_output, &limit(4096, 1)).is_err());
    validate_output(&registry, &ui_call, &ui_output, &limit(4096, 2)).unwrap();
    let mut request = ui_call.clone();
    request.arguments_json = r#"{"allow_unfiltered":true,"max_bytes":2048}"#.into();
    let mut observed = ui_output.clone();
    let mut payload: serde_json::Value = serde_json::from_str(&ui_output.content).unwrap();
    for bytes in [2047, 2048, 2049] {
        payload["ReadContext"]["DesktopUiInspect"]["nodes"][0]["name"] = "".into();
        let padding = bytes - payload.to_string().len();
        payload["ReadContext"]["DesktopUiInspect"]["nodes"][0]["name"] = "n".repeat(padding).into();
        observed.content = payload.to_string();
        assert_eq!(observed.content.len(), bytes);
        assert_eq!(
            validate_output(&registry, &request, &observed, &limit(4096, 2)).is_ok(),
            bytes <= 2048
        );
    }

    for (focused, protected, accepted) in [
        (true, false, true),
        (false, false, false),
        (true, true, false),
    ] {
        let mut body: serde_json::Value = serde_json::from_str(&ui_output.content).unwrap();
        let item = &mut body["ReadContext"]["DesktopUiInspect"]["nodes"][0];
        item["focused"] = focused.into();
        item["is_protected"] = protected.into();
        item["editable"] = false.into();
        item["text_selection"] = "range".into();
        let observed = ToolRunOutput {
            content: body.to_string(),
            ..ui_output.clone()
        };
        assert_eq!(
            validate_output(&registry, &ui_call, &observed, &limit(4096, 2)).is_ok(),
            accepted
        );
    }

    let target = UiRetirementTarget {
        application: "past".into(),
        window: None,
    };
    let (_, mut operation) = build_read_operation(&ui_call).unwrap();
    let OperationInput::ReadContext(input) = &mut operation else {
        unreachable!()
    };
    let ContextKind::DesktopUiInspect(params) = &mut input.kind else {
        unreachable!()
    };
    params.retirement_candidates = vec![target.clone(); 3];
    bind(
        &registry,
        &ui_call,
        &mut operation,
        &limit(4096, 2),
        UI_REMOTE_ENVELOPE_BYTES,
    )
    .unwrap();
    let OperationInput::ReadContext(input) = operation else {
        unreachable!()
    };
    let ContextKind::DesktopUiInspect(params) = input.kind else {
        unreachable!()
    };
    assert_eq!(params.retirement_candidates, std::slice::from_ref(&target));
    let mut result = serde_json::from_str::<serde_json::Value>(&ui_output.content).unwrap();
    result["ReadContext"]["DesktopUiInspect"]["retirements"] = serde_json::json!([target]);
    let mut extra = ToolRunOutput {
        content: result.to_string(),
        ..ui_output
    };
    assert!(validate_output(&registry, &ui_call, &extra, &limit(4096, 2)).is_err());
    assert!(
        validate_output(
            &registry,
            &ui_call,
            &extra,
            &limit(extra.content.len() as u64 - 1, 3)
        )
        .is_err()
    );
    validate_output(&registry, &ui_call, &extra, &limit(4096, 3)).unwrap();
    crate::ui_retirement::extract(&mut extra, &params.retirement_candidates).unwrap();
    assert!(!extra.content.contains("past"));
    assert_eq!(extra.ui_retirements, [target]);
}

#[test]
fn ui_wait_no_match_counts_non_projected_nodes_and_rejects_ordinary_read() {
    let registry = crate::ai_agent::ai_agent_provider_registry();
    let mut request = call("inspect_desktop_ui");
    request.arguments_json =
        r#"{"element_id":"known","element_only":true,"wait":{"condition":"enabled"}}"#.into();
    let result = output(ReadContextOutput::DesktopUiWaitUnmatched(UiWaitReport {
        status: UiWaitStatus::TimedOut,
        samples: 3,
        visited_nodes: 6,
        read_bytes: 2048,
    }));
    validate_output(&registry, &request, &result, &limit(2048, 6)).unwrap();
    assert!(validate_output(&registry, &request, &result, &limit(2047, 6)).is_err());
    assert!(validate_output(&registry, &request, &result, &limit(2048, 5)).is_err());
    request.arguments_json = r#"{"element_id":"known","element_only":true,"wait":{"condition":"enabled","timeout_ms":500}}"#.into();
    assert!(validate_output(&registry, &request, &result, &limit(2048, 6)).is_err());
    request.arguments_json = r#"{"element_id":"known","element_only":true}"#.into();
    assert!(validate_output(&registry, &request, &result, &limit(2048, 6)).is_err());
}

#[test]
fn central_web_output_is_schema_checked_and_narrowed_by_the_grant() {
    let registry = crate::ai_agent::ai_agent_provider_registry();
    let search_call = ToolCall {
        id: "search-1".into(),
        name: crate::web_research::WEB_SEARCH_TOOL_NAME.into(),
        arguments_json: serde_json::json!({"query":"Rust language","max_results":2}).to_string(),
    };
    let search = ToolRunOutput {
        ui_retirements: vec![],
        directory_registration: false,
        authorization: None,
        format: crate::seam::ToolOutputFormat::Text,
        content: serde_json::json!({
            "schema_version": 1,
            "configuration_revision": 3,
            "web_search_call_id": "search-1",
            "untrusted_external_content": true,
            "connector": {
                "connector_id": crate::web_research::BRAVE_WEB_SEARCH_CONNECTOR_ID,
                "display_name": "Brave Web Search",
                "requires_api_key": true,
                "experimental": false
            },
            "query_sha256": format!("{:x}", sha2::Sha256::digest(b"Rust language")),
            "searched_at": "2026-08-28T00:00:00Z",
            "response_sha256": "a".repeat(64),
            "response_bytes": 100,
            "result_count": 2,
            "results": [
                {"title":"Rust","url":"https://www.rust-lang.org/","snippet":"Language","published_at":null},
                {"title":"Book","url":"https://doc.rust-lang.org/book/","snippet":"Book","published_at":null}
            ]
        })
        .to_string(),
        image_data_url: None,
        document_preview: None,
    };
    assert!(validate_output(&registry, &search_call, &search, &limit(4096, 1)).is_err());
    validate_output(&registry, &search_call, &search, &limit(4096, 2)).unwrap();
    for (connector, revision, valid) in [
        ("brave_web_v1", 3, true),
        ("tavily_search_v1", 3, false),
        ("brave_web_v1", 4, false),
    ] {
        let bound =
            registry
                .clone()
                .with_web_search_binding(Some(crate::web_research::SearchBinding {
                    connector_id: connector.into(),
                    revision,
                }));
        assert_eq!(
            validate_output(&bound, &search_call, &search, &limit(4096, 2)).is_ok(),
            valid
        );
    }
    let mut forged: serde_json::Value = serde_json::from_str(&search.content).unwrap();
    forged["connector"]["connector_id"] = serde_json::json!("model_selected");
    assert!(
        validate_output(
            &registry,
            &search_call,
            &ToolRunOutput {
                ui_retirements: vec![],
                directory_registration: false,
                authorization: None,
                format: crate::seam::ToolOutputFormat::Text,
                content: forged.to_string(),
                image_data_url: None,
                document_preview: None,
            },
            &limit(4096, 2)
        )
        .is_err()
    );

    let fetch_call = ToolCall {
        id: "fetch-1".into(),
        name: crate::web_research::WEB_FETCH_TOOL_NAME.into(),
        arguments_json: serde_json::json!({"url":"https://example.com/"}).to_string(),
    };
    let fetch = ToolRunOutput {
        ui_retirements: vec![],
        directory_registration: false,
        authorization: None,
        format: crate::seam::ToolOutputFormat::Text,
        content: serde_json::json!({
            "schema_version": 1,
            "untrusted_external_content": true,
            "requested_url": "https://example.com/",
            "final_url": "https://example.com/page",
            "title": "Example",
            "published_at": null,
            "fetched_at": "2026-08-28T00:00:00Z",
            "content_type": "text/html",
            "body_bytes": 100,
            "sha256": "b".repeat(64),
            "truncated": false,
            "excerpt": "# Example\n\nBody"
        })
        .to_string(),
        image_data_url: None,
        document_preview: None,
    };
    validate_output(&registry, &fetch_call, &fetch, &limit(4096, 1)).unwrap();

    // A truncated read of a large page with a long excerpt is a valid result.
    let mut value: serde_json::Value = serde_json::from_str(&fetch.content).unwrap();
    value["body_bytes"] = serde_json::json!(512 * 1024);
    value["truncated"] = serde_json::json!(true);
    value["content_length"] = serde_json::json!(4 * 1024 * 1024);
    value["excerpt"] = serde_json::json!("界".repeat(30_000));
    let truncated = ToolRunOutput {
        directory_registration: false,
        authorization: None,
        content: value.to_string(),
        ..fetch.clone()
    };
    validate_output(&registry, &fetch_call, &truncated, &limit(256 * 1024, 1)).unwrap();
    let check = |value: &serde_json::Value| {
        validate_output(
            &registry,
            &fetch_call,
            &ToolRunOutput {
                directory_registration: false,
                authorization: None,
                content: value.to_string(),
                ..fetch.clone()
            },
            &limit(256 * 1024, 1),
        )
    };
    // Text reads stay within the text download bound.
    value["body_bytes"] = serde_json::json!(crate::web_research::MAX_TEXT_DOWNLOAD_BYTES + 1);
    assert!(check(&value).is_err());
    value["body_bytes"] = serde_json::json!(100);
    // Every readable media type is accepted, others are not.
    for content_type in ["text/markdown", "text/plain", "application/xhtml+xml"] {
        value["content_type"] = serde_json::json!(content_type);
        check(&value).unwrap();
    }
    value["content_type"] = serde_json::json!("application/json");
    assert!(check(&value).is_err());
    // A PDF read carries its page counts, within the document bounds.
    let mut pdf = value.clone();
    pdf["content_type"] = serde_json::json!("application/pdf");
    pdf["body_bytes"] = serde_json::json!(crate::web_research::MAX_DOCUMENT_DOWNLOAD_BYTES);
    assert!(
        check(&pdf).is_err(),
        "a PDF result needs its document facts"
    );
    pdf["document"] = serde_json::json!({"source_pages": 300, "converted_pages": 200});
    check(&pdf).unwrap();
    for document in [
        serde_json::json!({"source_pages": 3, "converted_pages": 4}),
        serde_json::json!({"source_pages": 501, "converted_pages": 200}),
        serde_json::json!({"source_pages": 3, "converted_pages": 3, "forged": 1}),
    ] {
        pdf["document"] = document;
        assert!(check(&pdf).is_err());
    }
    pdf["document"] = serde_json::json!({"source_pages": 3, "converted_pages": 3});
    pdf["body_bytes"] = serde_json::json!(crate::web_research::MAX_DOCUMENT_DOWNLOAD_BYTES + 1);
    assert!(check(&pdf).is_err());
    value["content_type"] = serde_json::json!("text/html");
    value["document"] = serde_json::json!({"source_pages": 1, "converted_pages": 1});
    assert!(
        check(&value).is_err(),
        "only a PDF result has document facts"
    );
    value.as_object_mut().unwrap().remove("document");
    // `truncated` is required.
    let mut without_truncated = value.clone();
    without_truncated
        .as_object_mut()
        .unwrap()
        .remove("truncated");
    assert!(check(&without_truncated).is_err());
    // Unknown fields are still rejected.
    value["body_bytes"] = serde_json::json!(100);
    value["forged"] = serde_json::json!(true);
    let forged = ToolRunOutput {
        directory_registration: false,
        authorization: None,
        content: value.to_string(),
        ..fetch
    };
    assert!(validate_output(&registry, &fetch_call, &forged, &limit(256 * 1024, 1)).is_err());
}

#[test]
fn exact_ui_read_checks_identity_and_distinguishes_filtered_empty() {
    let registry = crate::ai_agent::ai_agent_provider_registry();
    let mut request = call("inspect_desktop_ui");
    request.arguments_json = r#"{"element_id":"known","element_only":true}"#.into();
    let mut node = UiNodeProjection {
        location: Default::default(),
        application_state: None,
        element_id: None,
        collapsed_children: 0,
        ancestor_path: Vec::new(),
        native_id: None,
        object_ref: ObjectRef {
            object_kind: ObjectKind::UiElement,
            ..reference()
        },
        parent_index: None,
        role: "button".into(),
        name: Some("Apply".into()),
        value: None,
        is_protected: false,
        focused: None,
        selected: None,
        text_selection: None,
        editable: None,
        toggle_state: None,
        range: None,
        expansion: None,
        enabled: desk_agent_protocol::computer_use::UiEnabledState::Enabled,
        supported_actions: vec![],
    };
    let mut tree = UiInspectOutput {
        retirements: vec![],
        application_token: None,
        wait: None,
        snapshot_id: "snapshot".into(),
        adapter: ComputerUseAdapterRef {
            kind: ComputerUseAdapterKind::MacosAccessibility,
            version: "1".into(),
        },
        nodes: vec![],
        application_state: None,
        focus_node: None,
        context_ancestors: Vec::new(),
        context_edges: Vec::new(),
        owner_selectable_windows: vec![],
        truncated: false,
    };

    node.element_id = Some("known".into());
    node.object_ref.token = "known".into();
    let valid = |req: &ToolCall, tree| {
        validate_output(
            &registry,
            req,
            &output(ReadContextOutput::DesktopUiInspect(tree)),
            &limit(8192, 8),
        )
        .is_ok()
    };
    assert!(!valid(&request, tree.clone()));
    tree.truncated = true;
    assert!(valid(&request, tree.clone()));
    tree.truncated = false;
    tree.nodes.push(node.clone());
    assert!(valid(&request, tree.clone()));
    let mut protected = tree.clone();
    protected.nodes[0].is_protected = true;
    protected.nodes[0].expansion =
        Some(desk_agent_protocol::computer_use::UiExpansionState::Expanded);
    assert!(!valid(&request, protected.clone()));
    protected.nodes[0].expansion = None;
    protected.nodes[0].range = Some(desk_agent_protocol::computer_use::UiRangeValue {
        value: 50.0,
        minimum: 0.0,
        maximum: 100.0,
        read_only: true,
        small_change: None,
        large_change: None,
    });
    assert!(!valid(&request, protected));
    let mut wait_call = call("inspect_desktop_ui");
    wait_call.arguments_json=r#"{"element_id":"known","element_only":true,"wait":{"condition":"enabled","timeout_ms":500}}"#.into();
    let mut matched = tree.clone();
    matched.wait = Some(UiWaitReport {
        status: UiWaitStatus::Matched,
        samples: 1,
        visited_nodes: 1,
        read_bytes: 128,
    });
    for change in 0..10 {
        use desk_agent_protocol::computer_use::UiEnabledState::*;
        let mut candidate = matched.clone();
        match change {
            0 => {}
            1 => candidate.nodes[0].enabled = Disabled,
            2 => candidate.nodes[0].enabled = Unknown,
            3 => candidate.nodes[0].enabled = Unsupported,
            4 => candidate.nodes[0].element_id = None,
            5 => candidate.nodes[0].object_ref.object_kind = ObjectKind::Window,
            6 => candidate.nodes[0].parent_index = Some(0),
            7 => candidate.nodes.push(node.clone()),
            8 => candidate.truncated = true,
            _ => candidate.nodes[0].object_ref.token = "other".into(),
        }
        let result = output(ReadContextOutput::DesktopUiInspect(candidate.clone()));
        assert_eq!(valid(&wait_call, candidate), change == 0);
        assert_eq!(
            verified_ui_wait_status(&wait_call, &result),
            (change == 0).then_some(UiWaitStatus::Matched)
        );
    }
    for change in 0..4 {
        let mut wrong = tree.clone();
        match change {
            0 => wrong.nodes[0].object_ref.token = "other".into(),
            1 => wrong.nodes[0].element_id = Some("other".into()),
            2 => wrong.nodes[0].parent_index = Some(0),
            _ => wrong.nodes.push(node.clone()),
        }
        assert!(!valid(&request, wrong));
    }
    request.arguments_json =
        r#"{"element_id":"known","roles":["text"],"element_only":true}"#.into();
    tree.nodes.clear();
    assert!(valid(&request, tree));
}

#[test]
fn ui_context_uses_spare_grant_items_and_never_substitutes_for_an_exact_hit() {
    let registry = crate::ai_agent::ai_agent_provider_registry();
    let mut request = call("inspect_desktop_ui");
    request.arguments_json = r#"{"query":"Save","max_nodes":4}"#.to_string();
    let focus = UiNodeProjection {
        location: Default::default(),
        application_state: None,
        element_id: Some("title".into()),
        collapsed_children: 0,
        ancestor_path: vec![],
        native_id: None,
        object_ref: ObjectRef {
            object_kind: ObjectKind::UiElement,
            token: "title".into(),
            ..reference()
        },
        parent_index: None,
        role: "TextField".into(),
        name: Some("Title".into()),
        value: None,
        is_protected: false,
        enabled: UiEnabledState::Enabled,
        toggle_state: None,
        range: None,
        expansion: None,
        focused: Some(true),
        selected: None,
        text_selection: Some(UiTextSelection::Range),
        editable: Some(true),
        supported_actions: vec![],
    };
    let mut ui = UiInspectOutput {
        retirements: vec![],
        application_token: Some("app".into()),
        wait: None,
        snapshot_id: "read".into(),
        adapter: ComputerUseAdapterRef {
            kind: ComputerUseAdapterKind::MacosAccessibility,
            version: "1".into(),
        },
        nodes: vec![],
        application_state: Some(ApplicationState::Foreground),
        focus_node: Some(Box::new(focus.clone())),
        context_ancestors: vec![UiContextAncestor {
            object_ref: ObjectRef {
                object_kind: ObjectKind::UiElement,
                token: "scope-popover".into(),
                ..reference()
            },
            name: None,
            role: "AXPopover".into(),
        }],
        context_edges: vec![UiContextEdge {
            child: UiContextItem::Focus,
            parent: UiContextItem::Ancestor(0),
        }],
        owner_selectable_windows: vec![],
        truncated: false,
    };
    let valid = |c: &ToolCall, u: &UiInspectOutput, max| {
        validate_output(
            &registry,
            c,
            &output(ReadContextOutput::DesktopUiInspect(u.clone())),
            &limit(8192, max),
        )
        .is_ok()
    };
    assert!(valid(&request, &ui, 2));
    assert!(!valid(&request, &ui, 1));
    let mut windows = ui.clone();
    let mut sibling = focus.clone();
    sibling.object_ref.token = "save".into();
    sibling.element_id = Some("save".into());
    sibling.focused = None;
    sibling.text_selection = None;
    sibling.editable = None;
    sibling.location.window = Some(ObjectRef {
        object_kind: ObjectKind::Window,
        ..reference()
    });
    windows.focus_node.as_mut().unwrap().location.window = sibling.location.window.clone();
    windows.nodes.push(sibling);
    windows.context_edges.push(UiContextEdge {
        child: UiContextItem::Node(0),
        parent: UiContextItem::Ancestor(0),
    });
    assert!(valid(&request, &windows, 3));
    windows.nodes[0].location.window.as_mut().unwrap().token = "other-window".into();
    assert!(!valid(&request, &windows, 3));
    for i in 0..8 {
        let mut bad = ui.clone();
        match i {
            0 => bad.context_ancestors[0].object_ref.token = "action".into(),
            1 => bad.context_edges[0].parent = UiContextItem::Ancestor(2),
            2 => bad.context_edges.push(UiContextEdge {
                child: UiContextItem::Ancestor(0),
                parent: UiContextItem::Focus,
            }),
            3 => bad.context_ancestors[0].object_ref.snapshot_id = "other".into(),
            4 => bad.focus_node.as_mut().unwrap().is_protected = true,
            5 => bad.nodes.push(focus.clone()),
            6 => bad.context_edges.clear(),
            _ => bad.focus_node.as_mut().unwrap().focused = None,
        }
        assert!(!valid(&request, &bad, 4), "case {i}");
    }
    request.arguments_json = r#"{"element_only":true,"element_id":"title"}"#.to_string();
    assert!(!valid(&request, &ui, 4));
    ui.nodes.push(*ui.focus_node.take().unwrap());
    ui.context_edges[0].child = UiContextItem::Node(0);
    assert!(valid(&request, &ui, 2));
    ui.nodes[0].parent_index = Some(0);
    assert!(!valid(&request, &ui, 2));
}
