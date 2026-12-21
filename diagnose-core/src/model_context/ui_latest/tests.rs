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
