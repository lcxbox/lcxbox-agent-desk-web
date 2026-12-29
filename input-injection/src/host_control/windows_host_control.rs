use arboard::Clipboard;
use desk_signal_facade::model::desk_settings::DeskSettings;

use crate::{
    error::InputError,
    host_control::send_private_screen_command,
    model::host_control::{ClipboardImage, HostControlHelper, PrivateScreenCommand},
};

pub struct WindowsHostControlHelper {
    clipboard: Clipboard,
    cmd_sender: Option<std::sync::mpsc::Sender<PrivateScreenCommand>>,
}

impl WindowsHostControlHelper {
    pub fn new(
        _desk_setting: &DeskSettings,
        cmd_sender: Option<std::sync::mpsc::Sender<PrivateScreenCommand>>,
    ) -> Result<Self, InputError> {
        let clipboard = Clipboard::new()?;
        Ok(Self {
            clipboard,
            cmd_sender,
        })
    }
}

impl HostControlHelper for WindowsHostControlHelper {
    fn enable_private_screen(
        &self,
        from_connection_id: &str,
        request_id: &str,
        enable: bool,
    ) -> Result<(), InputError> {
        send_private_screen_command(
            self.cmd_sender.as_ref(),
            from_connection_id,
            request_id,
            enable,
        );
        Ok(())
    }

    fn set_text_to_clipboard(&mut self, text: &str) -> Result<(), InputError> {
        self.clipboard.set_text(text)?;
        Ok(())
    }

    fn get_text_from_clipboard(&mut self) -> Result<Option<String>, InputError> {
        match self.clipboard.get_text() {
            Ok(text) => Ok(Some(text)),
            Err(arboard::Error::ContentNotAvailable) => Ok(None),
            Err(e) => Err(InputError::from(e)),
        }
    }

    fn get_image_from_clipboard(&mut self) -> Result<Option<ClipboardImage>, InputError> {
        match self.clipboard.get_image() {
            Ok(img) => Ok(Some(ClipboardImage {
                width: img.width,
                height: img.height,
                bytes: img.bytes,
            })),
            Err(arboard::Error::ContentNotAvailable) => Ok(None),
            Err(e) => Err(InputError::from(e)),
        }
    }

    fn set_image_to_clipboard(&mut self, image: &ClipboardImage) -> Result<(), InputError> {
        let img_data = arboard::ImageData {
            width: image.width,
            height: image.height,
            bytes: image.bytes.clone(),
        };
        self.clipboard.set_image(img_data)?;
        Ok(())
    }
}
