use super::*;
const BODY: &str = "before\n```openui\nroot = Stack([GeneratedChart(\"line\",\"Budget\",\"$\",[\"A\",\"B\"],[[\"Jan\",120,90],[\"Feb\",110,105]]),Button(\"data\",1)])\n```\nafter";
fn render(raw: &str) -> Vec<Part> {
    let mut message = ChatMessage::text("answer", ChatRole::Assistant, raw);
    Document::bind(&mut message, Some(&Sources::default()));
    Document::project(&message, &Sources::default())
}

#[test]
fn chart_rows_missing_only_the_outer_open_bracket_still_require_valid_data() {
    for kind in ["bar", "pie"] {
        let valid = format!(
            "```openui\nroot = Stack([GeneratedChart(\"{kind}\",\"使用量\",\"GB\",[\"大小\"],[[\"已用\",18.05],[\"可用\",16.31]])])\n```"
        );
        let missing = valid.replace("[[", "[");
        let expected = render(&valid);
        assert_eq!(expected[0].rows.len(), 2);
        assert_eq!(render(&missing), expected);
        let mut preview = Preview::new("answer".into(), "t", Some(Sources::default()));
        let mut frames = Vec::new();
        for ch in missing.chars() {
            frames.extend(preview.push(&ch.to_string(), None, 250));
        }
        frames.extend(preview.push("", Some(&missing), 500));
        assert_eq!(frames.last().unwrap().part, expected[0]);
        for bad in [
            missing.replace("16.31", "null"),
            missing.replace("16.31", "16.31,99"),
            missing.replace("16.31", "fn()"),
            missing.replace("16.31", "16.31]"),
            missing.replace("16.31]]", "16.31]"),
        ] {
            assert_eq!(render(&bad)[0].kind, Kind::Unavailable);
        }
    }
}

#[test]
fn first_row_before_fence_close_and_terminal_replay() {
    let mut preview = Preview::new("answer".into(), "t", Some(Sources::default()));
    let (a, b) = BODY.split_once("120").unwrap();
    let first = preview.push(&format!("{a}12"), None, 10);
    assert!(first[0].is_start);
    assert!(first.iter().all(|f| f.part.rows.is_empty()));
    let (b, c) = b.split_once("],").unwrap();
    let next = preview.push(&format!("0{b}]"), None, 20);
    assert_eq!(next[0].part.rows[0].values[0].as_deref(), Some("120"));
    assert!(!next[0].is_start);
    let last = preview.push(&format!(",{c}"), None, 220);
    assert_eq!(last[0].part.rows.len(), 2);
    assert_eq!(
        render(BODY).iter().map(|p| p.kind).collect::<Vec<_>>(),
        [Kind::Markdown, Kind::Line, Kind::Button, Kind::Markdown]
    );
    assert!(preview.push("", Some(BODY), 300).is_empty());
}
#[test]
fn every_split_and_truncation_respects_fences() {
    for i in 0..BODY.len() {
        let mut preview = Preview::new("a".into(), "t", Some(Sources::default()));
        let mut frames = preview.push(&BODY[..i], None, 10);
        frames.extend(preview.push(&BODY[i..], None, 500));
        frames.extend(preview.push("", Some(BODY), 700));
        assert_eq!(frames.iter().filter(|d| d.is_start).count(), 1);
        assert!(frames.iter().all(|d| !d.part.text.contains("Stack(")));
        assert_eq!(
            frames
                .iter()
                .rev()
                .find(|d| d.part.kind == Kind::Line)
                .unwrap()
                .part
                .rows
                .len(),
            2
        );
    }
    assert!(render(&format!("````md\n{BODY}\n````")).is_empty());
    assert_eq!(
        render(&BODY.replace("```\nafter", "after"))
            .last()
            .unwrap()
            .text,
        "after"
    );
}
#[test]
fn untrusted_definitions_never_bind_actions() {
    for s in [
        "Button(\"exec\",\"rm\")",
        "Button(\"details\",1)",
        "Form(\"a\",[[\"hidden\",\"x\",\"optional\",[]]])",
        "GeneratedChart(\"pie\",\"p\",\"\",[\"x\"],[[\"A\",0]])",
        "GeneratedChart(\"line\",\"p\",\"\",[\"x\"],[[\"A\",1,2]])",
    ] {
        let p = render(&format!("```openui\nroot = Stack([{s}])\n```"));
        assert_eq!(p[0].kind, Kind::Unavailable);
    }
    let text = "```openui\nroot = Stack([Form(\"Title\",[[\"single\",\"color\",\"required\",[\"red\",\"blue\"]]]),Button(\"follow_up\",\"\\u4e2d\")])\n```";
    assert_eq!(render(text)[0].fields[0].options, ["red", "blue"]);
    assert!(review(text).contains("中"));
    let mut msg = ChatMessage::text("m", ChatRole::Assistant, text);
    Document::bind(&mut msg, Some(&Sources::default()));
    crate::content_safety::retract_message_in_place(
        &mut msg,
        crate::chat::SafetyRetractionKind::SafetyUnavailable,
    );
    assert!(msg.display.is_none());
}

#[test]
fn closure_flushes_throttled_rows_and_disabled_stream_hides_source() {
    let (a, b) = BODY.split_once(",[\"Feb").unwrap();
    let mut preview = Preview::new("answer".into(), "t", Some(Sources::default()));
    assert_eq!(preview.push(a, None, 0).last().unwrap().part.rows.len(), 1);
    let complete = preview.push(&format!(",[\"Feb{b}"), None, 1);
    assert_eq!(complete[0].part.rows.len(), 2);
    let mut disabled = Preview::new("a".into(), "t", None);
    let mut chunks = Vec::new();
    for ch in BODY.chars() {
        chunks.extend(disabled.push(&ch.to_string(), None, 0))
    }
    chunks.extend(disabled.push("", Some(BODY), 0));
    let parts = chunks.into_iter().map(|d| d.part).collect::<Vec<_>>();
    assert_eq!(Document::readable(&parts), "before\n[Unavailable]\nafter");
    assert_eq!(markdown_only(BODY), "before\n\nafter");
}

#[test]
fn repeated_bad_blocks_have_bounded_fallback_and_preserve_trailing_prose() {
    let parts = render(&("```openui\nx\n```\n".repeat(256) + "end"));
    assert_eq!(parts.len(), 6);
    assert_eq!(parts.last().unwrap().text, "end");
    assert!(serde_json::to_vec(&parts).unwrap().len() < 32768);
}

#[test]
fn only_the_reviewed_idle_response_can_start_a_followup() {
    use crate::agent_loop::{LoopOutcome, committed_input_outcome};
    let mut s = PersistedAgentSession::new(
        "chat",
        "owner",
        "device",
        1,
        desk_agent_protocol::AgentScope {
            granted: vec![],
            expires_at: None,
            policy_name: None,
        },
        "now",
    );
    s.turn_state = TurnState::Idle;
    s.current_turn_id = Some("t".into());
    let mut input = ChatMessage::text("q", ChatRole::User, "budget");
    input.turn_id = s.current_turn_id.clone();
    let mut answer = ChatMessage::text("a", ChatRole::Assistant, BODY);
    answer.turn_id = s.current_turn_id.clone();
    Document::bind(&mut answer, Some(&Sources::default()));
    s.conversation = vec![input, answer];
    let encoded = s.encode_json_for_storage().unwrap();
    s = *PersistedAgentSession::decode_boxed_json(&encoded).unwrap();
    let parts = Document::project(&s.conversation[1], &Sources::default());
    assert_eq!(parts, render(BODY));
    assert_eq!(parts[1].rows.len(), 2);
    assert_eq!(interactive_id(&s).as_deref(), Some("a"));
    let Some(LoopOutcome::Answered(replayed)) = committed_input_outcome(&s, "q") else {
        panic!("expected answer")
    };
    assert!(replayed.contains("Budget") && !replayed.contains("Stack("));
    s.main_stopped = true;
    assert!(interactive_id(&s).is_none());
    s.main_stopped = false;
    s.latest_input_seq += 1;
    assert!(interactive_id(&s).is_none());
    s.handled_input_seq = s.latest_input_seq;
    s.conversation[0].safety_review_status = Some(crate::chat::MessageSafetyReviewStatus::Pending);
    assert!(interactive_id(&s).is_none());
}
