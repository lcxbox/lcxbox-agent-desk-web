use windows::Win32::{
    Foundation::GetLastError,
    UI::Input::KeyboardAndMouse::{
        INPUT, INPUT_KEYBOARD, KEYBD_EVENT_FLAGS, KEYEVENTF_KEYUP, SendInput, VIRTUAL_KEY,
    },
};

use crate::{
    error::InputError,
    model::data_channel::{KeyboardEventData, KeyboardEventHandler},
    windows_event::mark_browser_input,
};

pub struct WindowsKeyboardEventHandler {}

impl KeyboardEventHandler for WindowsKeyboardEventHandler {
    fn handle_key_down(&mut self, event: &KeyboardEventData) -> Result<(), InputError> {
        if !crate::windows_event::follow_input_desktop() {
            return Ok(());
        }
        let mut input = INPUT {
            r#type: INPUT_KEYBOARD,
            ..Default::default()
        };
        input.Anonymous.ki.wVk = VIRTUAL_KEY(event.key_code as u16);
        input.Anonymous.ki.dwFlags = KEYBD_EVENT_FLAGS(0);
        mark_browser_input(&mut input);
        let inputs = [input];
        unsafe {
            let result = SendInput(&inputs, size_of::<[INPUT; 1]>() as i32);
            if result == 0 {
                let last_error = GetLastError();
                log::error!(
                    "Failed to send key down event for key code {}, error: {:?}",
                    event.key_code,
                    last_error
                );
            }
        };
        Ok(())
    }

    fn handle_key_up(&mut self, event: &KeyboardEventData) -> Result<(), InputError> {
        if !crate::windows_event::follow_input_desktop() {
            return Ok(());
        }
        let mut input = INPUT {
            r#type: INPUT_KEYBOARD,
            ..Default::default()
        };
        // see https://learn.microsoft.com/zh-cn/windows/win32/inputdev/virtual-key-codes
        input.Anonymous.ki.wVk = VIRTUAL_KEY(event.key_code as u16);
        input.Anonymous.ki.dwFlags = KEYEVENTF_KEYUP;
        mark_browser_input(&mut input);
        let inputs = [input];
        unsafe {
            let result = SendInput(&inputs, size_of::<[INPUT; 1]>() as i32);
            if result == 0 {
                let last_error = GetLastError();
                log::error!(
                    "Failed to send key up event for key code {}, error: {:?}",
                    event.key_code,
                    last_error
                );
            }
        };
        Ok(())
    }
}
