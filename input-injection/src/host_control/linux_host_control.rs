use arboard::Clipboard;
use desk_signal_facade::model::desk_settings::DeskSettings;

use crate::{
    error::InputError,
    host_control::send_private_screen_command,
    model::host_control::{HostControlHelper, PrivateScreenCommand},
};

pub struct LinuxHostControlHelper {
    clipboard: Option<Clipboard>,
    cmd_sender: Option<std::sync::mpsc::Sender<PrivateScreenCommand>>,
}

impl LinuxHostControlHelper {
    pub fn new(
        _desk_setting: &DeskSettings,
        cmd_sender: Option<std::sync::mpsc::Sender<PrivateScreenCommand>>,
    ) -> Result<Self, InputError> {
        let clipboard_result = Clipboard::new();
        let clipboard = match clipboard_result {
            Ok(clipboard) => Some(clipboard),
            Err(e) => {
                log::warn!("Failed to create clipboard: {}", e);
                None
            }
        };

        Ok(Self {
            clipboard,
            cmd_sender,
        })
    }
}

impl HostControlHelper for LinuxHostControlHelper {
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
        if let Some(ref mut clipboard) = self.clipboard {
            clipboard.set_text(text)?;
        } else {
            log::warn!("Clipboard is not available");
        }
        Ok(())
    }

    fn get_text_from_clipboard(&mut self) -> Result<Option<String>, InputError> {
        if let Some(ref mut clipboard) = self.clipboard {
            match clipboard.get_text() {
                Ok(text) => Ok(Some(text)),
                Err(arboard::Error::ContentNotAvailable) => Ok(None),
                Err(e) => Err(InputError::from(e)),
            }
        } else {
            log::warn!("Clipboard is not available");
            Ok(None)
        }
    }

    fn get_image_from_clipboard(
        &mut self,
    ) -> Result<Option<crate::model::host_control::ClipboardImage>, InputError> {
        if let Some(ref mut clipboard) = self.clipboard {
            match clipboard.get_image() {
                Ok(img) => Ok(Some(crate::model::host_control::ClipboardImage {
                    width: img.width,
                    height: img.height,
                    bytes: img.bytes,
                })),
                Err(arboard::Error::ContentNotAvailable) => Ok(None),
                Err(e) => Err(InputError::from(e)),
            }
        } else {
            log::warn!("Clipboard is not available");
            Ok(None)
        }
    }

    fn set_image_to_clipboard(
        &mut self,
        image: &crate::model::host_control::ClipboardImage,
    ) -> Result<(), InputError> {
        if let Some(ref mut clipboard) = self.clipboard {
            let img_data = arboard::ImageData {
                width: image.width,
                height: image.height,
                bytes: image.bytes.clone(),
            };
            clipboard.set_image(img_data)?;
        } else {
            log::warn!("Clipboard is not available");
        }
        Ok(())
    }
}
