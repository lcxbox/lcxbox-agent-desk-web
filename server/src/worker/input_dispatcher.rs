//! # Worker-side input dispatcher
//!
//! Per-`connection_id` mouse / keyboard injection handlers. The
//! daemon's `on_data_channel` router (see `daemon::pc_manager::
//! register_data_channel_router`) gates on
//! `signaling_state.accept_control` and forwards the raw browser DC
//! payload as `ServiceToWorker::MouseInput` / `MouseMoveInput` /
//! `KeyboardInput`. This module owns the actual injection: it
//! constructs the platform `MouseEventHandler` /
//! `KeyboardEventHandler` from `desk-input-injection` and dispatches
//! decoded events into them.
//!
//! ## Lifecycle
//!
//! - `start_connection(payload)` is called from the worker IPC loop
//!   when `ServiceToWorker::StartMedia` arrives. It instantiates the
//!   per-connection handlers eagerly so the very first input event
//!   doesn't pay handler-construction latency.
//! - `dispatch_*` is called from the same IPC loop when the matching
//!   `ServiceToWorker::*Input` arrives. Decoding errors are logged
//!   and dropped — the IPC loop must remain alive for subsequent
//!   inputs.
//! - `stop_connection(connection_id)` releases the per-connection
//!   handlers when `StopMedia` arrives or the worker is shutting down.
//!
//! ## Display dimensions
//!
//! The `MouseEventHandler` needs the captured monitor's *rectangle*
//! (left / top / width / height in virtual desktop space) so it can map
//! the browser's normalised cursor coordinates onto SendInput's pixel
//! grid AND translate by the monitor's offset. Off-origin monitors —
//! a second physical screen or an IDD virtual display attached to the
//! right of the primary — have a non-zero `left`; without it the
//! cursor always lands on the primary.
//!
//! The geometry is derived from `payload.video_device`: that is the
//! GDI device name the browser picked, so the rect that matches it is
//! the surface the user actually sees. When no device is selected
//! (legal during the fresh-install pre-pick state) we fall back to the
//! first attached display from the platform geometry source exposed by
//! `desk_capture_engine::list_desktop_geometry()`.
//! Display reconfiguration during a session (resolution change, monitor
//! add) is handled by killing the connection — the browser
//! re-establishes and we re-query. Live resolution change mid-session
//! is out of scope.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex};

use desk_capture_engine::image_capture::image_capture_factory::list_desktop_geometry;
use desk_input_injection::keyboard_event::keyboard_event_factory::create_keyboard_event_handler;
use desk_input_injection::model::data_channel::{
    KeyboardEventData, KeyboardEventHandler, MouseEventData, MouseEventHandler,
};
use desk_input_injection::model::geometry::{
    MonitorGeometry, SharedMonitorGeometry, shared as shared_geometry,
};
use desk_input_injection::mouse_event::mouse_event_factory::create_mouse_event_handler;
use desk_ipc_protocol::message::{
    InputPayload, ReleaseInputStatePayload, StartMediaPayload, StopMediaPayload,
};
use desk_signal_facade::model::desk_settings::DeskSettings;
use desk_signal_facade::model::image_capture::DisplayInfo;
#[cfg(target_os = "linux")]
use desk_wayland_portal::WaylandPortalBroker;
use log::{debug, error, info, warn};

/// Per-connection injection state. Mirrors the per-DC `Arc<Mutex<...>>`
/// pattern used by the legacy `service::mouse_event` /
/// `service::keyboard_event` handlers; the difference is the dispatcher
/// constructs them at `StartMedia` time rather than at first DC open.
struct ConnectionInputState {
    generation: u64,
    connection_epoch: String,
    mouse: Box<dyn MouseEventHandler + Send + Sync>,
    keyboard: Box<dyn KeyboardEventHandler + Send + Sync>,
    pressed_mouse_buttons: HashSet<i32>,
    last_mouse_event: Option<MouseEventData>,
    pressed_keys: HashMap<String, KeyboardEventData>,
    /// Last sequence number observed for mouse events. Discards late
    /// out-of-order packets to match the legacy `handle_mouse_event`
    /// behaviour (browser sends `sequence_number` to deduplicate
    /// retransmits / late deliveries).
    last_mouse_seq: u64,
    /// Hot-updatable captured-monitor rect. The clone held here is the
    /// **same** `Arc<RwLock<...>>` the platform mouse handler holds —
    /// writing to it through this struct is immediately visible to the
    /// next mouse event. Mutated by `refresh_geometry` /
    /// `retarget_connection`.
    geometry: SharedMonitorGeometry,
    /// `\\.\DISPLAYn` device name the connection currently captures.
    /// Required to scope `refresh_geometry(Some(device_name))` to the
    /// right connections after IDD `SetMode`, and re-written by
    /// `retarget_connection` after virtual display Attach / Detach.
    video_device: Option<String>,
}

/// RAII guard that suppresses remote pure mouse-move events during one atomic
/// `RawInput` cursor step so cursor positioning is never disturbed mid-step.
pub struct RawInputCursorSuppressGuard {
    flag: Arc<AtomicBool>,
}

impl Drop for RawInputCursorSuppressGuard {
    fn drop(&mut self) {
        self.flag.store(false, Ordering::Release);
    }
}

/// Worker-side input dispatcher. Cheap to clone (`Arc` inside) so the
/// IPC loop can take a clone for each branch.
#[derive(Clone)]
pub struct InputDispatcher {
    /// Shared Portal owner used only when the daemon froze this connection's
    /// input mode to `portal`. Mode selection itself comes from each
    /// `StartMediaPayload`; the worker never re-resolves `auto`.
    #[cfg(target_os = "linux")]
    portal_broker: Option<Arc<WaylandPortalBroker>>,
    raw_input_cursor_suppress: Arc<AtomicBool>,
    inner: Arc<StdMutex<HashMap<String, ConnectionInputState>>>,
}

impl InputDispatcher {
    pub fn new(_desk_settings: DeskSettings) -> Self {
        #[cfg(target_os = "linux")]
        {
            Self::new_with_portal(_desk_settings, None)
        }
        #[cfg(not(target_os = "linux"))]
        Self {
            raw_input_cursor_suppress: Arc::new(AtomicBool::new(false)),
            inner: Arc::new(StdMutex::new(HashMap::new())),
        }
    }

    #[cfg(target_os = "linux")]
    pub fn new_with_portal(
        _desk_settings: DeskSettings,
        portal_broker: Option<Arc<WaylandPortalBroker>>,
    ) -> Self {
        Self {
            portal_broker,
            raw_input_cursor_suppress: Arc::new(AtomicBool::new(false)),
            inner: Arc::new(StdMutex::new(HashMap::new())),
        }
    }

    /// Suppress remote pure mouse-move injection until the returned guard drops.
    pub fn suppress_pure_mouse_moves(&self) -> RawInputCursorSuppressGuard {
        self.raw_input_cursor_suppress
            .store(true, Ordering::Release);
        RawInputCursorSuppressGuard {
            flag: Arc::clone(&self.raw_input_cursor_suppress),
        }
    }

    /// Whether remote pure mouse moves are currently suppressed by an atomic
    /// `RawInput` cursor step.
    pub fn is_cursor_move_suppressed(&self) -> bool {
        self.raw_input_cursor_suppress.load(Ordering::Acquire)
    }

    /// Construct per-connection input handlers. Called from
    /// `ServiceToWorker::StartMedia`; the dispatcher reuses the
    /// payload `connection_id` as its key so the lifecycle matches
    /// the media producer's exactly.
    ///
    /// On handler construction failure the connection is left without
    /// input — input messages will warn-and-drop until the daemon
    /// either reissues StartMedia (no current trigger) or the
    /// connection terminates. Failure is rare in practice (Windows
    /// SendInput initialisation does not fail) but is handled
    /// gracefully so a transient capture-engine glitch does not crash
    /// the worker.
    pub fn start_connection(&self, payload: &StartMediaPayload) {
        self.start_connection_with_generation(payload, 0);
    }

    pub fn start_connection_with_generation(&self, payload: &StartMediaPayload, generation: u64) {
        let (left, top, width, height) =
            display_geometry_for_device(payload.video_device.as_deref());
        let geometry = shared_geometry(MonitorGeometry::new(left, top, width, height));
        #[cfg(target_os = "linux")]
        let wayland_mode = Some(
            payload
                .resolved_wayland_control_mode
                .unwrap_or(desk_signal_facade::model::desk_settings::LinuxInputControlMode::None)
                .as_str(),
        );
        #[cfg(not(target_os = "linux"))]
        let wayland_mode = None;
        #[cfg(target_os = "linux")]
        let portal = self
            .portal_broker
            .as_ref()
            .and_then(|broker| broker.try_borrow_input().ok())
            .map(|(_, sender)| sender);
        let mouse = match create_mouse_event_handler(
            geometry.clone(),
            wayland_mode,
            #[cfg(target_os = "linux")]
            portal.clone(),
        ) {
            Ok(h) => h,
            Err(e) => {
                error!(
                    "[InputDispatcher] {}: mouse handler init failed: {e}; \
                     mouse input will be dropped for this connection",
                    payload.connection_id
                );
                return;
            }
        };
        let keyboard = match create_keyboard_event_handler(
            wayland_mode,
            #[cfg(target_os = "linux")]
            portal,
        ) {
            Ok(h) => h,
            Err(e) => {
                error!(
                    "[InputDispatcher] {}: keyboard handler init failed: {e}; \
                     keyboard input will be dropped for this connection",
                    payload.connection_id
                );
                return;
            }
        };
        let mut map = self.inner.lock().expect("input dispatcher lock poisoned");
        let prev = map.insert(
            payload.connection_id.clone(),
            ConnectionInputState {
                connection_epoch: payload.connection_epoch.clone(),
                generation,
                mouse,
                keyboard,
                pressed_mouse_buttons: HashSet::new(),
                last_mouse_event: None,
                pressed_keys: HashMap::new(),
                last_mouse_seq: 0,
                geometry,
                video_device: payload.video_device.clone(),
            },
        );
        if let Some(mut previous) = prev {
            release_input_state(&mut previous, &payload.connection_id);
            warn!(
                "[InputDispatcher] {}: replaced existing input handlers (duplicate StartMedia?)",
                payload.connection_id
            );
        }
        info!(
            "[InputDispatcher] {}: input handlers ready (rect=({},{},{}x{}), device={:?}, wayland_mode={:?})",
            payload.connection_id,
            left,
            top,
            width,
            height,
            payload.video_device.as_deref(),
            wayland_mode
        );
    }

    /// Refresh the shared geometry of one or more connections in
    /// response to a display reconfiguration. Re-queries the GDI
    /// display list once and writes new rects atomically into the
    /// matching connections' `SharedMonitorGeometry` — handlers pick
    /// up the new value on the next mouse event without being
    /// rebuilt.
    ///
    /// - `device_name = Some(name)`: only refresh connections whose
    ///   `video_device == Some(name)`. Used after IDD `SetMode` apply
    ///   when the worker knows exactly which display changed.
    /// - `device_name = None`: refresh every connection. Used for
    ///   `WM_DISPLAYCHANGE` (the OS broadcast doesn't tell us which
    ///   display moved, so we refresh all).
    pub fn refresh_geometry(&self, device_name: Option<&str>) {
        let displays = enumerate_attached_displays();
        let map = self.inner.lock().expect("input dispatcher lock poisoned");
        refresh_geometry_in(&map, &displays, device_name);
    }

    /// Snapshot of the currently active connection ids. Used by the
    /// Wayland display-change path, which resolves each connection's
    /// captured surface against the live `wl_output` list rather than
    /// re-enumerating via the portal (which would pop a picker).
    pub fn connection_ids(&self) -> Vec<String> {
        let map = self.inner.lock().expect("input dispatcher lock poisoned");
        map.keys().cloned().collect()
    }

    /// Overwrite one connection's captured-monitor rect in place.
    /// Unknown ids are a no-op (the connection may have stopped between
    /// the snapshot and this call). Used by the Wayland refresh once the
    /// captured surface has been matched to its current output geometry.
    pub fn set_connection_geometry(&self, connection_id: &str, rect: (i32, i32, i32, i32)) {
        let map = self.inner.lock().expect("input dispatcher lock poisoned");
        set_connection_geometry_in(&map, connection_id, rect);
    }

    pub fn set_connection_geometry_if_current(
        &self,
        connection_id: &str,
        generation: u64,
        rect: (i32, i32, i32, i32),
    ) {
        if rect.2 <= 0 || rect.3 <= 0 {
            return;
        }
        let map = self.inner.lock().expect("input dispatcher lock poisoned");
        let Some(state) = map.get(connection_id) else {
            return;
        };
        if state.generation != generation {
            return;
        }
        let mut geometry = state.geometry.write().expect("monitor geometry poisoned");
        *geometry = MonitorGeometry::new(rect.0, rect.1, rect.2, rect.3);
    }

    pub fn set_connection_generation_if_present(&self, connection_id: &str, generation: u64) {
        let mut map = self.inner.lock().expect("input dispatcher lock poisoned");
        if let Some(state) = map.get_mut(connection_id) {
            state.generation = generation;
        }
    }

    /// Retarget one connection to a new video device — used after a
    /// virtual display Attach/Detach swaps the capture target. Updates
    /// both `video_device` and `geometry` in place; preserves
    /// `last_mouse_seq` and the underlying mouse/keyboard handlers
    /// (they hold the same `SharedMonitorGeometry` Arc, so the
    /// in-place write is automatically visible).
    pub fn retarget_connection(&self, payload: &StartMediaPayload) {
        let displays = enumerate_attached_displays();
        let mut map = self.inner.lock().expect("input dispatcher lock poisoned");
        retarget_connection_in(&mut map, &displays, payload);
    }

    /// Drop per-connection input handlers. Called from
    /// `ServiceToWorker::StopMedia`. No-op on unknown id.
    pub fn stop_connection(&self, payload: &StopMediaPayload) {
        let mut map = self.inner.lock().expect("input dispatcher lock poisoned");
        if map
            .get(&payload.connection_id)
            .is_some_and(|state| state.connection_epoch == payload.connection_epoch)
            && let Some(mut state) = map.remove(&payload.connection_id)
        {
            release_input_state(&mut state, &payload.connection_id);
        }
    }

    /// Releases held input while retaining geometry and platform handlers.
    pub fn release_connection_inputs(&self, payload: &ReleaseInputStatePayload) {
        let mut map = self.inner.lock().expect("input dispatcher lock poisoned");
        if let Some(state) = map.get_mut(&payload.connection_id)
            && state.connection_epoch == payload.connection_epoch
        {
            release_input_state(state, &payload.connection_id);
        }
    }

    /// Drop per-connection input handlers when only the logical connection id
    /// is available (for example when a Wayland portal session disappears and
    /// invalidates every generation at once).
    pub fn stop_connection_by_id(&self, connection_id: &str) {
        let mut map = self.inner.lock().expect("input dispatcher lock poisoned");
        if let Some(mut state) = map.remove(connection_id) {
            release_input_state(&mut state, connection_id);
            info!(
                "[InputDispatcher] {}: input handlers released",
                connection_id
            );
        }
    }

    /// Drop input handlers only when they still belong to the cancelled
    /// media-start generation. A replacement StartMedia for the same id may
    /// already have installed newer handlers by the time cancellation is
    /// observed.
    pub fn stop_connection_if_generation(&self, connection_id: &str, generation: u64) {
        let mut map = self.inner.lock().expect("input dispatcher lock poisoned");
        if map
            .get(connection_id)
            .is_some_and(|state| state.generation == generation)
        {
            if let Some(mut state) = map.remove(connection_id) {
                release_input_state(&mut state, connection_id);
            }
            info!(
                "[InputDispatcher] {connection_id}: cancelled-generation input handlers released"
            );
        }
    }

    /// Drop every per-connection input handler. Called from worker
    /// shutdown so injection threads do not outlive the worker.
    pub fn shutdown(&self) {
        let mut map = self.inner.lock().expect("input dispatcher lock poisoned");
        for (connection_id, mut state) in map.drain() {
            release_input_state(&mut state, &connection_id);
        }
    }

    /// Decode + inject a mouse non-move event. Late out-of-order
    /// packets (sequence_number < last) are silently dropped.
    ///
    /// Returns the event's controller `client_time` once the platform
    /// handler accepted it, so the caller can echo that input with the next
    /// video frame. Undecodable, stale, unrouted and failed events return
    /// `None`.
    pub fn dispatch_mouse(&self, payload: &InputPayload) -> Option<f64> {
        let event = decode_mouse(&payload.data)?;
        let mut map = self.inner.lock().expect("input dispatcher lock poisoned");
        let state = match map.get_mut(&payload.connection_id) {
            Some(s) => s,
            None => {
                debug!(
                    "[InputDispatcher] {}: mouse event for unknown connection — dropping",
                    payload.connection_id
                );
                return None;
            }
        };
        if let Some(seq) = event.sequence_number
            && seq > 0
        {
            if seq < state.last_mouse_seq {
                return None;
            }
            state.last_mouse_seq = seq;
        }
        match state.mouse.handle_mouse_event(&event) {
            Ok(()) => {
                state.last_mouse_event = Some(event.clone());
                match event.event.as_str() {
                    "mousedown" => {
                        state.pressed_mouse_buttons.insert(event.button);
                    }
                    "mouseup" => {
                        state.pressed_mouse_buttons.remove(&event.button);
                    }
                    _ => {}
                }
                event.client_time
            }
            Err(e) => {
                error!(
                    "[InputDispatcher] {}: mouse event injection failed: {e}",
                    payload.connection_id
                );
                None
            }
        }
    }

    /// Decode + inject a mouse-move event. Pure hover moves (no buttons pressed,
    /// not a click/wheel/drag) do NOT preempt AI and are briefly suppressed
    /// while an atomic `RawInput` cursor step owns the pointer.
    pub fn dispatch_mouse_move(&self, payload: &InputPayload) -> Option<f64> {
        self.dispatch_mouse_move_classified(payload).0
    }

    /// Same as [`Self::dispatch_mouse_move`], also returning whether the event
    /// represents active human input (drag/click/wheel) that must preempt AI.
    pub fn dispatch_mouse_move_classified(&self, payload: &InputPayload) -> (Option<f64>, bool) {
        let Some(event) = decode_mouse(&payload.data) else {
            return (None, false);
        };
        let is_pure_move = event.event == "mousemove"
            && event.buttons == 0
            && event.delta_x == 0.0
            && event.delta_y == 0.0;
        let has_pressed_button = {
            let map = self.inner.lock().expect("input dispatcher lock poisoned");
            map.get(&payload.connection_id)
                .is_some_and(|state| !state.pressed_mouse_buttons.is_empty())
        };
        if is_pure_move && !has_pressed_button && self.is_cursor_move_suppressed() {
            return (None, false);
        }
        let client_time = self.dispatch_mouse(payload);
        let should_preempt = !is_pure_move || has_pressed_button;
        (client_time, should_preempt)
    }

    /// Decode + inject a keyboard event. Returns the event's controller
    /// `client_time` once the platform handler accepted it; see
    /// [`Self::dispatch_mouse`].
    pub fn dispatch_keyboard(&self, payload: &InputPayload) -> Option<f64> {
        let event = decode_keyboard(&payload.data)?;
        let mut map = self.inner.lock().expect("input dispatcher lock poisoned");
        let state = match map.get_mut(&payload.connection_id) {
            Some(s) => s,
            None => {
                debug!(
                    "[InputDispatcher] {}: keyboard event for unknown connection — dropping",
                    payload.connection_id
                );
                return None;
            }
        };
        match state.keyboard.handle_keyboard_event(&event) {
            Ok(()) => {
                let client_time = event.client_time;
                let key = keyboard_identity(&event);
                match event.event.as_str() {
                    "keydown" => {
                        state.pressed_keys.insert(key, event);
                    }
                    "keyup" => {
                        state.pressed_keys.remove(&key);
                    }
                    _ => {}
                }
                client_time
            }
            Err(e) => {
                error!(
                    "[InputDispatcher] {}: keyboard event injection failed: {e}",
                    payload.connection_id
                );
                None
            }
        }
    }
}

fn keyboard_identity(event: &KeyboardEventData) -> String {
    if event.code.is_empty() {
        format!("key_code:{}", event.key_code)
    } else {
        event.code.clone()
    }
}

fn release_input_state(state: &mut ConnectionInputState, connection_id: &str) {
    let mut last_mouse = state.last_mouse_event.clone().unwrap_or_default();
    last_mouse.event = "mouseup".to_string();
    last_mouse.buttons = 0;
    last_mouse.alt_key = false;
    last_mouse.delta_x = 0.0;
    last_mouse.delta_y = 0.0;
    last_mouse.sequence_number = None;
    for button in state.pressed_mouse_buttons.drain() {
        last_mouse.button = button;
        if let Err(error) = state.mouse.handle_mouse_event(&last_mouse) {
            warn!("[InputDispatcher] {connection_id}: mouse release failed: {error}");
        }
    }

    for (_, mut event) in state.pressed_keys.drain() {
        event.event = "keyup".to_string();
        event.alt_key = false;
        event.ctrl_key = false;
        event.shift_key = false;
        event.meta_key = false;
        event.repeat = false;
        if let Err(error) = state.keyboard.handle_keyboard_event(&event) {
            warn!("[InputDispatcher] {connection_id}: key release failed: {error}");
        }
    }
}

/// Decode a mouse event payload from the raw DC bytes the daemon
/// forwarded. Returns `None` (and logs) on malformed input — the IPC
/// loop must keep flowing.
fn decode_mouse(data: &[u8]) -> Option<MouseEventData> {
    let s = match std::str::from_utf8(data) {
        Ok(s) => s,
        Err(e) => {
            error!("[InputDispatcher] mouse payload not UTF-8: {e}");
            return None;
        }
    };
    match serde_json::from_str::<MouseEventData>(s) {
        Ok(e) => Some(e),
        Err(e) => {
            error!("[InputDispatcher] mouse JSON decode failed: {e}");
            None
        }
    }
}

/// Decode a keyboard event payload. Symmetric to [`decode_mouse`].
fn decode_keyboard(data: &[u8]) -> Option<KeyboardEventData> {
    let s = match std::str::from_utf8(data) {
        Ok(s) => s,
        Err(e) => {
            error!("[InputDispatcher] keyboard payload not UTF-8: {e}");
            return None;
        }
    };
    match serde_json::from_str::<KeyboardEventData>(s) {
        Ok(e) => Some(e),
        Err(e) => {
            error!("[InputDispatcher] keyboard JSON decode failed: {e}");
            None
        }
    }
}

/// Resolve the captured monitor's full virtual-desktop rectangle
/// (left, top, width, height) for the device the browser picked.
///
/// - When `requested_device_name` is `Some` and matches a `DisplayInfo`
///   surfaced by `list_image_capture()`, return that monitor's rect.
///   This is the path that fixes the off-origin cursor bug for IDD /
///   secondary monitors.
/// - When `requested_device_name` is `Some` but does not match (display
///   was hot-unplugged between StartMedia and the dispatcher firing,
///   stale TOML config, …), fall back to the primary so handler
///   construction still succeeds; the cursor will land on the primary
///   instead of the missing surface but the process stays alive.
/// - When `requested_device_name` is `None`, fall back to the primary.
///   The browser dialog already gates submit on a non-empty device
///   name, so this branch is mostly defensive.
///
/// Falls back to a sensible 1920x1080 default when the capture-engine
/// reports nothing (e.g. headless test rig) so handler construction
/// still succeeds.
fn display_geometry_for_device(requested_device_name: Option<&str>) -> (i32, i32, i32, i32) {
    let all_displays = enumerate_attached_displays();
    geometry_for_device_in(&all_displays, requested_device_name)
}

/// Shared "give me the attached displays" helper. Used by every path
/// that builds or refreshes per-connection geometry. Kept as a private
/// function so future displacement of the capture-engine source-of-
/// truth is a single-file change.
fn enumerate_attached_displays() -> Vec<DisplayInfo> {
    list_desktop_geometry()
        .into_iter()
        .filter(|display| {
            display.attached_to_desktop
                && display.desktop_coordinates.width() > 0
                && display.desktop_coordinates.height() > 0
        })
        .collect()
}

/// Pure refresh: walk the connection map and rewrite the geometry of
/// every connection whose `video_device` matches `device_name`
/// (`None` = match all). Tested with a hand-built `HashMap` so we
/// don't need real connections.
fn refresh_geometry_in(
    map: &HashMap<String, ConnectionInputState>,
    displays: &[DisplayInfo],
    device_name: Option<&str>,
) {
    for state in map.values() {
        let is_match = device_name.is_none_or(|want| state.video_device.as_deref() == Some(want));
        if !is_match {
            continue;
        }
        let g = geometry_for_device_in(displays, state.video_device.as_deref());
        let mut w = state.geometry.write().expect("monitor geometry poisoned");
        *w = MonitorGeometry::new(g.0, g.1, g.2, g.3);
    }
}

/// Pure geometry write for one connection: rewrite its captured-monitor
/// rect in place. Unknown ids are a no-op. Tested with a hand-built
/// `HashMap` so we don't need real connections.
fn set_connection_geometry_in(
    map: &HashMap<String, ConnectionInputState>,
    connection_id: &str,
    rect: (i32, i32, i32, i32),
) {
    let Some(state) = map.get(connection_id) else {
        return;
    };
    let mut w = state.geometry.write().expect("monitor geometry poisoned");
    *w = MonitorGeometry::new(rect.0, rect.1, rect.2, rect.3);
}

/// Pure retarget: look up `payload.connection_id`, rewrite both
/// `video_device` and `geometry` to match the new capture target.
/// Unknown ids are a warn + no-op so the IPC loop stays alive even if
/// a daemon-side bug ships a stale id.
fn retarget_connection_in(
    map: &mut HashMap<String, ConnectionInputState>,
    displays: &[DisplayInfo],
    payload: &StartMediaPayload,
) {
    let Some(state) = map.get_mut(&payload.connection_id) else {
        warn!(
            "[InputDispatcher] {}: retarget for unknown connection — dropping",
            payload.connection_id
        );
        return;
    };
    state.video_device = payload.video_device.clone();
    let g = geometry_for_device_in(displays, payload.video_device.as_deref());
    let mut w = state.geometry.write().expect("monitor geometry poisoned");
    *w = MonitorGeometry::new(g.0, g.1, g.2, g.3);
    info!(
        "[InputDispatcher] {}: retargeted to device={:?}, rect=({},{},{}x{})",
        payload.connection_id, payload.video_device, g.0, g.1, g.2, g.3
    );
}

/// Pure helper extracted from `display_geometry_for_device` so it can
/// be unit-tested without a real display attached. Takes the already-
/// filtered `attached_to_desktop` list and applies the lookup
/// precedence. Identical fallback to 1920x1080 when no candidate has
/// non-zero dimensions.
fn geometry_for_device_in(
    candidates: &[desk_signal_facade::model::image_capture::DisplayInfo],
    requested_device_name: Option<&str>,
) -> (i32, i32, i32, i32) {
    let pick_rect =
        |d: &desk_signal_facade::model::image_capture::DisplayInfo| -> (i32, i32, i32, i32) {
            let r = &d.desktop_coordinates;
            (r.left, r.top, r.width(), r.height())
        };
    if let Some(name) = requested_device_name
        && !name.is_empty()
        && let Some(matched) = candidates.iter().find(|d| d.device_name == name)
    {
        let g = pick_rect(matched);
        if g.2 > 0 && g.3 > 0 {
            return g;
        }
    }
    if let Some(name) = requested_device_name
        && !name.is_empty()
    {
        warn!(
            "[InputDispatcher] requested device_name {:?} not enumerated; \
             falling back to primary display",
            name
        );
    }
    for display in candidates {
        let g = pick_rect(display);
        if g.2 > 0 && g.3 > 0 {
            return g;
        }
    }
    warn!(
        "[InputDispatcher] no attached display found via capture-engine; \
         falling back to (0,0,1920,1080) default"
    );
    (0, 0, 1920, 1080)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dispatcher() -> InputDispatcher {
        InputDispatcher::new(DeskSettings::default())
    }

    fn start_payload(connection_id: &str) -> StartMediaPayload {
        StartMediaPayload {
            resolved_wayland_control_mode: None,
            connection_id: connection_id.to_string(),
            connection_epoch: "test-epoch".to_string(),
            video_generation: 1,
            audio_generation: 1,
            video_codec: desk_ipc_protocol::message::MediaCodec::H264,
            video_encoder: desk_signal_facade::model::media_capability::VideoEncoderId::X264,
            video_device: None,
            fps: 30,
            bitrate_kbps: 0,
            quality: 0,
            start_video: true,
            audio: None,
            image_capture: "default".to_string(),
            enable_dirty_rect: false,
            show_mouse: false,
        }
    }

    /// Decoder rejects non-UTF8 bytes without panicking.
    #[test]
    fn decode_mouse_rejects_invalid_utf8() {
        // 0xFF is not a valid UTF-8 start byte.
        assert!(decode_mouse(&[0xFFu8, 0xFE]).is_none());
    }

    /// Decoder rejects malformed JSON without panicking.
    #[test]
    fn decode_mouse_rejects_invalid_json() {
        assert!(decode_mouse(b"not json").is_none());
    }

    #[test]
    fn decode_keyboard_rejects_invalid_utf8() {
        assert!(decode_keyboard(&[0xFFu8, 0xFE]).is_none());
    }

    /// `dispatch_mouse` for an unknown connection_id is a silent no-op
    /// (returns without panicking). Critical for liveness — the IPC
    /// loop must stay alive even if a stale event arrives after
    /// StopMedia.
    #[test]
    fn dispatch_mouse_unknown_connection_is_silent_noop() {
        let d = dispatcher();
        let payload = InputPayload {
            daemon_rx_us: 0,
            connection_id: "ghost".into(),
            // A well-formed event for an unknown connection must not
            // panic; it is dropped and reports nothing to echo.
            data: serde_json::to_vec(&desk_input_injection::model::data_channel::MouseEventData {
                event: "mousemove".into(),
                client_time: Some(1.0),
                ..Default::default()
            })
            .unwrap(),
        };
        assert_eq!(d.dispatch_mouse(&payload), None);
    }

    /// `stop_connection` on an unknown id is a no-op.
    #[test]
    fn stop_unknown_connection_is_noop() {
        let d = dispatcher();
        d.stop_connection(&StopMediaPayload {
            connection_id: "ghost".into(),
            connection_epoch: "test-epoch".to_string(),
        });
    }

    /// Teardown is independent of native handler creation and is idempotent.
    #[test]
    fn start_then_stop_releases_state() {
        let d = dispatcher();
        d.inner.lock().unwrap().insert(
            "conn-x".into(),
            fake_state(
                None,
                shared_geometry(MonitorGeometry::new(0, 0, 1920, 1080)),
            ),
        );
        d.stop_connection(&StopMediaPayload {
            connection_id: "conn-x".into(),
            connection_epoch: "test-epoch".to_string(),
        });
        assert!(d.inner.lock().unwrap().is_empty());
        d.stop_connection(&StopMediaPayload {
            connection_id: "conn-x".into(),
            connection_epoch: "test-epoch".to_string(),
        });
    }

    /// `shutdown` clears every connection. Subsequent dispatches all
    /// see "unknown connection" and silently drop.
    #[test]
    fn shutdown_clears_state() {
        let d = dispatcher();
        for id in ["conn-a", "conn-b"] {
            d.inner.lock().unwrap().insert(
                id.into(),
                fake_state(
                    None,
                    shared_geometry(MonitorGeometry::new(0, 0, 1920, 1080)),
                ),
            );
        }
        d.shutdown();
        assert!(d.inner.lock().unwrap().is_empty());
        d.dispatch_keyboard(&InputPayload {
            daemon_rx_us: 0,
            connection_id: "conn-a".into(),
            data: br#"{"key":"a","event_type":"key_down"}"#.to_vec(),
        });
    }

    fn display(
        name: &str,
        left: i32,
        top: i32,
        right: i32,
        bottom: i32,
    ) -> desk_signal_facade::model::image_capture::DisplayInfo {
        use desk_signal_facade::model::image_capture::{DisplayInfo, DisplayRect};
        DisplayInfo {
            device_name: name.to_string(),
            display_device_name: None,
            attached_to_desktop: true,
            rotation: 0,
            current_capture_resolution: None,
            resolutions: Vec::new(),
            desktop_coordinates: DisplayRect {
                left,
                top,
                right,
                bottom,
            },
        }
    }

    /// Requested device matches an entry: return that monitor's rect.
    /// This is the path that fixes the off-origin cursor bug — without
    /// it the worker would use the primary's rect even when the browser
    /// picked an IDD or secondary monitor.
    #[test]
    fn geometry_for_device_returns_selected_monitor_rect() {
        let primary = display(r"\\.\DISPLAY1", 0, 0, 1280, 800);
        let idd = display(r"\\.\DISPLAY8", 1280, 0, 2780, 900);
        let pick = geometry_for_device_in(&[primary, idd], Some(r"\\.\DISPLAY8"));
        // 1500x900 panel at offset (1280, 0). Crucially `left` is 1280,
        // not 0 — that's the whole point of this commit.
        assert_eq!(pick, (1280, 0, 1500, 900));
    }

    /// Off-origin secondary monitor: `left`/`top` are propagated, not
    /// stripped to zero.
    #[test]
    fn geometry_for_device_preserves_left_top_offset() {
        let primary = display(r"\\.\DISPLAY1", 0, 0, 1920, 1080);
        let stacked = display(r"\\.\DISPLAY2", 0, 1080, 1920, 2160);
        let pick = geometry_for_device_in(&[primary, stacked], Some(r"\\.\DISPLAY2"));
        assert_eq!(pick, (0, 1080, 1920, 1080));
    }

    /// Requested device not in the enumerated list (hot-unplug between
    /// capabilities query and StartMedia, or stale TOML): fall back to
    /// the first attached display so the handler still constructs.
    #[test]
    fn geometry_for_device_falls_back_to_primary_when_device_missing() {
        let primary = display(r"\\.\DISPLAY1", 0, 0, 1280, 800);
        let other = display(r"\\.\DISPLAY8", 1280, 0, 2780, 900);
        let pick = geometry_for_device_in(&[primary, other], Some(r"\\.\DISPLAY99"));
        assert_eq!(pick, (0, 0, 1280, 800));
    }

    /// `None` (no device picked in the payload) → first attached.
    #[test]
    fn geometry_for_device_uses_first_when_no_device_requested() {
        let primary = display(r"\\.\DISPLAY1", 0, 0, 1280, 800);
        let pick = geometry_for_device_in(&[primary], None);
        assert_eq!(pick, (0, 0, 1280, 800));
    }

    /// Empty string in the payload behaves like `None` (the browser
    /// uses an empty string for the "no display picked yet" state).
    #[test]
    fn geometry_for_device_treats_empty_string_as_unselected() {
        let primary = display(r"\\.\DISPLAY1", 0, 0, 1280, 800);
        let pick = geometry_for_device_in(&[primary], Some(""));
        assert_eq!(pick, (0, 0, 1280, 800));
    }

    /// Headless environment with no displays: hard-coded 1920x1080 at
    /// the origin so handler construction does not fail. Matches the
    /// previous behaviour of `primary_display_size()`.
    #[test]
    fn geometry_for_device_returns_default_when_list_empty() {
        let pick = geometry_for_device_in(&[], None);
        assert_eq!(pick, (0, 0, 1920, 1080));
    }

    // === Hot-reload geometry tests ===
    //
    // The factory-driven `start_connection` path can't run on a
    // headless CI box (it touches platform mouse / keyboard
    // handlers — uinput on Linux, real Win32 calls on Windows). To
    // exercise the refresh / retarget logic without depending on the
    // factory, we hand-build `ConnectionInputState` entries with no-op
    // handlers and drive `refresh_geometry_in` / `retarget_connection_in`
    // directly. This is the same pure-function pattern used by
    // `geometry_for_device_in` above.

    use desk_input_injection::error::InputError;
    use desk_input_injection::model::data_channel::{KeyboardEventData, MouseEventData};
    use desk_input_injection::model::geometry::{MonitorGeometry, shared as shared_geometry};

    struct NoopMouse;
    impl MouseEventHandler for NoopMouse {
        fn handle_mouse_move(&mut self, _: &MouseEventData) -> Result<(), InputError> {
            Ok(())
        }
        fn handle_mouse_down(&mut self, _: &MouseEventData) -> Result<(), InputError> {
            Ok(())
        }
        fn handle_mouse_up(&mut self, _: &MouseEventData) -> Result<(), InputError> {
            Ok(())
        }
        fn handle_mouse_wheel(&mut self, _: &MouseEventData) -> Result<(), InputError> {
            Ok(())
        }
    }
    struct NoopKeyboard;
    impl KeyboardEventHandler for NoopKeyboard {
        fn handle_key_down(&mut self, _: &KeyboardEventData) -> Result<(), InputError> {
            Ok(())
        }
        fn handle_key_up(&mut self, _: &KeyboardEventData) -> Result<(), InputError> {
            Ok(())
        }
    }

    struct RecordingMouse(Arc<StdMutex<Vec<MouseEventData>>>);
    impl MouseEventHandler for RecordingMouse {
        fn handle_mouse_move(&mut self, event: &MouseEventData) -> Result<(), InputError> {
            self.0.lock().unwrap().push(event.clone());
            Ok(())
        }
        fn handle_mouse_down(&mut self, event: &MouseEventData) -> Result<(), InputError> {
            self.0.lock().unwrap().push(event.clone());
            Ok(())
        }
        fn handle_mouse_up(&mut self, event: &MouseEventData) -> Result<(), InputError> {
            self.0.lock().unwrap().push(event.clone());
            Ok(())
        }
        fn handle_mouse_wheel(&mut self, event: &MouseEventData) -> Result<(), InputError> {
            self.0.lock().unwrap().push(event.clone());
            Ok(())
        }
    }

    struct RecordingKeyboard(Arc<StdMutex<Vec<KeyboardEventData>>>);
    impl KeyboardEventHandler for RecordingKeyboard {
        fn handle_key_down(&mut self, event: &KeyboardEventData) -> Result<(), InputError> {
            self.0.lock().unwrap().push(event.clone());
            Ok(())
        }
        fn handle_key_up(&mut self, event: &KeyboardEventData) -> Result<(), InputError> {
            self.0.lock().unwrap().push(event.clone());
            Ok(())
        }
    }

    struct FailingMouse;
    impl MouseEventHandler for FailingMouse {
        fn handle_mouse_move(&mut self, _: &MouseEventData) -> Result<(), InputError> {
            Err(InputError::IoError(
                std::backtrace::Backtrace::capture(),
                std::io::Error::other("injection failed"),
            ))
        }
        fn handle_mouse_down(&mut self, _: &MouseEventData) -> Result<(), InputError> {
            Err(InputError::IoError(
                std::backtrace::Backtrace::capture(),
                std::io::Error::other("injection failed"),
            ))
        }
        fn handle_mouse_up(&mut self, _: &MouseEventData) -> Result<(), InputError> {
            Err(InputError::IoError(
                std::backtrace::Backtrace::capture(),
                std::io::Error::other("injection failed"),
            ))
        }
        fn handle_mouse_wheel(&mut self, _: &MouseEventData) -> Result<(), InputError> {
            Err(InputError::IoError(
                std::backtrace::Backtrace::capture(),
                std::io::Error::other("injection failed"),
            ))
        }
    }

    fn input(connection_id: &str, data: Vec<u8>) -> InputPayload {
        InputPayload {
            connection_id: connection_id.into(),
            data,
            daemon_rx_us: 0,
        }
    }

    fn mouse_event(event: &str, seq: u64, client_time: Option<f64>) -> Vec<u8> {
        serde_json::to_vec(&MouseEventData {
            event: event.into(),
            sequence_number: Some(seq),
            client_time,
            ..MouseEventData::default()
        })
        .unwrap()
    }

    /// Only an event the platform handler accepted reports its controller
    /// timestamp for echo; dropped, stale and failed events report nothing.
    #[test]
    fn dispatch_reports_client_time_only_for_accepted_events() {
        let d = dispatcher();
        let geometry = shared_geometry(MonitorGeometry::new(0, 0, 1920, 1080));
        d.inner
            .lock()
            .unwrap()
            .insert("c".into(), fake_state(None, geometry.clone()));

        assert_eq!(
            d.dispatch_mouse(&input("c", mouse_event("mousedown", 10, Some(5.0)))),
            Some(5.0)
        );
        assert_eq!(
            d.dispatch_mouse_move(&input("c", mouse_event("mousemove", 10, Some(6.0)))),
            Some(6.0)
        );
        assert_eq!(
            d.dispatch_mouse_move(&input("c", mouse_event("mousemove", 3, Some(7.0)))),
            None,
            "stale"
        );
        assert_eq!(
            d.dispatch_mouse(&input("c", mouse_event("mousemove", 11, None))),
            None,
            "unstamped"
        );
        assert_eq!(
            d.dispatch_mouse(&input("c", b"{not json".to_vec())),
            None,
            "undecodable"
        );
        assert_eq!(
            d.dispatch_mouse(&input("ghost", mouse_event("mousemove", 12, Some(8.0)))),
            None
        );
        assert!(
            d.inner.lock().unwrap()["c"]
                .pressed_mouse_buttons
                .contains(&0)
        );

        let key = serde_json::to_vec(&KeyboardEventData {
            event: "keydown".into(),
            code: "KeyA".into(),
            key_code: 65,
            client_time: Some(9.0),
            ..KeyboardEventData::default()
        })
        .unwrap();
        assert_eq!(d.dispatch_keyboard(&input("c", key)), Some(9.0));
        assert_eq!(
            d.inner.lock().unwrap()["c"].pressed_keys.len(),
            1,
            "keydown still tracked"
        );

        let mut failing = fake_state(None, geometry);
        failing.mouse = Box::new(FailingMouse);
        d.inner.lock().unwrap().insert("failing".into(), failing);
        assert_eq!(
            d.dispatch_mouse(&input("failing", mouse_event("mousedown", 1, Some(1.0)))),
            None
        );
    }

    fn fake_state(
        video_device: Option<&str>,
        geometry: SharedMonitorGeometry,
    ) -> ConnectionInputState {
        ConnectionInputState {
            generation: 1,
            connection_epoch: "test-epoch".into(),
            mouse: Box::new(NoopMouse),
            keyboard: Box::new(NoopKeyboard),
            pressed_mouse_buttons: HashSet::new(),
            last_mouse_event: None,
            pressed_keys: HashMap::new(),
            last_mouse_seq: 0,
            geometry,
            video_device: video_device.map(|s| s.to_string()),
        }
    }

    #[test]
    fn teardown_releases_every_tracked_key_and_mouse_button() {
        let mouse_events = Arc::new(StdMutex::new(Vec::new()));
        let keyboard_events = Arc::new(StdMutex::new(Vec::new()));
        let geometry = shared_geometry(MonitorGeometry::new(0, 0, 1920, 1080));
        let mut state = ConnectionInputState {
            connection_epoch: "test-epoch".into(),
            generation: 1,
            mouse: Box::new(RecordingMouse(Arc::clone(&mouse_events))),
            keyboard: Box::new(RecordingKeyboard(Arc::clone(&keyboard_events))),
            pressed_mouse_buttons: HashSet::from([0, 2]),
            last_mouse_event: Some(MouseEventData {
                event: "mousemove".to_string(),
                x: 0.25,
                y: 0.75,
                ..MouseEventData::default()
            }),
            pressed_keys: HashMap::from([
                (
                    "ControlLeft".to_string(),
                    KeyboardEventData {
                        event: "keydown".to_string(),
                        code: "ControlLeft".to_string(),
                        key_code: 17,
                        ctrl_key: true,
                        ..KeyboardEventData::default()
                    },
                ),
                (
                    "KeyA".to_string(),
                    KeyboardEventData {
                        event: "keydown".to_string(),
                        code: "KeyA".to_string(),
                        key_code: 65,
                        ctrl_key: true,
                        ..KeyboardEventData::default()
                    },
                ),
            ]),
            last_mouse_seq: 0,
            geometry,
            video_device: None,
        };

        release_input_state(&mut state, "conn-a");

        let mouse_events = mouse_events.lock().unwrap();
        assert_eq!(mouse_events.len(), 2);
        assert!(mouse_events.iter().all(|event| event.event == "mouseup"));
        assert!(mouse_events.iter().all(|event| event.buttons == 0));
        assert!(
            mouse_events
                .iter()
                .all(|event| event.x == 0.25 && event.y == 0.75)
        );
        let released_buttons = mouse_events
            .iter()
            .map(|event| event.button)
            .collect::<HashSet<_>>();
        assert_eq!(released_buttons, HashSet::from([0, 2]));

        let keyboard_events = keyboard_events.lock().unwrap();
        assert_eq!(keyboard_events.len(), 2);
        assert!(keyboard_events.iter().all(|event| event.event == "keyup"));
        assert!(keyboard_events.iter().all(|event| !event.ctrl_key));
        assert!(state.pressed_mouse_buttons.is_empty());
        assert!(state.pressed_keys.is_empty());
    }

    #[test]
    fn release_preserves_handlers_and_ignores_old_pc_epochs() {
        let d = dispatcher();
        let keys = Arc::new(StdMutex::new(Vec::new()));
        let mouse = Arc::new(StdMutex::new(Vec::new()));
        let mut state = fake_state(
            None,
            shared_geometry(MonitorGeometry::new(0, 0, 1920, 1080)),
        );
        state.keyboard = Box::new(RecordingKeyboard(keys.clone()));
        state.mouse = Box::new(RecordingMouse(mouse.clone()));
        state.last_mouse_seq = 42;
        d.inner.lock().unwrap().insert("controller".into(), state);
        let mut sibling = fake_state(
            None,
            shared_geometry(MonitorGeometry::new(0, 0, 1920, 1080)),
        );
        sibling.pressed_keys.insert(
            "ControlLeft".into(),
            KeyboardEventData {
                event: "keydown".into(),
                code: "ControlLeft".into(),
                key_code: 17,
                ..KeyboardEventData::default()
            },
        );
        d.inner
            .lock()
            .unwrap()
            .insert("other-controller".into(), sibling);
        let key = KeyboardEventData {
            event: "keydown".into(),
            code: "ControlLeft".into(),
            key_code: 17,
            ..KeyboardEventData::default()
        };
        for repeat in [false, true, true] {
            let mut event = key.clone();
            event.repeat = repeat;
            d.dispatch_keyboard(&InputPayload {
                daemon_rx_us: 0,
                connection_id: "controller".into(),
                data: serde_json::to_vec(&event).unwrap(),
            });
        }
        let down = MouseEventData {
            event: "mousedown".into(),
            button: 0,
            buttons: 1,
            x: 0.4,
            y: 0.7,
            ..MouseEventData::default()
        };
        d.dispatch_mouse(&InputPayload {
            daemon_rx_us: 0,
            connection_id: "controller".into(),
            data: serde_json::to_vec(&down).unwrap(),
        });
        let mut release = ReleaseInputStatePayload {
            connection_id: "controller".into(),
            connection_epoch: "old-epoch".into(),
        };
        d.release_connection_inputs(&release);
        d.stop_connection(&StopMediaPayload {
            connection_id: release.connection_id.clone(),
            connection_epoch: release.connection_epoch.clone(),
        });
        assert_eq!(d.inner.lock().unwrap()["controller"].pressed_keys.len(), 1);
        release.connection_epoch = "test-epoch".into();
        d.release_connection_inputs(&release);
        d.release_connection_inputs(&release);
        assert_eq!(
            keys.lock()
                .unwrap()
                .iter()
                .filter(|e| e.event == "keyup")
                .count(),
            1
        );
        assert_eq!(
            mouse
                .lock()
                .unwrap()
                .iter()
                .filter(|e| e.event == "mouseup")
                .count(),
            1
        );
        let states = d.inner.lock().unwrap();
        let retained = &states["controller"];
        assert!(retained.pressed_keys.is_empty());
        assert!(retained.pressed_mouse_buttons.is_empty());
        assert_eq!(retained.last_mouse_seq, 42);
        assert_eq!(states["other-controller"].pressed_keys.len(), 1);
        drop(states);
        d.dispatch_keyboard(&InputPayload {
            daemon_rx_us: 0,
            connection_id: "controller".into(),
            data: serde_json::to_vec(&key).unwrap(),
        });
        assert_eq!(d.inner.lock().unwrap()["controller"].pressed_keys.len(), 1);
    }

    /// `refresh_geometry_in(Some(device))` writes only into the
    /// connections whose `video_device` matches. Sibling connections
    /// keep their old rect. This is the IDD `SetMode` apply path.
    #[test]
    fn refresh_geometry_in_updates_matching_connection() {
        let primary = display(r"\\.\DISPLAY1", 0, 0, 1280, 800);
        let idd = display(r"\\.\DISPLAY8", 1280, 0, 2780, 900);
        let displays = vec![primary, idd];

        let g_phys = shared_geometry(MonitorGeometry::new(0, 0, 1280, 800));
        let g_idd = shared_geometry(MonitorGeometry::new(1280, 0, 1500, 900));
        let mut map = HashMap::new();
        map.insert(
            "conn-phys".to_string(),
            fake_state(Some(r"\\.\DISPLAY1"), g_phys.clone()),
        );
        map.insert(
            "conn-idd".to_string(),
            fake_state(Some(r"\\.\DISPLAY8"), g_idd.clone()),
        );

        // Pretend the IDD resolution changed: rewrite DISPLAY8 in
        // the enumeration to the new rect, then refresh.
        let displays_after = vec![
            display(r"\\.\DISPLAY1", 0, 0, 1280, 800),
            display(r"\\.\DISPLAY8", 1280, 0, 3840, 2160),
        ];
        refresh_geometry_in(&map, &displays_after, Some(r"\\.\DISPLAY8"));

        assert_eq!(
            *g_idd.read().unwrap(),
            MonitorGeometry::new(1280, 0, 2560, 2160),
            "IDD geometry must reflect the new rect",
        );
        assert_eq!(
            *g_phys.read().unwrap(),
            MonitorGeometry::new(0, 0, 1280, 800),
            "DISPLAY1 must be untouched — the filter scoped to DISPLAY8",
        );
        // Suppress unused-variable warning on `displays`.
        let _ = displays;
    }

    /// `set_connection_geometry_in` rewrites only the addressed
    /// connection's rect (the Wayland display-change path, which already
    /// knows the exact new rect for each connection).
    #[test]
    fn set_connection_geometry_in_updates_only_target() {
        let g_a = shared_geometry(MonitorGeometry::new(0, 0, 1920, 1080));
        let g_b = shared_geometry(MonitorGeometry::new(1920, 0, 2560, 1440));
        let mut map = HashMap::new();
        map.insert("conn-a".to_string(), fake_state(None, g_a.clone()));
        map.insert("conn-b".to_string(), fake_state(None, g_b.clone()));

        // conn-b's monitor switched 1440p -> 1080p at the same origin.
        set_connection_geometry_in(&map, "conn-b", (1920, 0, 1920, 1080));

        assert_eq!(
            *g_b.read().unwrap(),
            MonitorGeometry::new(1920, 0, 1920, 1080),
            "target connection picks up the new rect",
        );
        assert_eq!(
            *g_a.read().unwrap(),
            MonitorGeometry::new(0, 0, 1920, 1080),
            "sibling connection untouched",
        );
    }

    /// Unknown connection id is a no-op (the connection may have stopped
    /// between the snapshot and the geometry write).
    #[test]
    fn set_connection_geometry_in_unknown_id_is_noop() {
        let g = shared_geometry(MonitorGeometry::new(0, 0, 1280, 800));
        let mut map = HashMap::new();
        map.insert("conn-a".to_string(), fake_state(None, g.clone()));

        set_connection_geometry_in(&map, "conn-missing", (10, 20, 800, 600));

        assert_eq!(
            *g.read().unwrap(),
            MonitorGeometry::new(0, 0, 1280, 800),
            "no connection matched — nothing written",
        );
    }

    #[test]
    fn actual_stream_geometry_requires_current_generation_and_valid_rect() {
        let dispatcher = dispatcher();
        let geometry = shared_geometry(MonitorGeometry::new(0, 0, 1280, 800));
        dispatcher
            .inner
            .lock()
            .unwrap()
            .insert("conn-a".to_string(), fake_state(None, geometry.clone()));

        dispatcher.set_connection_geometry_if_current("conn-a", 2, (10, 20, 800, 600));
        dispatcher.set_connection_geometry_if_current("conn-a", 1, (10, 20, 0, 600));
        assert_eq!(
            *geometry.read().unwrap(),
            MonitorGeometry::new(0, 0, 1280, 800),
        );

        dispatcher.set_connection_geometry_if_current("conn-a", 1, (10, 20, 800, 600));
        assert_eq!(
            *geometry.read().unwrap(),
            MonitorGeometry::new(10, 20, 800, 600),
        );

        dispatcher.set_connection_generation_if_present("conn-a", 2);
        dispatcher.set_connection_geometry_if_current("conn-a", 1, (30, 40, 1024, 768));
        assert_eq!(
            *geometry.read().unwrap(),
            MonitorGeometry::new(10, 20, 800, 600),
        );
        dispatcher.set_connection_geometry_if_current("conn-a", 2, (30, 40, 1024, 768));
        assert_eq!(
            *geometry.read().unwrap(),
            MonitorGeometry::new(30, 40, 1024, 768),
        );

        dispatcher.stop_connection(&StopMediaPayload {
            connection_id: "conn-a".to_string(),
            connection_epoch: "test-epoch".to_string(),
        });
        dispatcher.set_connection_geometry_if_current("conn-a", 2, (50, 60, 1920, 1080));
        assert_eq!(
            *geometry.read().unwrap(),
            MonitorGeometry::new(30, 40, 1024, 768),
        );
    }

    /// `refresh_geometry_in(Some(device))` with a device that no
    /// connection holds is a no-op — every connection keeps its rect.
    #[test]
    fn refresh_geometry_in_unknown_device_is_noop() {
        let displays = vec![display(r"\\.\DISPLAY1", 0, 0, 1280, 800)];
        let g = shared_geometry(MonitorGeometry::new(0, 0, 1280, 800));
        let mut map = HashMap::new();
        map.insert(
            "conn-x".to_string(),
            fake_state(Some(r"\\.\DISPLAY1"), g.clone()),
        );

        refresh_geometry_in(&map, &displays, Some(r"\\.\GHOST"));
        assert_eq!(*g.read().unwrap(), MonitorGeometry::new(0, 0, 1280, 800));
    }

    /// `refresh_geometry_in(None)` re-applies all geometries — the
    /// `WM_DISPLAYCHANGE` broadcast path. Both connections pick up
    /// new rects.
    #[test]
    fn refresh_geometry_in_none_updates_all_connections() {
        let displays = vec![
            display(r"\\.\DISPLAY1", 0, 0, 2560, 1440),
            display(r"\\.\DISPLAY2", 2560, 0, 5120, 1440),
        ];
        let g1 = shared_geometry(MonitorGeometry::new(0, 0, 1920, 1080));
        let g2 = shared_geometry(MonitorGeometry::new(1920, 0, 3440, 1080));
        let mut map = HashMap::new();
        map.insert(
            "c1".to_string(),
            fake_state(Some(r"\\.\DISPLAY1"), g1.clone()),
        );
        map.insert(
            "c2".to_string(),
            fake_state(Some(r"\\.\DISPLAY2"), g2.clone()),
        );

        refresh_geometry_in(&map, &displays, None);
        assert_eq!(*g1.read().unwrap(), MonitorGeometry::new(0, 0, 2560, 1440));
        assert_eq!(
            *g2.read().unwrap(),
            MonitorGeometry::new(2560, 0, 2560, 1440)
        );
    }

    /// `retarget_connection_in` flips both `video_device` and
    /// `geometry`. The connection's mouse handler (which holds a
    /// clone of the same Arc) sees the new rect on the next event.
    /// `last_mouse_seq` is preserved.
    #[test]
    fn retarget_connection_updates_video_device_and_geometry() {
        let displays = vec![
            display(r"\\.\DISPLAY1", 0, 0, 1280, 800),
            display(r"\\.\DISPLAY9", 1280, 0, 2780, 1700),
        ];
        let g = shared_geometry(MonitorGeometry::new(0, 0, 1280, 800));
        let mut state = fake_state(Some(r"\\.\DISPLAY1"), g.clone());
        state.last_mouse_seq = 42;
        let mut map = HashMap::new();
        map.insert("conn-z".to_string(), state);

        let new_payload = StartMediaPayload {
            resolved_wayland_control_mode: None,
            connection_id: "conn-z".to_string(),
            video_device: Some(r"\\.\DISPLAY9".to_string()),
            ..start_payload("conn-z")
        };
        retarget_connection_in(&mut map, &displays, &new_payload);

        let updated = map.get("conn-z").unwrap();
        assert_eq!(updated.video_device.as_deref(), Some(r"\\.\DISPLAY9"));
        assert_eq!(updated.last_mouse_seq, 42, "seq must survive retarget");
        assert_eq!(
            *g.read().unwrap(),
            MonitorGeometry::new(1280, 0, 1500, 1700),
        );
    }

    /// `retarget_connection_in` on an unknown id is a warn + no-op;
    /// it must not panic or modify any other connection. Critical for
    /// IPC-loop liveness if the daemon ever ships a stale id.
    #[test]
    fn retarget_connection_unknown_id_is_noop() {
        let displays = vec![display(r"\\.\DISPLAY1", 0, 0, 1280, 800)];
        let g = shared_geometry(MonitorGeometry::new(0, 0, 1280, 800));
        let mut map = HashMap::new();
        map.insert(
            "live".to_string(),
            fake_state(Some(r"\\.\DISPLAY1"), g.clone()),
        );

        let new_payload = StartMediaPayload {
            resolved_wayland_control_mode: None,
            connection_id: "ghost".to_string(),
            video_device: Some(r"\\.\DISPLAY9".to_string()),
            ..start_payload("ghost")
        };
        retarget_connection_in(&mut map, &displays, &new_payload);

        // Live connection untouched.
        assert_eq!(
            map.get("live").unwrap().video_device.as_deref(),
            Some(r"\\.\DISPLAY1")
        );
        assert_eq!(*g.read().unwrap(), MonitorGeometry::new(0, 0, 1280, 800));
    }
}
