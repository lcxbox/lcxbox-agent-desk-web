//! Only session preferences belong in [desk]. The concrete encoder arguments
//! and DXGI flag are transient, even when the worker receives settings as JSON.
use desk_signal_facade::model::{
    audio_capture::SelectedAudioDevice,
    desk_settings::{DeskSettings, PrivateScreenSettings},
};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

// Keep the two projections in sync with a single list of persisted fields.
macro_rules! desk_preferences {
    ($($field:ident: $ty:ty),+ $(,)?) => {
        #[derive(Serialize, Deserialize)]
        #[serde(default)]
        struct HostDeskSettings {
            $($field: $ty),+
        }

        impl From<DeskSettings> for HostDeskSettings {
            fn from(s: DeskSettings) -> Self {
                Self { $($field: s.$field),+ }
            }
        }

        impl From<HostDeskSettings> for DeskSettings {
            fn from(s: HostDeskSettings) -> Self {
                Self { $($field: s.$field,)+ ..Self::default() }
            }
        }
    };
}

desk_preferences! {
    video_device_name: String,
    video_quality: u32,
    adaptive_web_page_resolution: bool,
    video_fps: u32,
    show_mouse: bool,
    image_capture: Option<String>,
    audio_capture: Option<String>,
    video_encoder: Option<String>,
    audio_device: Option<SelectedAudioDevice>,
    audio_encoder: Option<String>,
    private_screen: PrivateScreenSettings,
    display_name: Option<String>,
    wayland_control_mode: Option<String>,
    enable_dirty_rect: bool,
    adaptive_bitrate: bool,
}

impl Default for HostDeskSettings {
    fn default() -> Self {
        DeskSettings::default().into()
    }
}

pub(super) fn serialize<S: Serializer>(
    value: &DeskSettings,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    HostDeskSettings::from(value.clone()).serialize(serializer)
}

pub(super) fn deserialize<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<DeskSettings, D::Error> {
    HostDeskSettings::deserialize(deserializer).map(Into::into)
}
