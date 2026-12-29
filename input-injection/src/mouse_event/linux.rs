use evdev::{
    AbsInfo, AbsoluteAxisCode, AttributeSet, EventType, InputEvent, KeyCode, KeyEvent,
    UinputAbsSetup, uinput::VirtualDevice,
};

use crate::{
    error::InputError,
    linux_display::UINPUT_MOUSE_DEVICE_NAME,
    model::{
        data_channel::{MouseEventData, MouseEventHandler},
        geometry::SharedMonitorGeometry,
    },
};

pub struct UinputMouseEventHandler {
    pub virtual_device: VirtualDevice,
    pub wheel_acc_x: f64,
    pub wheel_acc_y: f64,
}

impl UinputMouseEventHandler {
    /// `geometry` is accepted for signature uniformity with the Windows
    /// and macOS backends, but uinput's absolute axis range is a fixed
    /// `0..32767` that the X / Wayland compositor maps to its own
    /// screen / output. Applying a virtual-desktop offset here would
    /// push the cursor outside the reachable range, so the parameter
    /// is intentionally ignored. Multi-monitor cursor targeting on
    /// uinput would require either a separate
    /// virtual device per output or relative-mode emulation, neither
    /// of which is in scope today.
    pub fn new(_geometry: SharedMonitorGeometry) -> Result<Self, InputError> {
        // https://www.kernel.org/doc/html/v4.12/input/uinput.html
        let mut keys = AttributeSet::<KeyCode>::new();
        keys.insert(evdev::KeyCode::BTN_LEFT);
        keys.insert(evdev::KeyCode::BTN_RIGHT);
        keys.insert(evdev::KeyCode::BTN_MIDDLE);

        let abs_setup = AbsInfo::new(0, 0, 32767, 0, 0, 0);

        let abs_x = UinputAbsSetup::new(AbsoluteAxisCode::ABS_X, abs_setup.clone());
        let abs_y = UinputAbsSetup::new(AbsoluteAxisCode::ABS_Y, abs_setup.clone());

        let mut rel_axes = AttributeSet::new();
        rel_axes.insert(evdev::RelativeAxisCode::REL_WHEEL);
        rel_axes.insert(evdev::RelativeAxisCode::REL_HWHEEL);
        //let keyset = AttributeSetRef::from(keys);
        let virtual_device = VirtualDevice::builder()?
            .name(UINPUT_MOUSE_DEVICE_NAME)
            .input_id(evdev::InputId::new(
                evdev::BusType::BUS_USB,
                0x1234,
                0x5678,
                0x111,
            ))
            .with_keys(&keys)?
            .with_absolute_axis(&abs_x)?
            .with_absolute_axis(&abs_y)?
            .with_relative_axes(&rel_axes)?
            .build()?;
        Ok(Self {
            virtual_device,
            wheel_acc_x: 0.0,
            wheel_acc_y: 0.0,
        })
    }
}

impl MouseEventHandler for UinputMouseEventHandler {
    fn handle_mouse_move(&mut self, event: &MouseEventData) -> Result<(), InputError> {
        let input_event_x = InputEvent::new(
            EventType::ABSOLUTE.0,
            AbsoluteAxisCode::ABS_X.0,
            (event.x * 32767.0) as i32,
        );
        let input_event_y = InputEvent::new(
            EventType::ABSOLUTE.0,
            AbsoluteAxisCode::ABS_Y.0,
            (event.y * 32767.0) as i32,
        );
        let syn_event = InputEvent::new(EventType::SYNCHRONIZATION.0, 0, 0);
        let result = self
            .virtual_device
            .emit(&[input_event_x, input_event_y, syn_event]);
        if let Err(e) = result {
            log::error!("Failed to emit mouse move event: {}", e);
            return Err(InputError::from(e));
        } else {
            log::trace!(
                "Mouse move event emitted successfully, x: {}, y: {}",
                event.x,
                event.y
            );
        }
        Ok(())
    }

    fn handle_mouse_down(&mut self, event: &MouseEventData) -> Result<(), InputError> {
        let code = match event.button {
            0 => evdev::KeyCode::BTN_LEFT,
            1 => evdev::KeyCode::BTN_MIDDLE,
            2 => evdev::KeyCode::BTN_RIGHT,
            _ => {
                log::warn!("Unsupported mouse button: {}", event.button);
                return Ok(());
            }
        };
        let down_event = *KeyEvent::new(code, 1);
        let syn_event = InputEvent::new(EventType::SYNCHRONIZATION.0, 0, 0);
        let result = self.virtual_device.emit(&[down_event, syn_event]);
        if let Err(e) = result {
            log::error!("Failed to emit mouse down event: {}", e);
            return Err(InputError::from(e));
        } else {
            log::info!(
                "Mouse down event emitted successfully, button: {}",
                event.button
            );
        }
        Ok(())
    }

    fn handle_mouse_up(&mut self, event: &MouseEventData) -> Result<(), InputError> {
        let code = match event.button {
            0 => evdev::KeyCode::BTN_LEFT,
            1 => evdev::KeyCode::BTN_MIDDLE,
            2 => evdev::KeyCode::BTN_RIGHT,
            _ => {
                log::warn!("Unsupported mouse button: {}", event.button);
                return Ok(());
            }
        };
        let up_event = *KeyEvent::new(code, 0);
        let syn_event = InputEvent::new(EventType::SYNCHRONIZATION.0, 0, 0);
        let result = self.virtual_device.emit(&[up_event, syn_event]);
        if let Err(e) = result {
            log::error!("Failed to emit mouse up event: {}", e);
            return Err(InputError::from(e));
        } else {
            log::info!(
                "Mouse up event emitted successfully, button: {}",
                event.button
            );
        }
        Ok(())
    }

    fn handle_mouse_wheel(&mut self, event: &MouseEventData) -> Result<(), InputError> {
        const WHEEL_STEP: f64 = 100.0;
        const MAX_WHEEL_TICKS_PER_EVENT: i32 = 120;
        let ticks_y = accumulate_wheel_ticks(
            &mut self.wheel_acc_y,
            event.delta_y,
            WHEEL_STEP,
            MAX_WHEEL_TICKS_PER_EVENT,
        );
        let ticks_x = accumulate_wheel_ticks(
            &mut self.wheel_acc_x,
            event.delta_x,
            WHEEL_STEP,
            MAX_WHEEL_TICKS_PER_EVENT,
        );

        if ticks_x == 0 && ticks_y == 0 {
            return Ok(());
        }

        let mut events = Vec::new();
        if ticks_y != 0 {
            let wheel_event_y = evdev::InputEvent::new(
                evdev::EventType::RELATIVE.0,
                evdev::RelativeAxisCode::REL_WHEEL.0,
                -ticks_y,
            );
            events.push(wheel_event_y);
        }
        if ticks_x != 0 {
            let wheel_event_x = evdev::InputEvent::new(
                evdev::EventType::RELATIVE.0,
                evdev::RelativeAxisCode::REL_HWHEEL.0,
                ticks_x,
            );
            events.push(wheel_event_x);
        }

        events.push(evdev::InputEvent::new(
            evdev::EventType::SYNCHRONIZATION.0,
            evdev::SynchronizationCode::SYN_REPORT.0,
            0,
        ));

        self.virtual_device.emit(&events)?;
        Ok(())
    }
}

/// Accumulate wheel delta in O(1) time, ignoring non-finite input and clamping
/// both emitted ticks and the residual accumulator so extreme deltas cannot hang.
fn accumulate_wheel_ticks(acc: &mut f64, delta: f64, step: f64, max_ticks: i32) -> i32 {
    if !delta.is_finite() || !step.is_finite() || step <= 0.0 || max_ticks <= 0 {
        return 0;
    }
    if !acc.is_finite() {
        *acc = 0.0;
    }
    let total = *acc + delta;
    if !total.is_finite() {
        *acc = 0.0;
        return if delta.is_sign_positive() {
            max_ticks
        } else {
            -max_ticks
        };
    }
    let raw_ticks = (total / step).trunc();
    let clamped = raw_ticks.clamp(-(max_ticks as f64), max_ticks as f64) as i32;
    *acc = (total - raw_ticks * step).clamp(-step, step);
    clamped
}

#[cfg(test)]
mod wheel_tests {
    use super::accumulate_wheel_ticks;

    #[test]
    fn accumulates_normal_and_negative_deltas() {
        let mut acc = 0.0;
        assert_eq!(accumulate_wheel_ticks(&mut acc, 40.0, 100.0, 120), 0);
        assert_eq!(accumulate_wheel_ticks(&mut acc, 80.0, 100.0, 120), 1);
        assert!((acc - 20.0).abs() < 1e-6);
        assert_eq!(accumulate_wheel_ticks(&mut acc, -250.0, 100.0, 120), -2);
        assert!((acc - (-30.0)).abs() < 1e-6);
    }

    #[test]
    fn clamps_extreme_and_ignores_non_finite_deltas() {
        let mut acc = 0.0;
        assert_eq!(accumulate_wheel_ticks(&mut acc, 1e30, 100.0, 120), 120);
        assert!(acc.abs() <= 100.0);
        assert_eq!(accumulate_wheel_ticks(&mut acc, -1e30, 100.0, 120), -120);
        assert!(acc.abs() <= 100.0);
        assert_eq!(
            accumulate_wheel_ticks(&mut acc, f64::INFINITY, 100.0, 120),
            0
        );
        assert_eq!(accumulate_wheel_ticks(&mut acc, f64::NAN, 100.0, 120), 0);
    }
}
