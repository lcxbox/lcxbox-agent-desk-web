use super::*;
use crate::{
    chat::{SentModelOutput, ToolCall},
    conversation_history::{HistoryLoadContext, exact},
    model_context::{ContextBuildPlan, ModelContextState, replay_plan, tool_history::Accepted},
    model_profile::WireProtocol,
    replay::{ReplayDisposition, SourceContextKey},
    result_model_ids::locators,
    ui_model_ids::project_request,
};
use serde_json::json;

fn policy() -> PinnedContextPolicy {
    PinnedContextPolicy::new(
        SourceContextKey::derive(
            WireProtocol::OpenAiChatCompletions,
            "test",
            "model:1",
            "test",
        ),
        1,
        256000,
    )
    .unwrap()
}

pub(crate) fn batch(
    policy: &PinnedContextPolicy,
    id: &str,
    window: &str,
    mut args: Value,
    truncated: bool,
) -> Vec<ChatMessage> {
    args["root"] =
        json!({"object_kind":"window","token":window,"snapshot_id":"generation","expires_at":""});
    let nodes = (0..8).map(|i| {
        let token = format!("native-opaque-{window}-{i}");
        json!({"object_ref":{"object_kind":"ui_element","token":token,"snapshot_id":"generation","expires_at":""},
            "location":{"status":"unavailable"},"element_id":token,"name":format!("Button {id} {i}"),"role":"button",
            "enabled":if i!=3 {"enabled"} else {"disabled"},"is_protected":true,"value":"protected-field","supported_actions":[]})
    }).collect::<Vec<_>>();
    let mut messages = crate::result_model_ids::test_fixtures::evidence(
        "inspect_desktop_ui",
        id,
        args,
        json!({"ReadContext":{"DesktopUiInspect":{
            "application_token":"owner","adapter":{"kind":"macos_accessibility","version":crate::ai_agent::MACOS_ACCESSIBILITY_ADAPTER_VERSION},
            "snapshot_id":id, "truncated":truncated,"nodes":nodes
        }}}),
    );
    let m = messages.last_mut().unwrap();
    m.tool_status = Some(ToolStatus::Completed);
    m.data_envelope
        .as_mut()
        .unwrap()
        .provenance
        .source_object_id = Some(format!("device:{id}"));
    m.message_id = id.to_owned();
    messages.remove(0);
    messages[0].message_id = format!("call-{id}");
    messages[0].replay_disposition = Some(ReplayDisposition::NotRequired {
        source_context_key: policy.source_context_key.clone(),
    });
    messages
}

#[derive(Default)]
struct History {
    messages: Vec<ChatMessage>,
    state: ModelContextState,
    refs: UiReferenceState,
}

impl History {
    fn add(&mut self, id: &str, window: &str, args: Value, truncated: bool) {
        self.messages
            .extend(batch(&policy(), id, window, args, truncated));
        self.refs.observe(&self.messages).unwrap();
    }

    fn plan(
        &self,
        protected: &ContextProtectionSet,
        allowed: bool,
    ) -> (ModelContextState, ModelRequest) {
        let policy = policy();
        let ContextBuildPlan::Ready(mut ready) =
            replay_plan(&self.messages, &self.state, &policy, 1, Default::default()).unwrap()
        else {
            panic!()
        };
        let mut request = ModelRequest::text_only(
            self.messages.clone(),
            crate::prompt::ResponseFormatSpec::None,
        );
        select(
            &mut ready.view,
            &request,
            &policy,
            protected,
            &self.refs,
            allowed,
        );
        let mut refs = self.refs.clone();
        refs.register_message_ids(ready.view.tools.aliases())
            .unwrap();
        request.ui_references = Some(refs);
        for loc in &mut request.result_locators {
            if let Some(d) = ready.view.tools.active.get(&loc.message_id) {
                loc.replay = d.replay.clone();
            }
        }
        (ready.next_state, request)
    }

    fn accept(&mut self) -> ModelRequest {
        let (mut state, request) = self.plan(&Default::default(), true);
        let sent = self.messages.iter().map(|m| m.message_id.clone()).collect();
        Accepted::capture(&state, &policy().key(), &request, &sent)
            .unwrap()
            .apply(&mut state, &mut self.refs)
            .unwrap();
        self.state = state;
        for m in &mut self.messages {
            if m.role == ChatRole::Tool && m.sent_model_output.is_none() {
                m.sent_model_output = Some(SentModelOutput::Identical);
            }
        }
        project_request(&request)
    }
}

fn result_text<'a>(request: &'a ModelRequest, id: &str) -> &'a str {
    let msg = &request
        .messages
        .iter()
        .find(|m| m.message_id == id)
        .unwrap()
        .text;
    assert!(!msg.contains("native-opaque-"));
    assert!(!msg.contains("protected-field"));
    msg
}

fn result(request: &ModelRequest, id: &str) -> Value {
    serde_json::from_str(result_text(request, id)).unwrap()
}

fn check_full(request: &ModelRequest, id: &str) {
    let tree = result_text(request, id);
    assert!(tree.contains("UI msg"), "{tree}");
    assert!(tree.contains(" n=8 cut="));
    for i in 0..8 {
        let line = tree
            .lines()
            .find(|l| l.contains(&format!("Button {id} {i}")))
            .unwrap();
        assert!(line.trim_start().starts_with('e'), "{line}");
        assert_eq!(line.contains(" disabled"), i == 3);
        assert!(line.contains(" protected"));
    }
    assert!(!tree.contains("changes"));
}

#[test]
fn interleaved_scopes_leave_one_tree_and_precise_history() {
    let mut h = History::default();
    h.add("first", "a", json!({"query":"Save|保存"}), false);
    check_full(&h.accept(), "first");
    h.add("other", "b", json!({"query":"Save|保存"}), false);
    check_full(&h.accept(), "other");
    h.add(
        "next",
        "a",
        json!({"query":"Save|保存","regex":true,"case_sensitive":false,"overview":true}),
        false,
    );
    let mut protection = ContextProtectionSet::default();
    protection.protect_message("first");
    check_full(&project_request(&h.plan(&protection, true).1), "first");
    check_full(
        &project_request(&h.plan(&Default::default(), false).1),
        "first",
    );
    let shown = h.accept();
    check_full(&shown, "other");
    check_full(&shown, "next");
    let old = result(&shown, "first");
    assert_eq!(old["reason"], "superseded");
    assert_eq!(old["result_message_id"], "msg1");
    assert_eq!(old["nodes"], 8);
    assert!(h.messages[1].text.contains("protected-field"));
    let history = h.state.tools(&policy().key()).unwrap();
    assert!(history.needs_history());
    let loc = locators(&h.messages);
    let rules = crate::redaction::custom::installed();
    let secrets = crate::redaction::KnownSecrets::default();
    let ctx = HistoryLoadContext {
        ui_references: Some(&h.refs),
        result_locators: &loc,
        custom_redaction: Some(&rules),
        known_secrets: Some(&secrets),
        ..Default::default()
    };
    let call = ToolCall {
        id: "recall".into(),
        name: "load_conversation_history".into(),
        arguments_json:
            json!({"result_message_id":"first","field":"nodes","query":"Button first 2"})
                .to_string(),
    };
    let page = exact::load(&call, &h.messages, None, None, &ctx, history, "session").unwrap();
    assert!(page.content.contains("Button first 2"));
    assert!(!page.content.contains("Button first 3"));
    assert!(!page.content.contains("protected-field"));
    let result: Value = serde_json::from_str(&page.content).unwrap();
    assert_eq!(result["source_truncated"], false);
    assert_eq!(result["has_more"], false);
    let selected: Value = serde_json::from_str(result["text_fragment"].as_str().unwrap()).unwrap();
    assert_eq!(selected[0]["supported_actions"], json!([]));
    assert_eq!(selected[0]["enabled"], "enabled");
    assert_eq!(selected[0]["is_protected"], true);
    let mut full = call;
    full.arguments_json = json!({"result_message_id":"first"}).to_string();
    let page = exact::load(&full, &h.messages, None, None, &ctx, history, "session").unwrap();
    assert!(page.content.contains("n=8 cut=0"));
    assert_eq!(page.content.matches("Button first ").count(), 8);
    assert!(!page.content.contains("native-opaque-"));
}

#[test]
fn lifecycle_closes_every_scope_retains_other_windows_and_preserves_first_reason() {
    let mut h = History::default();
    h.add("main", "main", json!({"query":"Save"}), false);
    h.add("dialog", "dialog", json!({"query":"Exit"}), false);
    h.add("partial", "dialog", json!({}), true);
    h.accept();
    h.add("later", "main", json!({"query":"Preferences"}), false);
    h.messages
        .last_mut()
        .unwrap()
        .ui_retirements
        .push(UiRetirementTarget {
            application: "owner".into(),
            window: Some("dialog".into()),
        });
    let first = h.accept();
    assert!(first.messages.iter().all(|m| m.ui_retirements.is_empty()));
    assert_eq!(h.messages.last().unwrap().ui_retirements.len(), 1);
    check_full(&first, "main");
    let old = result(&first, "dialog");
    assert_eq!(old["reason"], "window_closed");
    assert_eq!(result(&first, "partial")["truncated"], true);
    assert_eq!(result(&first, "partial")["reason"], "window_closed");
    h.add("exit", "new", json!({"query":"Next"}), false);
    let next = h.messages.last_mut().unwrap();
    next.text = next.text.replace("owner", "new-instance");
    next.ui_retirements.push(UiRetirementTarget {
        application: "owner".into(),
        window: None,
    });
    let last = h.accept();
    assert_eq!(result(&last, "dialog"), old);
    assert_eq!(result(&last, "main")["reason"], "process_exited");
    assert_eq!(result(&last, "later")["reason"], "process_exited");
    check_full(&last, "exit");
    h.messages.truncate(6);
    let restored = h.accept();
    check_full(&restored, "main");
    check_full(&restored, "dialog");
}

#[test]
fn only_completed_same_scope_replaces_and_parallel_siblings_do_not_hide_first_delivery() {
    let mut h = History::default();
    h.add("first", "a", json!({"query":"Save"}), false);
    h.add("second", "a", json!({"query":"Save"}), false);
    let mut sibling = h.messages.remove(2);
    h.messages[0].tool_calls.append(&mut sibling.tool_calls);
    let first = h.accept();
    check_full(&first, "first");
    check_full(&first, "second");
    h.add("clipped", "a", json!({"query":"Save"}), true);
    h.add("overview", "a", json!({}), false);
    h.add(
        "different",
        "a",
        json!({"query":"Save", "regex":false}),
        false,
    );
    let next = h.accept();
    check_full(&next, "first");
    check_full(&next, "second");
    check_full(&next, "different");
    h.add("latest", "a", json!({"query":"Save"}), false);
    let last = h.accept();
    for id in ["first", "second"] {
        assert_eq!(result(&last, id)["reason"], "superseded");
    }
    check_full(&last, "latest");
    check_full(&last, "different");
}

#[test]
fn at_capacity_rewrite_uses_no_new_slot_and_never_orphans_the_successor() {
    let mut h = History::default();
    h.add("first", "a", json!({"query":"Save"}), false);
    h.accept();
    let active = &mut h.state.entries[0].tools.active;
    for i in 0..ACTIVE_LIMIT - 2 {
        active.insert(format!("earlier-{i}"), Delivery::default());
    }
    h.add("second", "a", json!({"query":"Save"}), false);
    let visible = h.accept();
    assert_eq!(result(&visible, "first")["reason"], "superseded");
    check_full(&visible, "second");
    assert_eq!(h.state.entries[0].tools.active.len(), ACTIVE_LIMIT);
    h.add("third", "a", json!({"query":"Save"}), false);
    let visible = h.accept();
    check_full(&visible, "second");
    let untracked = result_text(&visible, "third");
    assert!(untracked.contains("UI n=8 cut=0"), "{untracked}");
    assert_eq!(untracked.matches("Button third ").count(), 8);
    let active = &h.state.entries[0].tools.active;
    assert_eq!(active.len(), ACTIVE_LIMIT);
    assert!(!active.contains_key("third"));
}

#[test]
fn conflicting_or_other_device_facts_cannot_retire_a_visible_window() {
    let mut h = History::default();
    h.add("first", "main", json!({"query":"Save"}), false);
    h.accept();
    let closed = UiRetirementTarget {
        application: "owner".into(),
        window: Some("main".into()),
    };
    h.add("remote", "other", json!({"query":"Save"}), false);
    let remote = h.messages.last_mut().unwrap();
    remote
        .data_envelope
        .as_mut()
        .unwrap()
        .provenance
        .source_object_id = Some("another-device:remote".into());
    remote.ui_retirements.push(closed.clone());
    check_full(&h.accept(), "first");
    h.add("still-open", "main", json!({"query":"Exit"}), false);
    h.messages
        .last_mut()
        .unwrap()
        .ui_retirements
        .push(closed.clone());
    check_full(&h.accept(), "first");
    h.add("gone", "other", json!({"query":"Apply"}), false);
    let end = h.messages.last_mut().unwrap();
    end.text = end.text.replace("owner", "new-instance");
    end.ui_retirements.extend([
        closed,
        UiRetirementTarget {
            application: "owner".into(),
            window: None,
        },
    ]);
    let last = h.accept();
    assert_eq!(result(&last, "first")["reason"], "process_exited");
    assert_eq!(result(&last, "still-open")["reason"], "process_exited");
    check_full(&last, "remote");
}

#[test]
fn interleaved_replay_measures_tool_text_and_preserves_the_other_process() {
    // The former adjacent-only policy would send every tree in this trace.
    // Replay the same calls with each additional source of evidence.
    let mut bytes = [0; 4];
    let mut totals = [0; 4];
    for stage in 0..4 {
        let mut h = History::default();
        for i in 0..12 {
            let window = ["main", "dialog", "other"][i % 3];
            h.add(&format!("read{i}"), window, json!({"query":"Save"}), false);
            if window == "other" {
                let m = h.messages.last_mut().unwrap();
                m.text = m.text.replace("\"owner\"", "\"independent\"");
            }
            let projected = if stage == 0 {
                project_request(&h.plan(&Default::default(), false).1)
            } else {
                h.accept()
            };
            totals[stage] += tool_text_bytes(&projected);
        }
        for (i, id) in ["closed", "exited", "again", "final"].iter().enumerate() {
            h.add(id, "other", json!({"query":"Save"}), false);
            let m = h.messages.last_mut().unwrap();
            m.text = m.text.replace("\"owner\"", "\"independent\"");
            if (i == 0 && stage >= 2) || (i == 1 && stage >= 3) {
                m.ui_retirements.push(UiRetirementTarget {
                    application: "owner".into(),
                    window: (i == 0).then(|| "dialog".into()),
                });
            }
            let projected = if stage == 0 {
                project_request(&h.plan(&Default::default(), false).1)
            } else {
                h.accept()
            };
            check_full(&projected, id);
            bytes[stage] = tool_text_bytes(&projected);
            totals[stage] += bytes[stage];
            if i == 3 {
                let views = projected
                    .messages
                    .iter()
                    .filter(|m| m.role == ChatRole::Tool && m.text.contains("UI msg"))
                    .count();
                assert_eq!(views, [16, 3, 2, 1][stage]);
            }
        }
    }
    eprintln!("UI tool text bytes, final {bytes:?}, cumulative {totals:?}");
    assert!(bytes.windows(2).all(|pair| pair[0] > pair[1]));
    assert!(totals.windows(2).all(|pair| pair[0] > pair[1]));
}

fn tool_text_bytes(request: &ModelRequest) -> usize {
    request
        .messages
        .iter()
        .filter(|m| m.role == ChatRole::Tool)
        .map(|m| m.text.len())
        .sum()
}

fn mixed_history(args: Value) -> History {
    let mut h = History::default();
    h.add("old", "win", args, false);
    let mut capture = crate::result_model_ids::test_fixtures::evidence(
        "read_current_screen",
        "capture",
        json!({}),
        json!({"ReadContext":{"ScreenCaptureCurrent":{"width":24}}}),
    );
    let mut screen = capture.pop().unwrap();
    screen.message_id = "shot".into();
    screen.tool_status = Some(ToolStatus::Completed);
    h.messages[0]
        .tool_calls
        .append(&mut capture.pop().unwrap().tool_calls);
    h.messages.push(screen);
    h.accept();
    h
}

#[test]
fn mixed_capture_keeps_pair_and_requires_a_visible_independent_successor() {
    let mut h = mixed_history(json!({"query":"Save"}));
    h.add("next", "win", json!({"query":"Save"}), false);
    let mut protected = ContextProtectionSet::default();
    protected.protect_message("shot");
    check_full(&project_request(&h.plan(&protected, true).1), "old");
    h.messages[2].sent_model_output = None;
    check_full(
        &project_request(&h.plan(&Default::default(), true).1),
        "old",
    );
    h.messages[2].sent_model_output = Some(SentModelOutput::Identical);
    let shown = h.accept();
    assert_eq!(result(&shown, "old")["reason"], "superseded");
    assert_eq!(shown.messages[2].tool_call_id.as_deref(), Some("capture"));
    assert_eq!(
        result(&shown, "shot")["ReadContext"]["ScreenCaptureCurrent"]["width"],
        24
    );
    check_full(&shown, "next");
    h.messages.truncate(3);
    check_full(&h.accept(), "old");
}

#[test]
fn a_retired_tree_cannot_be_the_only_basis_for_a_new_mixed_receipt() {
    for committed in [false, true] {
        let mut h = mixed_history(json!({"query":"Save"}));
        h.add("next", "win", json!({"query":"Save"}), false);
        if committed {
            h.accept();
        } else {
            h.state.entries[0]
                .tools
                .active
                .insert("next".into(), Default::default());
            h.messages.last_mut().unwrap().sent_model_output = Some(SentModelOutput::Identical);
        }
        h.add("exit", "new", json!({"query":"Next"}), false);
        let last = h.messages.last_mut().unwrap();
        last.text = last.text.replace("owner", "new-instance");
        last.ui_retirements.push(UiRetirementTarget {
            application: "owner".into(),
            window: None,
        });
        let shown = h.accept();
        assert_eq!(result(&shown, "next")["reason"], "process_exited");
        if committed {
            assert_eq!(result(&shown, "old")["reason"], "superseded");
        } else {
            check_full(&shown, "old");
        }
    }
}

#[test]
fn window_overview_requires_a_complete_known_adapter_and_exact_selection() {
    let mut h = History::default();
    h.add("first", "win", json!({}), false);
    h.accept();
    h.add(
        "other",
        "win",
        json!({"overview":false,"allow_unfiltered":true}),
        false,
    );
    h.add("cut", "win", json!({}), true);
    h.add("folded", "win", json!({}), false);
    let last = h.messages.last_mut().unwrap();
    let mut tree: Value = serde_json::from_str(&last.text).unwrap();
    tree["ReadContext"]["DesktopUiInspect"]["nodes"][0]["collapsed_children"] = json!(2);
    last.text = tree.to_string();
    h.add("unknown", "win", json!({}), false);
    let last = h.messages.last_mut().unwrap();
    last.text = last.text.replace(
        crate::ai_agent::MACOS_ACCESSIBILITY_ADAPTER_VERSION,
        "unknown",
    );
    check_full(&h.accept(), "first");
    h.add("complete", "win", json!({}), false);
    let shown = h.accept();
    assert_eq!(result(&shown, "first")["reason"], "superseded");
    check_full(&shown, "complete");
}

#[test]
fn overview_and_capture_can_be_combined_only_with_a_complete_successful_pair() {
    for overview in [false, true] {
        let args = if overview {
            json!({})
        } else {
            json!({"query":"Save"})
        };
        for capture in [false, true] {
            let mut h = if capture {
                mixed_history(args.clone())
            } else {
                let mut h = History::default();
                h.add("old", "win", args.clone(), false);
                h.accept();
                h
            };
            h.add("fresh", "win", args.clone(), false);
            let baseline = project_request(&h.plan(&Default::default(), false).1);
            check_full(&baseline, "old");
            if capture {
                h.messages[2].tool_ok = Some(false);
                check_full(
                    &project_request(&h.plan(&Default::default(), true).1),
                    "old",
                );
                h.messages[2].tool_ok = None;
            }
            let shown = h.accept();
            assert_eq!(result(&shown, "old")["reason"], "superseded");
            check_full(&shown, "fresh");
            if capture {
                assert_eq!(shown.messages[2], baseline.messages[2]);
            }
            let again = h.accept();
            assert_eq!(result_text(&again, "old"), result_text(&shown, "old"));
        }
    }
}

pub(crate) fn folded_batch(
    policy: &PinnedContextPolicy,
    id: &str,
    depth: u16,
    limit: u32,
    size: usize,
) -> Vec<ChatMessage> {
    let mut messages = batch(
        policy,
        id,
        "win",
        json!({"max_depth":depth,"max_nodes":limit}),
        false,
    );
    let mut body: Value = serde_json::from_str(&messages[1].text).unwrap();
    let nodes = body["ReadContext"]["DesktopUiInspect"]["nodes"]
        .as_array_mut()
        .unwrap();
    for n in nodes.len()..size {
        let mut node = nodes[0].clone();
        let token = json!(format!("native-opaque-win-{n}"));
        node["element_id"] = token.clone();
        node["object_ref"]["token"] = token;
        node["name"] = json!(format!("Button {id} {n}"));
        nodes.push(node);
    }
    nodes[0]["role"] = json!("AXWindow");
    for (i, node) in nodes.iter_mut().enumerate().skip(1) {
        node["parent_index"] = json!(0);
        if let Some(role) = ["AXGrid", "AXOutline/AXOutlineView", "AXTable"].get(i - 1) {
            node["role"] = json!(role);
            node["collapsed_children"] = json!(i * 10);
        }
    }
    messages[1].text = body.to_string();
    messages
}

fn add_companion(messages: &mut Vec<ChatMessage>, id: &str, first: bool, capture: bool) {
    let (name, body) = if capture {
        (
            "read_current_screen",
            json!({"ReadContext":{"ScreenCaptureCurrent":{"width":24}}}),
        )
    } else {
        (
            "inspect_desktop_session",
            json!({"ReadContext":{"DesktopSessionInspect":{
                "session":{"object_kind":"desktop_session","token":"session","snapshot_id":"generation","expires_at":""},
                "os":"macos","interactive_session_incarnation":"generation","displays":[]
            }}}),
        )
    };
    let mut evidence = crate::result_model_ids::test_fixtures::evidence(name, id, json!({}), body);
    let mut result = evidence.pop().unwrap();
    result.message_id = id.into();
    result.tool_status = Some(ToolStatus::Completed);
    result
        .data_envelope
        .as_mut()
        .unwrap()
        .provenance
        .source_object_id = Some(format!("device:{id}"));
    messages[0]
        .tool_calls
        .append(&mut evidence.pop().unwrap().tool_calls);
    messages.push(result);
    if first {
        messages[0].tool_calls.swap(0, 1);
        messages.swap(1, 2);
    }
}

#[test]
fn nine_complete_overviews_keep_latest_and_every_companion() {
    let mut h = History::default();
    let mut others = Vec::new();
    let mut old = Vec::new();
    for (id, depth, limit, size, companion) in [
        ("m17", 14, 400, 34, None),
        ("m33", 6, 120, 33, Some("m34")),
        ("m44", 12, 160, 42, Some("m45")),
        ("m55", 10, 200, 42, Some("m54")),
        ("m61", 8, 100, 33, None),
        ("m67", 12, 220, 33, None),
        ("m75", 14, 240, 33, None),
        ("m99", 14, 260, 38, None),
        ("m105", 14, 280, 38, Some("m106")),
    ] {
        let mut batch = folded_batch(&policy(), id, depth, limit, size);
        if let Some(other) = companion {
            add_companion(&mut batch, other, other == "m54", other == "m106");
        }
        h.messages.extend(batch);
        h.refs.observe(&h.messages).unwrap();
        let baseline = project_request(&h.plan(&Default::default(), false).1);
        let request = h.accept();
        let current = result_text(&request, id);
        assert!(current.contains(&format!(" n={size} cut=0")));
        assert_eq!(current.matches(" collapsed=").count(), 3);
        assert!(current.contains(&format!("Button {id} 1")));
        for &(prior, count) in &old {
            let receipt = result(&request, prior);
            assert_eq!(receipt["reason"], "superseded");
            assert_eq!(receipt["nodes"], count);
            assert_eq!(receipt["historical_only"], true);
            assert!(receipt["result_message_id"].is_string());
        }
        if let Some(other) = companion {
            others.push((other, result_text(&baseline, other).to_owned()));
        }
        for (other, text) in &others {
            assert_eq!(result_text(&request, other), text);
        }
        assert_eq!(h.state.entries[0].tools.active.len(), old.len() + 1);
        old.push((id, size));
    }
    assert_eq!(old.iter().map(|(_, count)| count).sum::<usize>(), 326);
    let older = h.messages.iter().find(|m| m.message_id == "m17").unwrap();
    assert!(older.text.contains("Button m17 1"));
    let history = h.state.tools(&policy().key()).unwrap();
    let loc = locators(&h.messages);
    let rules = crate::redaction::custom::installed();
    let secrets = crate::redaction::KnownSecrets::default();
    let ctx = HistoryLoadContext {
        ui_references: Some(&h.refs),
        result_locators: &loc,
        custom_redaction: Some(&rules),
        known_secrets: Some(&secrets),
        ..Default::default()
    };
    let call = ToolCall {
        id: "recall".into(),
        name: "load_conversation_history".into(),
        arguments_json: json!({"result_message_id":"m17","field":"nodes","query":"Button m17 1$"})
            .to_string(),
    };
    let page = exact::load(&call, &h.messages, None, None, &ctx, history, "session").unwrap();
    assert!(page.content.contains("Button m17 1"));
    assert!(!page.content.contains("Button m105"));
    assert!(!page.content.contains("native-opaque-"));
}

#[test]
fn bounds_are_irrelevant_only_to_complete_window_content() {
    for (depth, limit) in [(6, 120), (12, 120), (6, 280), (14, 280), (4, 80)] {
        for (old_cut, new_cut) in [(false, false), (false, true), (true, false)] {
            let mut h = History::default();
            h.add(
                "old",
                "win",
                json!({"max_depth":6,"max_nodes":120}),
                old_cut,
            );
            h.accept();
            h.add(
                "next",
                "win",
                json!({"max_depth":depth,"max_nodes":limit}),
                new_cut,
            );
            let result = h.accept();
            assert_eq!(
                result_text(&result, "old").contains("superseded"),
                !old_cut && !new_cut
            );
            assert!(result_text(&result, "next").contains("Button next"));
        }
    }
    for args in [
        json!({"query":"Save"}),
        json!({"scope":"all"}),
        json!({"scope":"menus"}),
        json!({"overview":false,"allow_unfiltered":true}),
        json!({"roles":["button"]}),
    ] {
        let mut h = History::default();
        h.add("old", "win", args.clone(), false);
        h.accept();
        let mut next = args;
        next["max_depth"] = json!(8);
        h.add("next", "win", next, false);
        check_full(&h.accept(), "old");
    }
    let mut h = History::default();
    h.add("old", "win", json!({}), false);
    h.accept();
    h.add("different", "win", json!({"max_bytes":16384}), false);
    check_full(&h.accept(), "old");
    h.add(
        "explicit",
        "win",
        json!({"max_depth":12,"max_nodes":300,"max_bytes":32768}),
        false,
    );
    let request = h.accept();
    assert_eq!(result(&request, "old")["reason"], "superseded");
    check_full(&request, "different");
}

#[test]
fn ambiguous_window_or_fold_does_not_cover_a_complete_overview() {
    for issue in [
        "root",
        "role",
        "parent",
        "duplicate",
        "descendant",
        "window",
        "generation",
        "adapter",
        "orphan",
    ] {
        let mut h = History::default();
        h.add("old", "win", json!({}), false);
        h.accept();
        let mut next = folded_batch(&policy(), "next", 10, 100, 8);
        let mut body: Value = serde_json::from_str(&next[1].text).unwrap();
        let ui = &mut body["ReadContext"]["DesktopUiInspect"];
        match issue {
            "root" => {
                ui["nodes"][0]["role"] = json!("AXGrid");
                ui["nodes"][0]["collapsed_children"] = json!(10);
            }
            "role" => ui["nodes"][1]["role"] = json!("AXGridFake"),
            "parent" => ui["nodes"][1]["parent_index"] = json!(10),
            "duplicate" => ui["nodes"][1]["element_id"] = ui["nodes"][0]["element_id"].clone(),
            "descendant" => ui["nodes"][4]["parent_index"] = json!(1),
            "window" => {
                ui["nodes"][0]["location"]["window"] = json!({"object_kind":"window","token":"other","snapshot_id":"generation","expires_at":""})
            }
            "generation" => ui["nodes"][2]["object_ref"]["snapshot_id"] = json!("other"),
            "adapter" => ui["adapter"]["version"] = json!("unknown"),
            "orphan" => ui["nodes"][1]["parent_index"] = Value::Null,
            _ => unreachable!(),
        }
        next[1].text = body.to_string();
        h.messages.extend(next);
        h.refs.observe(&h.messages).unwrap();
        let request = h.accept();
        assert!(
            result_text(&request, "old").contains("Button old"),
            "{issue}"
        );
    }
}

#[test]
fn desktop_companion_requires_a_complete_same_device_pair_and_overview() {
    for issue in [
        "failure",
        "preview",
        "missing",
        "device",
        "display",
        "partial",
        "protected",
        "query",
        "scope",
        "extra",
        "ok",
    ] {
        let mut h = History::default();
        let args = match issue {
            "query" => json!({"query":"button"}),
            "scope" => json!({"scope":"all"}),
            _ => json!({}),
        };
        h.add("old", "win", args.clone(), false);
        add_companion(&mut h.messages, "desktop", false, false);
        if issue == "extra" {
            add_companion(&mut h.messages, "third", false, true);
        }
        h.refs.observe(&h.messages).unwrap();
        h.accept();
        let mut protection = ContextProtectionSet::default();
        let session = &mut h.messages[2];
        match issue {
            "failure" => session.tool_ok = Some(false),
            "preview" => session.sent_model_output = Some(SentModelOutput::PreviewIdentical),
            "missing" => session.sent_model_output = None,
            "device" => {
                session
                    .data_envelope
                    .as_mut()
                    .unwrap()
                    .provenance
                    .source_object_id = Some("other:desktop".into())
            }
            "display" => {
                let mut body: Value = serde_json::from_str(&session.text).unwrap();
                body["ReadContext"]["DesktopSessionInspect"]["display_list_error"] =
                    json!("failed");
                session.text = body.to_string();
            }
            "partial" => session.tool_status = Some(ToolStatus::Partial),
            "protected" => protection.protect_message("desktop"),
            _ => {}
        }
        h.add("new", "win", args, false);
        let request = project_request(&h.plan(&protection, true).1);
        assert_eq!(
            result_text(&request, "old").contains("superseded"),
            issue == "ok",
            "{issue}"
        );
        assert!(result_text(&request, "desktop").contains("DesktopSessionInspect"));
    }
}
