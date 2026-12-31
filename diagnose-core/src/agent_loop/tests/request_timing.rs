use super::*;

thread_local! {
    static CAPTURE: RefCell<Option<Vec<String>>> = const { RefCell::new(None) };
}

struct Capture;
impl log::Log for Capture {
    fn enabled(&self, metadata: &log::Metadata<'_>) -> bool {
        metadata.target() == "agent_request_timing"
            && CAPTURE.with(|lines| lines.borrow().is_some())
    }

    fn log(&self, record: &log::Record<'_>) {
        if self.enabled(record.metadata()) {
            CAPTURE.with(|lines| {
                lines
                    .borrow_mut()
                    .as_mut()
                    .unwrap()
                    .push(record.args().to_string())
            });
        }
    }

    fn flush(&self) {}
}

#[tokio::test]
async fn actual_planning_emits_one_summary_without_prompt_data() {
    log::set_logger(&Capture).unwrap();
    log::set_max_level(log::LevelFilter::Info);
    CAPTURE.with(|lines| *lines.borrow_mut() = Some(Vec::new()));
    let sess = MemSession::default();
    let model = ScriptModel {
        turns: RefCell::new([answer("all good")].into()),
        requests: Rc::new(RefCell::new(vec![])),
    };
    let tools = RecordingTools {
        calls: Rc::new(RefCell::new(vec![])),
        reply: "x".into(),
    };
    let clock = || "2026-06-20T00:00:01Z".to_string();
    run_agent_turn(
        &deps(&sess, &model, &tools, &[], &clock),
        claim(),
        ChatMessage::text("u", ChatRole::User, "private-prompt-marker"),
        &mut NullTurnSink,
    )
    .await
    .unwrap();
    let request = model.requests.borrow_mut().pop().unwrap();
    request.timing.outbound();
    request.timing.outbound();
    drop(request);
    let lines = CAPTURE.with(|lines| lines.borrow_mut().take().unwrap());
    assert_eq!(lines.len(), 1);
    let line = &lines[0];
    for field in [
        "outbound=true",
        "base_n=1",
        "context_n=1",
        "final_n=1",
        "manifest_n=1",
    ] {
        assert!(line.split_whitespace().any(|part| part == field), "{line}");
    }
    assert!(!line.contains("private-prompt-marker"));
}
