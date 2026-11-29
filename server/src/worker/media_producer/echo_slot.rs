//! Per-connection slot holding the controller input that waits to be echoed
//! with the next video frame captured after it.
//!
//! The controller stamps an input with its own clock; the worker never reads
//! that value, it only hands it back with the first eligible content frame
//! whose capture started after the input was dispatched. The controller then
//! measures input-to-display on its own clock, so no clock is compared across
//! machines or processes.

use std::sync::Mutex as StdMutex;
use std::time::{Duration, Instant};

use desk_capture_engine::model::video_encoder::{NalInfo, VideoEncoder};
use desk_ipc_protocol::message::InputEcho;

/// A waiting input older than this is dropped instead of being echoed: a
/// local cursor move can produce no content frame at all, and a frame seconds
/// later says nothing about that input.
pub(super) const ECHO_MAX_AGE: Duration = Duration::from_secs(1);

#[derive(Debug, Clone, Copy)]
struct PendingEcho {
    echo: InputEcho,
    dispatched_at: Instant,
}

#[derive(Debug, Default)]
struct SlotState {
    /// Capture generation of the video thread allowed to take the input.
    generation: u64,
    pending: Option<PendingEcho>,
}

#[derive(Debug, Default)]
pub(super) struct EchoSlot {
    state: StdMutex<SlotState>,
}

impl EchoSlot {
    pub(super) fn new(generation: u64) -> Self {
        Self {
            state: StdMutex::new(SlotState {
                generation,
                pending: None,
            }),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, SlotState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Binds the slot to a newly started video thread. A thread of an older
    /// generation that has not exited yet can no longer take anything.
    pub(super) fn reset(&self, generation: u64) {
        *self.lock() = SlotState {
            generation,
            pending: None,
        };
    }

    pub(super) fn clear(&self) {
        self.lock().pending = None;
    }

    /// Records a dispatched input. The first input of a burst is kept until a
    /// frame takes it, so the sample covers the longest-waiting input; it is
    /// replaced only once it has gone stale.
    pub(super) fn register(&self, echo: InputEcho, dispatched_at: Instant) {
        let mut state = self.lock();
        let stale = state.pending.is_none_or(|p| {
            dispatched_at.saturating_duration_since(p.dispatched_at) > ECHO_MAX_AGE
        });
        if stale {
            state.pending = Some(PendingEcho {
                echo,
                dispatched_at,
            });
        }
    }

    /// Takes the waiting input for a frame of `generation` whose capture
    /// started at `capture_started`. An input dispatched after the capture
    /// began stays for a later frame; an input past [`ECHO_MAX_AGE`] is dropped.
    pub(super) fn take(
        &self,
        generation: u64,
        capture_started: Instant,
        now: Instant,
    ) -> Option<InputEcho> {
        let mut state = self.lock();
        if state.generation != generation {
            return None;
        }
        let pending = state.pending?;
        if now.saturating_duration_since(pending.dispatched_at) > ECHO_MAX_AGE {
            state.pending = None;
            return None;
        }
        if capture_started < pending.dispatched_at {
            return None;
        }
        state.pending = None;
        Some(pending.echo)
    }
}

/// Whether one encode call's outputs can be attributed to the frame it was
/// given. Several outputs from one call do not map one-to-one onto RTP
/// timestamps, an encoder with lookahead may return an earlier picture, and
/// an empty payload (a skipped frame) produces no packet to pair with.
pub(super) fn output_is_attributable(encoder: &dyn VideoEncoder, outputs: &[NalInfo]) -> bool {
    encoder.is_zero_delay() && matches!(outputs, [only] if !only.nal_bytes.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn echo(client_time: f64) -> InputEcho {
        InputEcho {
            client_time,
            daemon_rx_us: 7,
        }
    }

    #[test]
    fn keeps_the_first_input_until_it_goes_stale() {
        let slot = EchoSlot::new(1);
        let t0 = Instant::now();
        slot.register(echo(1.0), t0);
        slot.register(echo(2.0), t0 + Duration::from_millis(500));
        assert_eq!(
            slot.take(
                1,
                t0 + Duration::from_millis(600),
                t0 + Duration::from_millis(600)
            ),
            Some(echo(1.0))
        );

        slot.register(echo(3.0), t0);
        slot.register(echo(4.0), t0 + ECHO_MAX_AGE + Duration::from_millis(1));
        let later = t0 + ECHO_MAX_AGE + Duration::from_millis(5);
        assert_eq!(slot.take(1, later, later), Some(echo(4.0)));
    }

    #[test]
    fn a_stale_input_is_not_taken_without_a_new_one() {
        let slot = EchoSlot::new(1);
        let t0 = Instant::now();
        slot.register(echo(1.0), t0);
        let later = t0 + Duration::from_secs(5);
        assert_eq!(slot.take(1, later, later), None);
        slot.register(echo(2.0), later);
        assert_eq!(slot.take(1, later, later), Some(echo(2.0)));
    }

    #[test]
    fn a_frame_captured_before_dispatch_leaves_the_input_waiting() {
        let slot = EchoSlot::new(1);
        let t0 = Instant::now();
        let dispatched = t0 + Duration::from_millis(10);
        slot.register(echo(1.0), dispatched);
        assert_eq!(slot.take(1, t0, dispatched), None);
        assert_eq!(slot.take(1, dispatched, dispatched), Some(echo(1.0)));
        assert_eq!(slot.take(1, dispatched, dispatched), None);
    }

    #[test]
    fn only_the_current_generation_takes_and_reset_drops_the_pending_input() {
        let slot = EchoSlot::new(1);
        let t0 = Instant::now();
        slot.register(echo(1.0), t0);
        slot.reset(2);
        assert_eq!(slot.take(2, t0, t0), None, "reset drops the old input");

        slot.register(echo(2.0), t0);
        assert_eq!(slot.take(1, t0, t0), None, "old thread");
        assert_eq!(slot.take(2, t0, t0), Some(echo(2.0)));
    }

    #[test]
    fn clear_drops_the_pending_input() {
        let slot = EchoSlot::new(1);
        let t0 = Instant::now();
        slot.register(echo(1.0), t0);
        slot.clear();
        assert_eq!(slot.take(1, t0, t0), None);
    }

    struct StubEncoder {
        zero_delay: bool,
    }

    impl VideoEncoder for StubEncoder {
        fn encode(
            &mut self,
            _image_info: &dyn desk_capture_engine::model::image_capture::ImageInfo,
            _enable_dirty_rect: bool,
        ) -> Result<Vec<NalInfo>, desk_capture_engine::error::CaptureError> {
            Ok(vec![])
        }
        fn is_zero_delay(&self) -> bool {
            self.zero_delay
        }
    }

    fn nal(bytes: &'static [u8]) -> NalInfo {
        NalInfo {
            nal_bytes: bytes::Bytes::from_static(bytes),
            is_keyframe: false,
        }
    }

    #[test]
    fn only_a_single_non_empty_output_of_a_zero_delay_encoder_is_attributable() {
        let zero_delay = StubEncoder { zero_delay: true };
        let lookahead = StubEncoder { zero_delay: false };
        assert!(output_is_attributable(&zero_delay, &[nal(b"a")]));
        assert!(!output_is_attributable(&lookahead, &[nal(b"a")]));
        assert!(!output_is_attributable(&zero_delay, &[]));
        assert!(!output_is_attributable(&zero_delay, &[nal(b"")]));
        assert!(!output_is_attributable(
            &zero_delay,
            &[nal(b"a"), nal(b"b")]
        ));
    }
}
