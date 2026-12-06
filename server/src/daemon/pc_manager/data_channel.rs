//! Browser DataChannel classification, permission gating, and worker forwarding.

use std::sync::Arc;

use desk_ipc_protocol::message::{
    ClipboardPayload, FileTransferPayload, InputPayload, OpaqueConnectionPayload, ServiceToWorker,
};
use desk_signal_facade::model::signal::SignalingState;
use tokio::sync::{Mutex, RwLock};
use webrtc::data_channel::RTCDataChannel;
use webrtc::peer_connection::RTCPeerConnection;

use super::frame_timing::{FrameStatsSink, daemon_clock_us};
use super::input_lifecycle::InputLifecycle;
use crate::daemon::worker_manager::WorkerManager;
// =====================================================================
// DataChannel routing daemon → worker
// =====================================================================

/// DataChannel labels the browser opens against the daemon-held PC.
/// Mirrors the constants in `crate::model::data_channel` (kept locally
/// so this module does not depend on that one in tests / docs).
const DC_LABEL_MOUSE: &str = "mouse_event";
const DC_LABEL_MOUSE_MOVE: &str = "mouse_move_event";
const DC_LABEL_KEYBOARD: &str = "keyboard_event";
const DC_LABEL_CLIPBOARD: &str = "clipboard_event";
const DC_LABEL_FILE_TRANSFER: &str = "file_transfer_event";
const DC_LABEL_WHITEBOARD: &str = "whiteboard_event";
const DC_LABEL_CURSOR_SYNC: &str = "cursor_sync_event";
const DC_LABEL_FRAME_STATS: &str = "frame_stats";

/// What to do with a DataChannel message based on its label. Pure
/// classification — no I/O — so it stays cheap to test exhaustively.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum DcRoute {
    /// Mouse non-move events (click / wheel). Gated by `accept_control`.
    Mouse,
    /// High-frequency mouse-move events. Gated by `accept_control`,
    /// kept distinct so the worker can apply move-specific coalescing.
    MouseMove,
    /// Keyboard events. Gated by `accept_control`.
    Keyboard,
    /// Clipboard writes (browser → host). Gated by `accept_clipboard_sync`.
    Clipboard,
    /// File-transfer commands. The worker checks their independent permission.
    FileTransfer,
    /// Whiteboard commands. Gated by `accept_control`.
    Whiteboard,
    /// Cursor-sync DataChannel — the browser doesn't push to it; we
    /// stash the channel handle so the worker→daemon CursorData
    /// path has somewhere to write to.
    CursorSync,
    /// Downstream-only input-to-display samples. The browser opens it
    /// while its stats panel is visible; nothing it sends is read.
    FrameStats,
}

/// Map a DataChannel `label` to its route. Returns `None` for
/// unknown labels so the caller can warn-and-drop without panicking.
pub(super) fn classify_dc_label(label: &str) -> Option<DcRoute> {
    match label {
        DC_LABEL_MOUSE => Some(DcRoute::Mouse),
        DC_LABEL_MOUSE_MOVE => Some(DcRoute::MouseMove),
        DC_LABEL_KEYBOARD => Some(DcRoute::Keyboard),
        DC_LABEL_CLIPBOARD => Some(DcRoute::Clipboard),
        DC_LABEL_FILE_TRANSFER => Some(DcRoute::FileTransfer),
        DC_LABEL_WHITEBOARD => Some(DcRoute::Whiteboard),
        DC_LABEL_CURSOR_SYNC => Some(DcRoute::CursorSync),
        DC_LABEL_FRAME_STATS => Some(DcRoute::FrameStats),
        _ => None,
    }
}

/// Build the `ServiceToWorker` IPC variant a given DcRoute should
/// forward as. Used by the daemon's `on_data_channel.on_message`
/// handler. Only browser→host directions are handled here; the
/// `Clipboard` arm uses `ClipboardWrite` (browser writing to host
/// clipboard); a future browser→host clipboard *request* DC would map
/// to `ClipboardRequest` but the current protocol multiplexes both
/// over the same `clipboard_event` channel and the worker disambiguates
/// by payload, so this always emits `ClipboardWrite`.
pub(super) fn route_to_service_msg(
    route: DcRoute,
    connection_id: &str,
    data: Vec<u8>,
    daemon_rx_us: u64,
) -> ServiceToWorker {
    match route {
        DcRoute::Mouse => ServiceToWorker::MouseInput(InputPayload {
            connection_id: connection_id.to_string(),
            data,
            daemon_rx_us,
        }),
        DcRoute::MouseMove => ServiceToWorker::MouseMoveInput(InputPayload {
            connection_id: connection_id.to_string(),
            data,
            daemon_rx_us,
        }),
        DcRoute::Keyboard => ServiceToWorker::KeyboardInput(InputPayload {
            connection_id: connection_id.to_string(),
            data,
            daemon_rx_us,
        }),
        DcRoute::Clipboard => ServiceToWorker::ClipboardWrite(ClipboardPayload {
            connection_id: connection_id.to_string(),
            data,
        }),
        // FileTransfer is handled separately in
        // `install_browser_dc_message_forwarder` and never reaches
        // `route_to_service_msg`: it rides its own dedicated file lane
        // (see `desk-ipc-protocol::dual_transport`), not the event lane.
        DcRoute::FileTransfer => unreachable!(
            "FileTransfer is routed through WorkerManager::send_file_to_worker, \
             not the event lane"
        ),
        DcRoute::Whiteboard => ServiceToWorker::WhiteboardCommand(OpaqueConnectionPayload {
            connection_id: connection_id.to_string(),
            data,
        }),
        // CursorSync is read-side only; it never produces an IPC
        // message — the caller should not invoke this for it.
        DcRoute::CursorSync => unreachable!("CursorSync DC has no upstream message variant"),
        DcRoute::FrameStats => unreachable!("FrameStats DC has no upstream message variant"),
    }
}

/// Permission gate. Returns `true` if the message should be forwarded
/// to the worker given the current `SignalingState`. Mirrors the
/// per-handler gating that used to live in the worker's `handle_*_event`
/// functions; consolidating it here means the worker can
/// trust every IPC variant it receives — gating is a daemon-side
/// concern only for routes whose access category lines up with a
/// SignalingState flag. `CursorSync` is filtered out before this is
/// called.
///
/// File transfer is its own access category (`allow_file_transfer`),
/// independent of `accept_control` which governs mouse/keyboard. The
/// browser file-management UI opens a *fresh* WebRTC connection that
/// has never requested control, so any daemon-side gate keyed on
/// `accept_control` would silently drop every download/upload. We let
/// file_transfer_event traffic through here and the worker's
/// `FileTransferDispatcher` runs the actual `check_security_permission`
/// per connection (the same per-DC permission cache the worker maintains).
pub(super) async fn route_is_permitted(
    route: DcRoute,
    state: &Arc<RwLock<SignalingState>>,
) -> bool {
    let s = state.read().await;
    // Capability restriction for redeemed-grant and legacy-support sessions is no
    // longer a coarse daemon-side hard-deny door here; it is enforced per
    // capability by the worker- and daemon-side `meet(ceiling, global)` gates
    // (clipboard via the control-grant meet that sets `accept_clipboard_sync`,
    // file transfer / whiteboard via their worker dispatcher gates). This gate now
    // only routes on the runtime grant bits (`accept_control` /
    // `accept_clipboard_sync`), which the ceiling already tightened.
    match route {
        DcRoute::Mouse | DcRoute::MouseMove | DcRoute::Keyboard => s.accept_control,
        DcRoute::Clipboard => s.accept_clipboard_sync,
        DcRoute::FileTransfer => true,
        // Whiteboard rides on the control grant, matching the worker's
        // historical per-handler gating.
        DcRoute::Whiteboard => s.accept_control,
        DcRoute::CursorSync | DcRoute::FrameStats => {
            unreachable!("{route:?} DC has no message route")
        }
    }
}

/// Serialize retirement with inbound file frames on the same worker lane.
async fn end_file_channel(manager: &WorkerManager, connection: &str) {
    let frame = FileTransferPayload {
        connection_id: connection.to_owned(),
        data: serde_json::to_vec(
            &crate::model::file_transfer::FileTransferMessage::CloseFileTransfers,
        )
        .expect("unit command serializes"),
        is_text: true,
        transfer_id: None,
    };
    if let Err(error) = manager
        .send_file_to_connection_worker(connection, frame)
        .await
    {
        log::debug!("File lane already closed for {connection}: {error}");
    }
}

/// Shared output slots populated when browser channels arrive.
pub struct BrowserChannelSlots {
    pub cursor: Arc<RwLock<Option<Arc<RTCDataChannel>>>>,
    pub latest_cursor_payload: Arc<RwLock<Option<String>>>,
    pub clipboard: Arc<RwLock<Option<Arc<RTCDataChannel>>>>,
    pub file_transfer: Arc<RwLock<Option<Arc<RTCDataChannel>>>>,
    pub frame_stats: Arc<FrameStatsSink>,
}

/// Install the daemon's `on_data_channel` callback. Each browser-opened
/// DataChannel either (a) gets its `on_message` wired into the
/// IPC-forwarding closure that ships to the worker via
/// `ServiceToWorker::*`, or (b) for `cursor_sync_event`, has its
/// `Arc<RTCDataChannel>` stashed in the per-connection
/// `cursor_data_channel` slot for cursor-write-back. A third path:
/// `clipboard_event` channels are *both* stashed
/// (so the worker can push back via `WorkerToService::ClipboardRead`)
/// *and* wired with the on_message forwarder (so browser→host writes
/// flow through `ServiceToWorker::ClipboardWrite`).
///
/// Permission gates (`accept_control` / `accept_clipboard_sync`) are
/// checked *here*, before IPC, so the worker side can blindly trust
/// any IPC message it gets — keeping the trust boundary on the daemon
/// side where it belongs.
pub fn register_data_channel_router(
    pc: Arc<RTCPeerConnection>,
    connection_id: String,
    signaling_state: Arc<RwLock<SignalingState>>,
    slots: BrowserChannelSlots,
    worker_mgr: WorkerManager,
    input_lifecycle: Arc<InputLifecycle>,
) {
    let BrowserChannelSlots {
        cursor: cursor_data_channel,
        latest_cursor_payload,
        clipboard: clipboard_data_channel,
        file_transfer: file_transfer_data_channel,
        frame_stats,
    } = slots;
    let file_input = Arc::new(Mutex::new(None));
    pc.on_data_channel(Box::new(move |dc: Arc<RTCDataChannel>| {
        let file_input = file_input.clone();
        let label = dc.label().to_owned();
        let dc_id = dc.id();
        let connection_id = connection_id.clone();
        let signaling_state = Arc::clone(&signaling_state);
        let cursor_data_channel = Arc::clone(&cursor_data_channel);
        let latest_cursor_payload = Arc::clone(&latest_cursor_payload);
        let clipboard_data_channel = Arc::clone(&clipboard_data_channel);
        let frame_stats = Arc::clone(&frame_stats);
        let file_transfer_data_channel = Arc::clone(&file_transfer_data_channel);
        let worker_mgr = worker_mgr.clone();
        let input_lifecycle = input_lifecycle.clone();
        Box::pin(async move {
            log::info!("[DcRouter] {connection_id}: new DataChannel label='{label}' id={dc_id}");
            let route = match classify_dc_label(&label) {
                Some(r) => r,
                None => {
                    log::warn!(
                        "[DcRouter] {connection_id}: unknown DC label '{label}' — dropping channel"
                    );
                    return;
                }
            };
            if route == DcRoute::FrameStats {
                // Downstream-only, like cursor sync: no on_message forwarder
                // and no `route_is_permitted` gate. It carries back only this
                // browser's own input timestamps and host processing spans,
                // so it is allowed for restricted support sessions too.
                frame_stats.attach(dc);
                log::debug!("[DcRouter] {connection_id}: attached frame_stats channel");
                return;
            }
            if route == DcRoute::CursorSync {
                // Read-only cursor-shape write-back: the browser never pushes to
                // this channel (we install no on_message forwarder — hence the
                // early return before `route_is_permitted`). It carries no input
                // injection or exfiltration, so it is intentionally allowed even
                // for restricted temporary-support sessions; the restriction gate
                // in `route_is_permitted` deliberately never sees it.
                let mut slot = cursor_data_channel.write().await;
                *slot = Some(Arc::clone(&dc));
                drop(slot);
                let replay_dc = Arc::clone(&dc);
                let replay_payload = Arc::clone(&latest_cursor_payload);
                let replay_connection_id = connection_id.clone();
                dc.on_open(Box::new(move || {
                    Box::pin(async move {
                        let cached = replay_payload.read().await.clone();
                        if let Some(payload) = cached
                            && let Err(error) = replay_dc.send_text(payload).await
                        {
                            log::warn!(
                                "[DcRouter] {replay_connection_id}: failed to replay cached \
                                 cursor on channel open: {error}"
                            );
                        }
                    })
                }));
                log::info!(
                    "[DcRouter] {connection_id}: stashed cursor_sync_event channel \
                     for worker→daemon cursor write-back"
                );
                return;
            }
            if route == DcRoute::Clipboard {
                let mut slot = clipboard_data_channel.write().await;
                *slot = Some(Arc::clone(&dc));
                log::info!(
                    "[DcRouter] {connection_id}: stashed clipboard_event channel \
                     for worker→daemon clipboard write-back"
                );
                // Fall through to install the on_message forwarder so
                // browser→host writes still flow as ClipboardWrite IPC.
            }
            if route == DcRoute::FileTransfer {
                let token = Arc::as_ptr(&dc) as usize;
                let mut current = file_input.lock().await;
                if current.replace(token).is_some() {
                    file_transfer_data_channel.write().await.take();
                    end_file_channel(&worker_mgr, &connection_id).await;
                }
                *file_transfer_data_channel.write().await = Some(dc.clone());
                drop(current);
                let input = file_input.clone();
                let output = file_transfer_data_channel.clone();
                let manager = worker_mgr.clone();
                let connection = connection_id.clone();
                dc.on_close(Box::new(move || {
                    let (input, output, manager, connection) = (
                        input.clone(),
                        output.clone(),
                        manager.clone(),
                        connection.clone(),
                    );
                    Box::pin(async move {
                        let mut current = input.lock().await;
                        if *current == Some(token) {
                            current.take();
                            output.write().await.take();
                            end_file_channel(&manager, &connection).await;
                        }
                    })
                }));
                log::info!(
                    "[DcRouter] {connection_id}: stashed file_transfer_event channel \
                     for worker→daemon file write-back"
                );
                // Fall through to install the on_message forwarder so
                // browser→host commands and chunks flow over the
                // dedicated file lane (not the event lane) via
                // `WorkerManager::send_file_to_worker` — see the
                // FileTransfer special case inside the forwarder.
            }
            let input_token = Arc::as_ptr(&dc) as usize;
            if matches!(
                route,
                DcRoute::Mouse | DcRoute::MouseMove | DcRoute::Keyboard
            ) {
                input_lifecycle
                    .state
                    .lock()
                    .await
                    .register_channel(&label, input_token);
                let open_lifecycle = input_lifecycle.clone();
                let open_label = label.clone();
                dc.on_open(Box::new(move || {
                    let lifecycle = open_lifecycle.clone();
                    let label = open_label.clone();
                    Box::pin(async move {
                        lifecycle
                            .state
                            .lock()
                            .await
                            .set_channel_open(&label, input_token, true);
                    })
                }));
                let close_lifecycle = input_lifecycle.clone();
                let close_label = label.clone();
                let close_worker = worker_mgr.clone();
                let close_connection = connection_id.clone();
                dc.on_close(Box::new(move || {
                    let lifecycle = close_lifecycle.clone();
                    let label = close_label.clone();
                    let worker = close_worker.clone();
                    let connection = close_connection.clone();
                    Box::pin(async move {
                        let mut state = lifecycle.state.lock().await;
                        if state.set_channel_open(&label, input_token, false) {
                            lifecycle
                                .release_locked(&mut state, &connection, Some(&worker))
                                .await;
                        }
                    })
                }));
            }
            install_browser_dc_message_forwarder(
                dc,
                connection_id,
                route,
                signaling_state,
                worker_mgr,
                input_lifecycle,
                file_input,
            );
        })
    }));
}

/// Install the per-DC `on_message` callback that gates on
/// `signaling_state` and forwards bytes to the worker via the worker
/// manager's IPC sender. Pulled out of the closure body so the routing
/// logic is unit-testable in isolation (the closure itself can't be
/// unit-tested without spinning up a full PC).
fn install_browser_dc_message_forwarder(
    dc: Arc<RTCDataChannel>,
    connection_id: String,
    route: DcRoute,
    signaling_state: Arc<RwLock<SignalingState>>,
    worker_mgr: WorkerManager,
    input_lifecycle: Arc<InputLifecycle>,
    file_input: Arc<Mutex<Option<usize>>>,
) {
    let input_label = dc.label().to_owned();
    let input_token = Arc::as_ptr(&dc) as usize;
    dc.on_message(Box::new(
        move |msg: webrtc::data_channel::data_channel_message::DataChannelMessage| {
            let connection_id = connection_id.clone();
            let signaling_state = Arc::clone(&signaling_state);
            let worker_mgr = worker_mgr.clone();
            let input_lifecycle = input_lifecycle.clone();
            let input_label = input_label.clone();
            let file_input = file_input.clone();
            let daemon_rx_us = daemon_clock_us();
            let bytes = msg.data.to_vec();
            let is_text = msg.is_string;
            Box::pin(async move {
                if matches!(
                    route,
                    DcRoute::Mouse | DcRoute::MouseMove | DcRoute::Keyboard
                ) {
                    let input = input_lifecycle.state.lock().await;
                    if !input.can_forward()
                        || !input.is_current_channel(&input_label, input_token)
                        || !route_is_permitted(route, &signaling_state).await
                    {
                        return;
                    }
                    let svc_msg = route_to_service_msg(route, &connection_id, bytes, daemon_rx_us);
                    if let Err(error) = worker_mgr
                        .send_to_interactive_connection_worker(&connection_id, svc_msg)
                        .await
                    {
                        log::warn!("[DcRouter] {connection_id}: input forwarding failed: {error}");
                    }
                    return;
                }
                if !route_is_permitted(route, &signaling_state).await {
                    log::debug!(
                        "[DcRouter] {connection_id}: dropped {route:?} message (permission denied)"
                    );
                    return;
                }
                // FileTransfer rides its own dedicated lane — see
                // `desk-ipc-protocol::dual_transport`. Routing it
                // through `send_to_worker` (event lane) would put the
                // GB-scale download bytes back into the same queue as
                // heartbeats / manager responses, which is exactly the
                // HOL-blocking regression fix-2026-05-05 forbids.
                if route == DcRoute::FileTransfer {
                    // Browser → daemon file-transfer chunks/control don't
                    // carry an IPC-visible transfer_id: the routing key is
                    // either a binary header (first 36 bytes) the worker
                    // parses, or a JSON envelope it deserializes. The
                    // daemon stays protocol-agnostic and forwards the
                    // payload verbatim with `transfer_id: None`. Only the
                    // reverse direction (worker → daemon) sets the field,
                    // and only so the writer task can scope a `dc.send`
                    // failure when reporting `FileTransferSendFailed`.
                    let current = file_input.lock().await;
                    if *current != Some(input_token) {
                        return;
                    }
                    let payload = FileTransferPayload {
                        connection_id: connection_id.clone(),
                        data: bytes,
                        is_text,
                        transfer_id: None,
                    };
                    if let Err(e) = worker_mgr
                        .send_file_to_connection_worker(&connection_id, payload)
                        .await
                    {
                        // Possible causes: worker not yet up (file lane
                        // not yet ready) or peer crashed mid-stream.
                        // Either way the browser's SCTP timeout will
                        // surface the failure to the user; we simply
                        // log and drop the command here.
                        log::warn!(
                            "[DcRouter] {connection_id}: failed to forward FileTransfer \
                             to worker via file lane: {e}"
                        );
                    }
                    return;
                }
                let svc_msg = route_to_service_msg(route, &connection_id, bytes, daemon_rx_us);
                let result = worker_mgr
                    .send_to_connection_worker(&connection_id, svc_msg)
                    .await;
                if let Err(e) = result {
                    log::warn!(
                        "[DcRouter] {connection_id}: failed to forward {route:?} to worker: {e}"
                    );
                }
            })
        },
    ));
}
