//! Read-only, click-through multi-screen collaboration annotation overlay.
//!
//! Strictly isolated from [`crate::whiteboard`]: it NEVER reads or reuses
//! `accept_control`-exempt whiteboard commands or windows. Every update must
//! match the active owner remote session binding (`owner_user_id`,
//! `controller_connection_id`, `connection_epoch`, `video_source_key`,
//! `display_key`), carry a strictly non-decreasing `source_generation`, and
//! expire automatically after `ttl_ms`.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use desk_agent_protocol::desktop_observation::{
    CollaborationAnnotationDenyReason, DisplayCollaborationAnnotationPayload,
};
use serde::Serialize;
use tauri::{AppHandle, Emitter};

#[cfg_attr(not(test), allow(dead_code))]
pub const COLLABORATION_ANNOTATION_WINDOW_PREFIX: &str = "collab-annotation-";
pub const COLLABORATION_ANNOTATION_UPDATED_EVENT: &str = "collaboration-annotation-updated";
pub const MAX_TTL_MS: u32 = 30_000;
const EXPIRY_SWEEP_INTERVAL: Duration = Duration::from_millis(500);

/// Trusted session binding established by the host daemon for the current
/// owner remote-desktop session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnnotationSessionBinding {
    pub owner_user_id: String,
    pub controller_connection_id: String,
    pub connection_epoch: String,
    pub video_source_key: String,
}

/// Active read-only annotation layer for one display.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveAnnotationLayer {
    pub display_key: String,
    pub source_generation: u64,
    pub video_source_key: String,
    pub expires_at: Instant,
    pub annotations: Vec<desk_agent_protocol::desktop_assistance::DesktopAssistanceAnnotation>,
}

/// Serializable read-only snapshot of one active display annotation layer sent
/// to overlay views over `collaboration-annotation-updated` and the read-only
/// getter command.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CollaborationAnnotationLayerView {
    pub display_key: String,
    pub source_generation: u64,
    pub video_source_key: String,
    pub expires_in_ms: u64,
    pub annotations: Vec<desk_agent_protocol::desktop_assistance::DesktopAssistanceAnnotation>,
}

/// Commands delivered exclusively by the authenticated daemon IPC client.
#[derive(Debug, Clone)]
pub enum CollaborationAnnotationCommand {
    Display(DisplayCollaborationAnnotationPayload),
    Reset,
}

/// Pure state machine governing multi-screen read-only collaboration overlays.
/// Kept independent of Tauri window APIs so binding, monotonic generation,
/// display isolation, and TTL expiration rules are unit-tested directly.
#[derive(Debug, Default)]
pub struct CollaborationAnnotationState {
    binding: Option<AnnotationSessionBinding>,
    layers: HashMap<String, ActiveAnnotationLayer>,
}

impl CollaborationAnnotationState {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Replace the active owner remote-desktop session binding, clearing all
    /// overlays from any previous session.
    pub fn bind_session(&mut self, binding: Option<AnnotationSessionBinding>) {
        if self.binding != binding {
            self.binding = binding;
            self.layers.clear();
        }
    }

    /// Validate and apply one `DisplayCollaborationAnnotation` payload.
    pub fn apply(
        &mut self,
        payload: DisplayCollaborationAnnotationPayload,
        now: Instant,
    ) -> Result<bool, CollaborationAnnotationDenyReason> {
        self.prune_expired(now);
        let Some(binding) = &self.binding else {
            return Err(CollaborationAnnotationDenyReason::SessionNotFound);
        };
        if binding.owner_user_id != payload.owner_user_id {
            return Err(CollaborationAnnotationDenyReason::OwnerMismatch);
        }
        if binding.controller_connection_id != payload.controller_connection_id {
            return Err(CollaborationAnnotationDenyReason::SessionNotFound);
        }
        if binding.connection_epoch != payload.connection_epoch {
            return Err(CollaborationAnnotationDenyReason::EpochMismatch);
        }
        if binding.video_source_key != payload.video_source_key {
            return Err(CollaborationAnnotationDenyReason::VideoSourceChanged);
        }
        if payload.display_key.trim().is_empty() {
            return Err(CollaborationAnnotationDenyReason::InvalidPayload);
        }
        if payload.ttl_ms == 0 || payload.ttl_ms > MAX_TTL_MS {
            return Err(CollaborationAnnotationDenyReason::Expired);
        }
        if payload.clear {
            if !payload.annotations.is_empty() {
                return Err(CollaborationAnnotationDenyReason::InvalidPayload);
            }
            self.layers.remove(&payload.display_key);
            return Ok(true);
        }
        if payload.annotations.is_empty() {
            return Err(CollaborationAnnotationDenyReason::InvalidPayload);
        }
        if let Some(existing) = self.layers.get(&payload.display_key)
            && payload.source_generation < existing.source_generation
        {
            return Err(CollaborationAnnotationDenyReason::VideoSourceChanged);
        }
        let expires_at = now + Duration::from_millis(u64::from(payload.ttl_ms));
        self.layers.insert(
            payload.display_key.clone(),
            ActiveAnnotationLayer {
                display_key: payload.display_key,
                source_generation: payload.source_generation,
                video_source_key: payload.video_source_key,
                expires_at,
                annotations: payload.annotations,
            },
        );
        Ok(true)
    }

    /// Remove expired annotation layers and return their `display_key`s so the
    /// native overlay host can hide or destroy them.
    pub fn prune_expired(&mut self, now: Instant) -> Vec<String> {
        let expired: Vec<String> = self
            .layers
            .iter()
            .filter(|(_, layer)| layer.expires_at <= now)
            .map(|(k, _)| k.clone())
            .collect();
        for key in &expired {
            self.layers.remove(key);
        }
        expired
    }

    #[cfg_attr(not(test), allow(dead_code))]
    #[must_use]
    pub fn layer(&self, display_key: &str) -> Option<&ActiveAnnotationLayer> {
        self.layers.get(display_key)
    }

    #[cfg_attr(not(test), allow(dead_code))]
    #[must_use]
    pub fn active_display_count(&self) -> usize {
        self.layers.len()
    }

    #[must_use]
    pub fn snapshot(&mut self, now: Instant) -> Vec<CollaborationAnnotationLayerView> {
        self.prune_expired(now);
        let mut views: Vec<CollaborationAnnotationLayerView> = self
            .layers
            .values()
            .map(|layer| CollaborationAnnotationLayerView {
                display_key: layer.display_key.clone(),
                source_generation: layer.source_generation,
                video_source_key: layer.video_source_key.clone(),
                expires_in_ms: layer.expires_at.saturating_duration_since(now).as_millis() as u64,
                annotations: layer.annotations.clone(),
            })
            .collect();
        views.sort_by(|a, b| a.display_key.cmp(&b.display_key));
        views
    }
}

/// Thread-safe Tauri-managed read-only overlay store for `665` collaboration
/// annotations. Strictly isolated from [`crate::whiteboard`].
#[derive(Clone, Default)]
pub struct CollaborationAnnotationStore {
    inner: Arc<Mutex<CollaborationAnnotationState>>,
}

impl CollaborationAnnotationStore {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Replace the active daemon-verified session binding, clearing overlays
    /// from any previous session.
    pub fn bind_session(&self, binding: Option<AnnotationSessionBinding>) {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .bind_session(binding);
    }

    /// Validate and apply a `DisplayCollaborationAnnotation` payload against
    /// the current session binding.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn apply(
        &self,
        payload: DisplayCollaborationAnnotationPayload,
        now: Instant,
    ) -> Result<Vec<CollaborationAnnotationLayerView>, CollaborationAnnotationDenyReason> {
        let mut state = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.apply(payload, now)?;
        Ok(state.snapshot(now))
    }

    /// Apply a payload already verified by the daemon against the active
    /// `OwnerFull` session. Synchronizes the binding when the session tuple
    /// changes (clearing old overlays), while still rejecting stale
    /// `source_generation` values within the same session.
    fn apply_daemon_verified(
        &self,
        payload: DisplayCollaborationAnnotationPayload,
        now: Instant,
    ) -> Result<Vec<CollaborationAnnotationLayerView>, CollaborationAnnotationDenyReason> {
        let binding = AnnotationSessionBinding {
            owner_user_id: payload.owner_user_id.clone(),
            controller_connection_id: payload.controller_connection_id.clone(),
            connection_epoch: payload.connection_epoch.clone(),
            video_source_key: payload.video_source_key.clone(),
        };
        let mut state = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.bind_session(Some(binding));
        state.apply(payload, now)?;
        Ok(state.snapshot(now))
    }

    /// Remove expired annotation layers and return whether any were removed
    /// along with the current read-only snapshot.
    pub fn prune_expired_snapshot(
        &self,
        now: Instant,
    ) -> (bool, Vec<CollaborationAnnotationLayerView>) {
        let mut state = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let removed = !state.prune_expired(now).is_empty();
        (removed, state.snapshot(now))
    }

    #[must_use]
    pub fn snapshot(&self, now: Instant) -> Vec<CollaborationAnnotationLayerView> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .snapshot(now)
    }
}

/// Read-only Tauri getter returning active non-expired collaboration
/// annotation layers. Write/bind operations are never exposed to webviews.
#[tauri::command]
pub fn get_collaboration_annotations(
    store: tauri::State<'_, CollaborationAnnotationStore>,
) -> Vec<CollaborationAnnotationLayerView> {
    store.snapshot(Instant::now())
}

/// Background manager applying daemon-forwarded `665` payloads into
/// [`CollaborationAnnotationStore`] and emitting `collaboration-annotation-updated`.
pub struct CollaborationAnnotationManager {
    app_handle: AppHandle,
    store: CollaborationAnnotationStore,
}

impl CollaborationAnnotationManager {
    pub fn new(app_handle: AppHandle, store: CollaborationAnnotationStore) -> Self {
        Self { app_handle, store }
    }

    pub fn start(&self, receiver: std::sync::mpsc::Receiver<CollaborationAnnotationCommand>) {
        let app_handle = self.app_handle.clone();
        let store = self.store.clone();
        std::thread::spawn(move || {
            loop {
                match receiver.recv_timeout(EXPIRY_SWEEP_INTERVAL) {
                    Ok(CollaborationAnnotationCommand::Display(payload)) => {
                        match store.apply_daemon_verified(payload, Instant::now()) {
                            Ok(snapshot) => {
                                let _ = app_handle
                                    .emit(COLLABORATION_ANNOTATION_UPDATED_EVENT, &snapshot);
                            }
                            Err(reason) => {
                                log::warn!(
                                    "[CollaborationAnnotation] rejected overlay update: {reason:?}"
                                );
                            }
                        }
                    }
                    Ok(CollaborationAnnotationCommand::Reset) => {
                        store.bind_session(None);
                        let empty: Vec<CollaborationAnnotationLayerView> = Vec::new();
                        let _ = app_handle.emit(COLLABORATION_ANNOTATION_UPDATED_EVENT, &empty);
                    }
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                        let (removed, snapshot) = store.prune_expired_snapshot(Instant::now());
                        if removed {
                            let _ =
                                app_handle.emit(COLLABORATION_ANNOTATION_UPDATED_EVENT, &snapshot);
                        }
                    }
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                        store.bind_session(None);
                        break;
                    }
                }
            }
        });
    }
}

/// Stable Tauri window label for one display's click-through annotation overlay.
#[cfg_attr(not(test), allow(dead_code))]
#[must_use]
pub fn window_label_for_display(display_key: &str) -> String {
    let sanitized: String = display_key
        .chars()
        .map(|ch| if ch.is_ascii_alphanumeric() { ch } else { '_' })
        .collect();
    format!("{COLLABORATION_ANNOTATION_WINDOW_PREFIX}{sanitized}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use desk_agent_protocol::desktop_assistance::{
        DesktopAssistanceAnnotation, DesktopAssistanceAnnotationKind,
    };

    fn sample_annotation(id: &str) -> DesktopAssistanceAnnotation {
        DesktopAssistanceAnnotation {
            id: id.into(),
            order: 1,
            kind: DesktopAssistanceAnnotationKind::Box,
            label: "Save".into(),
            x: 100,
            y: 200,
            width: 80,
            height: 32,
        }
    }

    fn payload(
        binding: (&str, &str, &str, &str),
        display: &str,
        gen_id: u64,
        ttl_ms: u32,
        clear: bool,
    ) -> DisplayCollaborationAnnotationPayload {
        DisplayCollaborationAnnotationPayload {
            owner_user_id: binding.0.into(),
            controller_connection_id: binding.1.into(),
            connection_epoch: binding.2.into(),
            video_source_key: binding.3.into(),
            display_key: display.into(),
            source_generation: gen_id,
            ttl_ms,
            annotations: if clear {
                Vec::new()
            } else {
                vec![sample_annotation("a1")]
            },
            clear,
        }
    }

    #[test]
    fn enforces_session_binding_multi_screen_isolation_generation_and_ttl() {
        let mut state = CollaborationAnnotationState::new();
        let t0 = Instant::now();

        // Unbound session rejects everything.
        assert_eq!(
            state.apply(
                payload(("u1", "c1", "e1", "dxgi:0"), "disp-0", 1, 2000, false),
                t0
            ),
            Err(CollaborationAnnotationDenyReason::SessionNotFound)
        );

        state.bind_session(Some(AnnotationSessionBinding {
            owner_user_id: "u1".into(),
            controller_connection_id: "c1".into(),
            connection_epoch: "e1".into(),
            video_source_key: "dxgi:0".into(),
        }));

        // Mismatched owner, epoch, or video source are rejected.
        assert_eq!(
            state.apply(
                payload(("u2", "c1", "e1", "dxgi:0"), "disp-0", 1, 2000, false),
                t0
            ),
            Err(CollaborationAnnotationDenyReason::OwnerMismatch)
        );
        assert_eq!(
            state.apply(
                payload(("u1", "c1", "e2", "dxgi:0"), "disp-0", 1, 2000, false),
                t0
            ),
            Err(CollaborationAnnotationDenyReason::EpochMismatch)
        );
        assert_eq!(
            state.apply(
                payload(("u1", "c1", "e1", "dxgi:1"), "disp-0", 1, 2000, false),
                t0
            ),
            Err(CollaborationAnnotationDenyReason::VideoSourceChanged)
        );

        // Two displays maintain independent layers.
        assert_eq!(
            state.apply(
                payload(("u1", "c1", "e1", "dxgi:0"), "disp-0", 2, 2000, false),
                t0
            ),
            Ok(true)
        );
        assert_eq!(
            state.apply(
                payload(("u1", "c1", "e1", "dxgi:0"), "disp-1", 1, 4000, false),
                t0
            ),
            Ok(true)
        );
        assert_eq!(state.active_display_count(), 2);

        // Stale generation on disp-0 is rejected.
        assert_eq!(
            state.apply(
                payload(("u1", "c1", "e1", "dxgi:0"), "disp-0", 1, 2000, false),
                t0
            ),
            Err(CollaborationAnnotationDenyReason::VideoSourceChanged)
        );

        // TTL expiry removes disp-0 while keeping disp-1.
        let expired = state.prune_expired(t0 + Duration::from_millis(2500));
        assert_eq!(expired, vec!["disp-0".to_string()]);
        assert!(state.layer("disp-0").is_none());
        assert!(state.layer("disp-1").is_some());

        // Clear removes disp-1.
        assert_eq!(
            state.apply(
                payload(("u1", "c1", "e1", "dxgi:0"), "disp-1", 2, 1000, true),
                t0 + Duration::from_millis(2500)
            ),
            Ok(true)
        );
        assert_eq!(state.active_display_count(), 0);
        assert!(!window_label_for_display("disp:0").contains(':'));
        assert!(!window_label_for_display("disp-0").contains("whiteboard"));
    }

    #[test]
    fn store_applies_daemon_updates_rejects_stale_generation_and_clears_on_reset() {
        let store = CollaborationAnnotationStore::new();
        let t0 = Instant::now();

        // Direct strict apply rejects when unbound.
        assert_eq!(
            store.apply(
                payload(("u1", "c1", "e1", "dxgi:0"), "disp-0", 1, 5000, false),
                t0
            ),
            Err(CollaborationAnnotationDenyReason::SessionNotFound)
        );

        // Daemon-verified apply binds and returns a sorted read-only snapshot.
        let snap = store
            .apply_daemon_verified(
                payload(("u1", "c1", "e1", "dxgi:0"), "disp-0", 3, 5000, false),
                t0,
            )
            .unwrap();
        assert_eq!(snap.len(), 1);
        assert_eq!(snap[0].display_key, "disp-0");
        assert_eq!(snap[0].source_generation, 3);

        // Stale generation within the same session is still rejected.
        assert_eq!(
            store.apply_daemon_verified(
                payload(("u1", "c1", "e1", "dxgi:0"), "disp-0", 2, 5000, false),
                t0
            ),
            Err(CollaborationAnnotationDenyReason::VideoSourceChanged)
        );

        // Switching session epoch clears prior overlays immediately.
        let snap = store
            .apply_daemon_verified(
                payload(("u1", "c1", "e2", "dxgi:0"), "disp-1", 1, 5000, false),
                t0,
            )
            .unwrap();
        assert_eq!(snap.len(), 1);
        assert_eq!(snap[0].display_key, "disp-1");

        // Reset clears binding and overlays.
        store.bind_session(None);
        assert!(store.snapshot(t0).is_empty());
    }
}
