//! The cutoff and normal dispatch share one synchronous enqueue boundary,
//! including a command queued from inside the execution capacity lock.
use super::*;
use crate::desktop_interrupt::DesktopFence;
use desk_agent_protocol::desktop_assistance::InterruptDesktopActionsPayload;

#[derive(Default)]
struct State {
    fence: DesktopFence,
    pending: HashMap<String, (WorkerIncarnation, oneshot::Sender<bool>)>,
}

#[derive(Clone, Default)]
pub(super) struct DesktopInterrupts(Arc<StdMutex<State>>);

impl DesktopInterrupts {
    pub(super) fn send(
        &self,
        tx: &mpsc::UnboundedSender<ServiceToWorker>,
        msg: ServiceToWorker,
    ) -> Result<(), &'static str> {
        let state = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if state.fence.rejects(&msg) {
            return Err("desktop action was revoked");
        }
        tx.send(msg).map_err(|_| "worker queue closed")
    }
}

pub(crate) struct ExecSender(
    pub(super) DesktopInterrupts,
    pub(super) mpsc::UnboundedSender<ServiceToWorker>,
);

impl ExecSender {
    pub(crate) fn send(&self, msg: ServiceToWorker) -> Result<(), &'static str> {
        self.0.send(&self.1, msg)
    }
}

struct Pending<'a> {
    table: &'a DesktopInterrupts,
    ids: Vec<String>,
}

impl Drop for Pending<'_> {
    fn drop(&mut self) {
        let mut state = self.table.0.lock().unwrap_or_else(|e| e.into_inner());
        for id in &self.ids {
            state.pending.remove(id);
        }
    }
}

impl WorkerManager {
    pub(crate) async fn interrupt_desktop_actions(
        &self,
        interrupt: InterruptDesktopActionsPayload,
    ) -> bool {
        let mut cleanup = Pending {
            table: &self.desktop_interrupts,
            ids: vec![],
        };
        let mut replies = vec![];
        {
            let inner = self.inner.lock().await;
            let mut state = self
                .desktop_interrupts
                .0
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            state.fence.apply(&interrupt);
            let residents = inner
                .resident_workers
                .iter()
                .filter(|(key, _)| key.desktop != DesktopTarget::WindowsWinlogon)
                .map(|(_, worker)| worker);
            for worker in inner.active_worker.iter().chain(residents) {
                let request_id = uuid::Uuid::new_v4().to_string();
                let (tx, rx) = oneshot::channel();
                cleanup.ids.push(request_id.clone());
                if worker
                    .ipc_tx
                    .send(ServiceToWorker::InterruptDesktopActions {
                        request_id: request_id.clone(),
                        interrupt: interrupt.clone(),
                    })
                    .is_ok()
                {
                    state.pending.insert(request_id, (worker.incarnation, tx));
                }
                replies.push(rx);
            }
        }
        if replies.is_empty() {
            return false;
        }
        tokio::time::timeout(Duration::from_secs(2), async {
            for reply in replies {
                if !reply.await.unwrap_or(false) {
                    return false;
                }
            }
            true
        })
        .await
        .unwrap_or(false)
    }

    pub(crate) fn complete_desktop_interrupt(
        &self,
        incarnation: WorkerIncarnation,
        id: &str,
        applied: bool,
    ) {
        let mut state = self
            .desktop_interrupts
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if state
            .pending
            .get(id)
            .is_some_and(|(source, _)| *source == incarnation)
            && let Some((_, tx)) = state.pending.remove(id)
        {
            let _ = tx.send(applied);
        }
    }
}
