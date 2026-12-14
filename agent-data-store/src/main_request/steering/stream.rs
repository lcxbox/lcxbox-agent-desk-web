//! The database selects the winning attempt. Only that attempt opens the
//! browser stream, after its first planning dispatch has committed.
use desk_agent_protocol::{
    agent_event::{AgentEvent, AgentEventKind},
    ai_agent::MainRequestFailure,
};
use desk_diagnose_core::model_profile::ModelUseCase;
use std::cell::{Cell, OnceCell};
use tokio::sync::mpsc::{UnboundedSender, WeakUnboundedSender};

struct Stream {
    head: String,
    turn: String,
    session: String,
    revision: u64,
    sender: OnceCell<WeakUnboundedSender<AgentEvent>>,
    next: Cell<u32>,
    receipt_conflict: Cell<bool>,
}

tokio::task_local! {
    static STREAM: Box<Stream>;
}

/// The failure classification applies only if the database still holds this
/// unclaimed input. A successful dispatch clears the pending row.
pub async fn attempt<F: Future>(
    row: &super::request::Model,
    work: F,
) -> (F::Output, MainRequestFailure) {
    let Some(head) = &row.steering_head_id else {
        return (work.await, MainRequestFailure::ActivationFailed);
    };
    let stream = Box::new(Stream {
        head: head.clone(),
        turn: format!("steer-{head}"),
        session: row.conversation_id.clone(),
        revision: row.input_revision.expect("admitted steering revision") as u64,
        sender: OnceCell::new(),
        next: Cell::new(0),
        receipt_conflict: Cell::new(false),
    });
    STREAM
        .scope(stream, async {
            let result = work.await;
            let reason = if STREAM.with(|s| s.receipt_conflict.get()) {
                MainRequestFailure::SourceUnavailable
            } else {
                MainRequestFailure::ActivationFailed
            };
            (result, reason)
        })
        .await
}

/// Replay compares the accepted input with its prepared context. Repeating an
/// incompatible receipt cannot repair it. Database errors never enter here.
pub fn note_receipt_conflict() {
    let _ = STREAM.try_with(|s| {
        s.receipt_conflict.set(true);
        log::warn!(
            "agent adjustment request={} input_revision={} reason=receipt_conflict",
            s.head,
            s.revision
        );
    });
}

pub fn turn_id() -> Option<String> {
    STREAM.try_with(|stream| stream.turn.clone()).ok()
}

pub fn preparing() -> bool {
    STREAM
        .try_with(|stream| stream.next.get() == 0)
        .unwrap_or(false)
}

impl Stream {
    fn emit(&self, sender: &UnboundedSender<AgentEvent>, mut event: AgentEvent) {
        event.main_request_id = Some(self.head.clone());
        event.main_request_session_id = Some(self.session.clone());
        event.input_revision = Some(self.revision);
        event.turn_id = Some(self.turn.clone());
        event.seq = self.next.get();
        self.next.set(event.seq + 1);
        let _ = sender.send(event);
    }
}

/// A weak sender cannot keep the forwarder alive when preparation exits.
pub fn forward(sender: &UnboundedSender<AgentEvent>, event: AgentEvent) {
    if STREAM.try_with(|_| ()).is_err() {
        let _ = sender.send(event);
        return;
    }
    STREAM.with(|stream| {
        if event.kind == AgentEventKind::TurnStarted {
            let _ = stream.sender.set(sender.downgrade());
        } else if stream.next.get() != 0 {
            stream.emit(sender, event);
        }
    });
}

pub fn dispatched(use_case: ModelUseCase) {
    if use_case != ModelUseCase::Agent {
        return;
    }
    let _ = STREAM.try_with(|stream| {
        if stream.next.get() == 0
            && let Some(sender) = stream.sender.get().and_then(WeakUnboundedSender::upgrade)
        {
            stream.emit(
                &sender,
                AgentEvent::turn_started(&stream.head, 0, stream.turn.clone()),
            );
        }
    });
}
