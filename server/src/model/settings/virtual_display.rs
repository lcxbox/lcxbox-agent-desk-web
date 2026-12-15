use desk_signal_facade::model::virtual_display::{
    DEFAULT_ADAPTIVE_DEBOUNCE_MS, DEFAULT_ADAPTIVE_MIN_DELTA_PX,
};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

/// Default daemon-side rate limit (ms) between accepted auto
/// `ChangeDisplaySettings` requests. Defensive against a buggy / runaway
/// client that bypasses the browser-side debounce. Should be much smaller
/// than `DEFAULT_ADAPTIVE_DEBOUNCE_MS` so a single well-behaved client
/// never trips it.
pub const DEFAULT_ADAPTIVE_THROTTLE_MS: u64 = 1_000;

/// Default pre-detach prompt duration (ms) before entering exclusive
/// mode. 5 seconds matches the design: enough time for the local user
/// to react before physical displays go dark, short enough that the
/// remote user does not have to wait long.
pub const DEFAULT_EXCLUSIVE_PROMPT_MS: u32 = 5_000;

/// Windows IDD preferences for the service daemon and shared adaptive
/// resolution thresholds for physical and virtual displays.
#[derive(Clone, Debug, Deserialize, Serialize, ToSchema, PartialEq, Eq)]
#[serde(default)]
pub struct VirtualDisplaySettings {
    /// Whether the daemon should create the Windows IDD virtual
    /// monitor at startup. Service-daemon mode only — other startup
    /// modes ignore the flag entirely. The `/api/desk/settings/virtual-display`
    /// PATCH endpoint rejects `enabled = true` (with body code
    /// `PRECONDITION_FAILED`) unless the driver is already staged.
    pub enabled: bool,
    /// Browser-side trailing-edge debounce window (ms) for the adaptive
    /// resolution hook. Resize events within this window reset the
    /// timer; the send fires only after the wrapper has been stable for
    /// this many ms. Sourced from `config.toml`; ferried to the browser
    /// via `RemoteAccessInitializedData::adaptive_resolution`.
    pub adaptive_debounce_ms: Option<u64>,
    /// Daemon-side minimum interval (ms) between accepted auto
    /// ChangeDisplaySettings requests. `0` is allowed and disables the
    /// defense entirely.
    pub adaptive_throttle_ms: Option<u64>,
    /// Minimum pixel delta on either axis the browser hook treats as
    /// significant. Below this, both width and height changes are
    /// skipped to suppress micro-jitter from cursor-driven resize loops.
    pub adaptive_min_delta_px: Option<u32>,
    /// Exclusive mode: when a remote control session is accepted and
    /// the virtual display is attached, the daemon asks the worker to
    /// detach all physical displays so Windows migrates existing
    /// windows onto the virtual display. Gated on accept_control to
    /// avoid locking the local user out of the UAC / authorization
    /// surface. Default off so a fresh install keeps the existing
    /// "extend mode" behavior.
    pub exclusive: bool,
    /// Pre-detach prompt window duration (ms) shown on physical
    /// displays before they are detached. Gives the local user time
    /// to react. `0` skips the prompt entirely.
    pub prompt_ms: u32,
}

impl Default for VirtualDisplaySettings {
    fn default() -> Self {
        Self {
            enabled: false,
            adaptive_debounce_ms: None,
            adaptive_throttle_ms: None,
            adaptive_min_delta_px: None,
            exclusive: false,
            prompt_ms: DEFAULT_EXCLUSIVE_PROMPT_MS,
        }
    }
}

impl VirtualDisplaySettings {
    pub fn adaptive_debounce_ms(&self) -> u64 {
        self.adaptive_debounce_ms
            .unwrap_or(DEFAULT_ADAPTIVE_DEBOUNCE_MS)
    }
    pub fn adaptive_throttle_ms(&self) -> u64 {
        self.adaptive_throttle_ms
            .unwrap_or(DEFAULT_ADAPTIVE_THROTTLE_MS)
    }
    pub fn adaptive_min_delta_px(&self) -> u32 {
        self.adaptive_min_delta_px
            .unwrap_or(DEFAULT_ADAPTIVE_MIN_DELTA_PX)
    }

    /// Lowest debounce honoured. Below this the browser would issue an
    /// effectively per-frame ChangeDisplaySettings storm — there is no
    /// useful operator scenario for that.
    const DEBOUNCE_MIN_MS: u64 = 100;
    /// Upper bound on debounce. Browser `setTimeout` accepts up to
    /// 2^31-1 ms, but anything more than an hour is almost certainly a
    /// config typo. Clamp loudly so the operator notices.
    const DEBOUNCE_MAX_MS: u64 = 3_600_000;
    /// Throttle floor — `0` is explicitly allowed (means "no defense"),
    /// so the minimum is the same value as the floor.
    const THROTTLE_MIN_MS: u64 = 0;
    /// Throttle ceiling. A minute-long throttle is already a runaway
    /// configuration; anything higher is a typo.
    const THROTTLE_MAX_MS: u64 = 60_000;
    /// Delta floor must be at least 1 px — `0` would re-trigger the
    /// hook on every layout event, defeating the purpose.
    const DELTA_MIN_PX: u32 = 1;
    /// Delta ceiling caps the value at "no auto change unless the
    /// browser viewport jumps by ~half a 1080p height" — beyond this is
    /// almost certainly a typo. 1024 px is generous enough not to
    /// surprise legitimate operator preferences.
    const DELTA_MAX_PX: u32 = 1024;
    /// Exclusive-mode prompt ceiling. A full minute is already extreme;
    /// anything higher is almost certainly a typo. `0` is allowed (skip
    /// the prompt entirely) so the floor is the same as the value.
    const PROMPT_MIN_MS: u32 = 0;
    pub(crate) const PROMPT_MAX_MS: u32 = 60_000;

    /// Clamp out-of-range values that may arrive from a hand-edited
    /// `config.toml`. Called from `Settings::new` after deserialisation.
    /// Emits a warn-level log per clamped field so the operator sees
    /// the adjustment in the daemon log on next boot.
    pub fn sanitize(&mut self) {
        if let Some(v) = &mut self.adaptive_debounce_ms {
            clamp_u64(
                v,
                Self::DEBOUNCE_MIN_MS,
                Self::DEBOUNCE_MAX_MS,
                "adaptive_debounce_ms",
            );
        }
        if let Some(v) = &mut self.adaptive_throttle_ms {
            clamp_u64(
                v,
                Self::THROTTLE_MIN_MS,
                Self::THROTTLE_MAX_MS,
                "adaptive_throttle_ms",
            );
        }
        if let Some(v) = &mut self.adaptive_min_delta_px {
            *v = (*v).clamp(Self::DELTA_MIN_PX, Self::DELTA_MAX_PX);
        }
        let mut prompt = u64::from(self.prompt_ms);
        clamp_u64(
            &mut prompt,
            u64::from(Self::PROMPT_MIN_MS),
            u64::from(Self::PROMPT_MAX_MS),
            "exclusive_prompt_ms",
        );
        // Safe: the lo / hi bounds fit in u32 by construction.
        self.prompt_ms = prompt as u32;
    }
}

fn clamp_u64(v: &mut u64, lo: u64, hi: u64, name: &str) {
    if *v < lo || *v > hi {
        log::warn!(
            "[virtual-display] {name}={} out of [{lo},{hi}], clamping",
            *v
        );
        *v = (*v).clamp(lo, hi);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Default must keep the daemon's virtual display off so a fresh
    /// install does not unexpectedly create an IDD on first boot, AND
    /// the three new adaptive knobs default to the shared constants.
    #[test]
    fn virtual_display_settings_default_matches_expected() {
        let s = VirtualDisplaySettings::default();
        assert!(!s.enabled);
        assert_eq!(s.adaptive_debounce_ms(), 5_000);
        assert_eq!(s.adaptive_throttle_ms(), 1_000);
        assert_eq!(s.adaptive_min_delta_px(), 16);
        // Exclusive mode defaults to off; a fresh install must keep the
        // existing "extend mode" behavior so a service-daemon upgrade
        // does not surprise existing operators.
        assert!(!s.exclusive);
        assert_eq!(s.prompt_ms, 5_000);
    }

    /// TOML deserialised from an empty section populates each field with
    /// its type default, thanks to `#[serde(default)]` at the struct
    /// level and the manual `Default` impl using the shared constants.
    #[test]
    fn virtual_display_settings_empty_toml_defaults_to_disabled() {
        let s: VirtualDisplaySettings = toml::from_str("").expect("decode");
        assert_eq!(s, VirtualDisplaySettings::default());
    }

    /// Pre-adaptive-config toml only carries the `enabled` field. The
    /// three new fields must reach their defaults via `#[serde(default)]`
    /// — this is the upgrade path for an existing host that did not have
    /// adaptive_* in their config.toml.
    #[test]
    fn virtual_display_settings_legacy_toml_only_enabled_field_keeps_defaults() {
        let s: VirtualDisplaySettings = toml::from_str("enabled = true").expect("decode");
        assert!(s.enabled);
        assert_eq!(s.adaptive_debounce_ms(), 5_000);
        assert_eq!(s.adaptive_throttle_ms(), 1_000);
        assert_eq!(s.adaptive_min_delta_px(), 16);
        // Hosts upgrading from pre-exclusive configs must reach the
        // defaults via #[serde(default)] without writing the new keys.
        assert!(!s.exclusive);
        assert_eq!(s.prompt_ms, 5_000);
    }

    /// `enabled = true` round-trips through JSON intact, plus the three
    /// new adaptive fields keep their defaults.
    #[test]
    fn virtual_display_settings_json_roundtrip_true() {
        let s = VirtualDisplaySettings {
            enabled: true,
            ..Default::default()
        };
        let json = serde_json::to_string(&s).expect("encode");
        let back: VirtualDisplaySettings = serde_json::from_str(&json).expect("decode");
        assert_eq!(back, s);
    }

    /// All four fields round-trip through TOML — the on-disk format the
    /// daemon actually reads.
    #[test]
    fn virtual_display_settings_toml_roundtrip_true() {
        let s = VirtualDisplaySettings {
            enabled: true,
            adaptive_debounce_ms: Some(4_321),
            adaptive_throttle_ms: Some(567),
            adaptive_min_delta_px: Some(32),
            exclusive: true,
            prompt_ms: 3_000,
        };
        let toml_str = toml::to_string(&s).expect("encode");
        let back: VirtualDisplaySettings = toml::from_str(&toml_str).expect("decode");
        assert_eq!(back, s);
    }

    /// `prompt_ms = 0` is explicitly allowed (skip the prompt entirely).
    /// `sanitize` must leave it untouched.
    #[test]
    fn sanitize_allows_prompt_ms_zero() {
        let mut s = VirtualDisplaySettings {
            prompt_ms: 0,
            ..Default::default()
        };
        s.sanitize();
        assert_eq!(s.prompt_ms, 0);
    }

    /// Above the ceiling — a multi-minute prompt is almost certainly a
    /// typo. Clamp to PROMPT_MAX_MS (60s).
    #[test]
    fn sanitize_clamps_prompt_ms_above_maximum() {
        let mut s = VirtualDisplaySettings {
            prompt_ms: 300_000,
            ..Default::default()
        };
        s.sanitize();
        assert_eq!(s.prompt_ms, 60_000);
    }

    /// Below the floor — `0` is the most common "I disabled it" mistake
    /// for the debounce knob and would produce a per-resize signaling
    /// storm. Clamp it to `DEBOUNCE_MIN_MS`.
    #[test]
    fn sanitize_clamps_debounce_below_minimum() {
        let mut s = VirtualDisplaySettings {
            adaptive_debounce_ms: Some(0),
            ..Default::default()
        };
        s.sanitize();
        assert_eq!(s.adaptive_debounce_ms(), 100);
    }

    /// Above the ceiling — typoed `86_400_000` (24h) gets pulled back to
    /// 1h. The other fields are untouched.
    #[test]
    fn sanitize_clamps_debounce_above_maximum() {
        let mut s = VirtualDisplaySettings {
            adaptive_debounce_ms: Some(86_400_000),
            ..Default::default()
        };
        s.sanitize();
        assert_eq!(s.adaptive_debounce_ms(), 3_600_000);
        // Untouched defaults remain.
        assert_eq!(s.adaptive_throttle_ms(), 1_000);
        assert_eq!(s.adaptive_min_delta_px(), 16);
    }

    /// `throttle = 0` is explicitly allowed (operator opt-out of the
    /// daemon-side defense). It must not be clamped.
    #[test]
    fn sanitize_allows_throttle_zero() {
        let mut s = VirtualDisplaySettings {
            adaptive_throttle_ms: Some(0),
            ..Default::default()
        };
        s.sanitize();
        assert_eq!(s.adaptive_throttle_ms(), 0);
    }

    /// `delta = 0` would re-trigger on every layout event. Clamp to 1.
    #[test]
    fn sanitize_clamps_delta_zero_to_one() {
        let mut s = VirtualDisplaySettings {
            adaptive_min_delta_px: Some(0),
            ..Default::default()
        };
        s.sanitize();
        assert_eq!(s.adaptive_min_delta_px(), 1);
    }

    /// In-range values pass through untouched. This nails the contract
    /// that `sanitize` is idempotent on healthy configs.
    #[test]
    fn sanitize_leaves_in_range_values_untouched() {
        let original = VirtualDisplaySettings {
            enabled: true,
            adaptive_debounce_ms: Some(2_500),
            adaptive_throttle_ms: Some(500),
            adaptive_min_delta_px: Some(8),
            exclusive: true,
            prompt_ms: 4_500,
        };
        let mut s = original.clone();
        s.sanitize();
        assert_eq!(s, original);
    }
}
