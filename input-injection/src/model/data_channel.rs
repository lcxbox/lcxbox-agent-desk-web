use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use crate::error::InputError;

/// Signal request control data
#[derive(Clone, Copy, Debug, Deserialize, Serialize, ToSchema, Default)]
#[serde(default)]
pub struct SignalRequestControlData {
    /// whether the control request is accepted
    pub accept: bool,
    /// whether to accept file transfer
    pub accept_file_transfer: bool,
    /// whether to accept clipboard sync
    pub accept_clipboard_sync: bool,
}

/// Mouse event data structure
/// https://developer.mozilla.org/zh-CN/docs/Web/API/MouseEvent
#[derive(Clone, Debug, Deserialize, Serialize, ToSchema, Default)]
pub struct MouseEventData {
    /// mouse event type, e.g. "mousemove", "mousedown", "mouseup", "click", "dblclick", "contextmenu", "wheel"
    pub event: String,
    /// mouse x coordinate(relative to the viewport)
    pub x: f64,
    /// mouse y coordinate(relative to the viewport)
    pub y: f64,
    ///Returns true if the alt key was down when the mouse event was fired.
    pub alt_key: bool,
    /// The button number that was pressed or released (if applicable) when the mouse event was fired.
    pub button: i32,
    /// The buttons being pressed (if any) when the mouse event was fired.
    pub buttons: i32,

    /// The distance that the mouse wheel has been rotated around the X axis (if applicable) when the mouse event was fired.
    pub delta_x: f64,
    /// The distance that the mouse wheel has been rotated around the Y axis (if applicable) when the mouse event was fired.
    pub delta_y: f64,
    /// Sequence number to prevent unordered packets (UDP-like channel) from overwriting newer states.
    pub sequence_number: Option<u64>,
    /// Controller `performance.now()` (ms) when the event was sent. Only
    /// present while the controller samples input-to-display latency; the
    /// host never interprets it and only echoes it back to the same controller.
    pub client_time: Option<f64>,
}

/// Keyboard event data structure
/// https://developer.mozilla.org/zh-CN/docs/Web/API/KeyboardEvent
#[derive(Clone, Debug, Deserialize, Serialize, ToSchema, Default)]
pub struct KeyboardEventData {
    /// keyboard event type, e.g. "keydown", "keyup", "keypress"
    pub event: String,
    /// key value, e.g. "a", see https://developer.mozilla.org/zh-CN/docs/Web/API/UI_Events/Keyboard_event_key_values
    pub key: String,
    /// key code, e.g. "KeyA", "Enter", see https://developer.mozilla.org/zh-CN/docs/Web/API/KeyboardEvent/code#code_values
    pub code: String,
    /// Legacy browser/Windows virtual-key code, e.g. 65 for "a". This is not a Linux evdev code.
    /// See https://developer.mozilla.org/zh-CN/docs/Web/API/KeyboardEvent/keyCode
    pub key_code: u32,
    /// whether the key is a system key
    pub alt_key: bool,
    /// whether the ctrl key is pressed
    pub ctrl_key: bool,
    /// whether the shift key is pressed
    pub shift_key: bool,
    /// whether the meta key is pressed
    pub meta_key: bool,
    /// location of the key on the keyboard
    pub location: i32,
    /// whether the key is repeated
    pub repeat: bool,
    /// whether the key is composing
    pub is_composing: bool,
    /// Controller `performance.now()` (ms) when the event was sent; see
    /// [`MouseEventData::client_time`].
    pub client_time: Option<f64>,
}

#[derive(Serialize, Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct ClipboardEventData {
    pub r#type: String, // "text", "image_start", "image_chunk", "image_end", "error"
    pub content: Option<String>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub total_bytes: Option<u64>,
    pub chunk_count: Option<u32>,
    pub index: Option<u32>,
}

/// Mouse Event Handler Trait
pub trait MouseEventHandler {
    /// Handle mouse event
    fn handle_mouse_event(&mut self, event: &MouseEventData) -> Result<(), InputError> {
        match event.event.as_str() {
            "mousemove" => self.handle_mouse_move(event),
            "mousedown" => self.handle_mouse_down(event),
            "mouseup" => self.handle_mouse_up(event),
            "wheel" => self.handle_mouse_wheel(event),
            _ => {
                log::warn!("Unsupported mouse event type: {}", event.event);
                Ok(())
            }
        }
    }

    /// Handle mouse move event
    fn handle_mouse_move(&mut self, event: &MouseEventData) -> Result<(), InputError>;

    /// Handle mouse down event
    fn handle_mouse_down(&mut self, event: &MouseEventData) -> Result<(), InputError>;

    /// Handle mouse up event
    fn handle_mouse_up(&mut self, event: &MouseEventData) -> Result<(), InputError>;
    /// Handle mouse wheel event
    fn handle_mouse_wheel(&mut self, event: &MouseEventData) -> Result<(), InputError>;
}

pub trait KeyboardEventHandler {
    /// Handle keyboard event
    fn handle_keyboard_event(&mut self, event: &KeyboardEventData) -> Result<(), InputError> {
        match event.event.as_str() {
            "keydown" => self.handle_key_down(event),
            "keyup" => self.handle_key_up(event),
            _ => {
                log::warn!("Unsupported keyboard event type: {}", event.event);
                Ok(())
            }
        }
    }
    /// Handle key down event
    fn handle_key_down(&mut self, event: &KeyboardEventData) -> Result<(), InputError>;

    /// Handle key up event
    fn handle_key_up(&mut self, event: &KeyboardEventData) -> Result<(), InputError>;
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Controllers that do not sample latency (Android, iOS, older web
    /// builds) send no `client_time`; their events must decode unchanged.
    #[test]
    fn client_time_is_optional_on_input_events() {
        let mouse: MouseEventData = serde_json::from_str(
            r#"{"event":"mousemove","x":0.5,"y":0.25,"alt_key":false,"button":0,"buttons":0,"delta_x":0,"delta_y":0,"sequence_number":3}"#,
        )
        .unwrap();
        assert_eq!(mouse.client_time, None);
        assert_eq!(mouse.sequence_number, Some(3));

        let mouse: MouseEventData = serde_json::from_str(
            r#"{"event":"mousedown","x":0.5,"y":0.25,"alt_key":false,"button":0,"buttons":1,"delta_x":0,"delta_y":0,"sequence_number":0,"client_time":1234.5}"#,
        )
        .unwrap();
        assert_eq!(mouse.client_time, Some(1234.5));

        let key = r#"{"event":"keydown","key":"a","code":"KeyA","key_code":65,"alt_key":false,"ctrl_key":false,"shift_key":false,"meta_key":false,"location":0,"repeat":false,"is_composing":false"#;
        let plain: KeyboardEventData = serde_json::from_str(&format!("{key}}}")).unwrap();
        assert_eq!(plain.client_time, None);
        let stamped: KeyboardEventData =
            serde_json::from_str(&format!(r#"{key},"client_time":42.25}}"#)).unwrap();
        assert_eq!(stamped.client_time, Some(42.25));
        assert_eq!(stamped.code, "KeyA");
    }

    /// Required fields stay required: adding the optional timestamp must
    /// not let a malformed event decode with defaulted coordinates.
    #[test]
    fn required_fields_are_still_required() {
        assert!(
            serde_json::from_str::<MouseEventData>(r#"{"event":"mousemove","client_time":1.0}"#)
                .is_err()
        );
    }
}
