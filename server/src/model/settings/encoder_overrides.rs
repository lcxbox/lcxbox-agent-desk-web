//! Sparse host overrides. Size, frame rate and quality are only known at
//! encoder creation, so resolving these settings at load time would freeze
//! the bitrate on every subsequent resize.
use desk_signal_facade::model::{
    desk_settings::DeskSettings, image_capture::DisplayInfo, media_capability::VideoEncoderId,
};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(default)]
pub struct EncoderOverrides {
    #[serde(skip_serializing_if = "is_default")]
    pub x264_encoder: X264Overrides,
    #[serde(skip_serializing_if = "is_default")]
    pub h264_encoder: H264Overrides,
    #[serde(skip_serializing_if = "is_default")]
    pub vp8_encoder: VpxOverrides,
    #[serde(skip_serializing_if = "is_default")]
    pub vp9_encoder: VpxOverrides,
    #[serde(skip_serializing_if = "is_default")]
    pub av1_encoder: Av1Overrides,
    #[serde(skip_serializing_if = "is_default")]
    pub opus_encoder: OpusOverrides,
}

fn is_default<T: Default + PartialEq>(value: &T) -> bool {
    value == &T::default()
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct X264Overrides {
    pub quality: Option<u32>,
    pub gop: Option<u32>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct H264Overrides {
    pub bps: Option<u32>,
    pub gop: Option<u32>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct VpxOverrides {
    pub bps: Option<u32>,
    pub quality: Option<u32>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct Av1Overrides {
    pub crf: Option<u32>,
    pub preset: Option<u32>,
    pub rtc: Option<bool>,
    pub target_bps: Option<u32>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct OpusOverrides {
    pub application: Option<String>,
}

impl EncoderOverrides {
    pub fn is_empty(&self) -> bool {
        is_default(self)
    }

    /// Return a fresh input for the encoder factory. In particular the caller's
    /// session settings must never retain derived values between rebuilds.
    pub(crate) fn video(
        &self,
        source: &DeskSettings,
        encoder: VideoEncoderId,
        display: &DisplayInfo,
    ) -> DeskSettings {
        let mut settings = source.clone();
        match encoder {
            VideoEncoderId::X264 => {
                let mut input = source.get_x264_encoder_settings();
                input.quality = self.x264_encoder.quality.unwrap_or(input.quality);
                input.gop = self.x264_encoder.gop.unwrap_or(input.gop);
                settings.x264_encoder = Some(input);
            }
            VideoEncoderId::OpenH264 => {
                let mut input = source.get_h264_encoder_settings(display);
                input.bps = self.h264_encoder.bps.unwrap_or(input.bps);
                input.gop = self.h264_encoder.gop.unwrap_or(input.gop);
                settings.h264_encoder = Some(input);
            }
            VideoEncoderId::Vp8 | VideoEncoderId::Vp9 => {
                let (mut input, overrides, destination) = if encoder == VideoEncoderId::Vp8 {
                    (
                        source.get_vp8_encoder_settings(),
                        &self.vp8_encoder,
                        &mut settings.vp8_encoder,
                    )
                } else {
                    (
                        source.get_vp9_encoder_settings(),
                        &self.vp9_encoder,
                        &mut settings.vp9_encoder,
                    )
                };
                input.quality = overrides.quality.unwrap_or(input.quality);
                input.bps = overrides.bps.unwrap_or(input.bps);
                *destination = Some(input);
            }
            VideoEncoderId::Av1 => {
                // A zero target tells the factory to derive it from this CRF.
                let mut input = source.get_av1_encoder_settings(display);
                input.crf = self.av1_encoder.crf.unwrap_or(input.crf);
                input.preset = self.av1_encoder.preset.unwrap_or(input.preset);
                input.rtc = self.av1_encoder.rtc.unwrap_or(input.rtc);
                input.target_bps = self.av1_encoder.target_bps.unwrap_or_default();
                settings.av1_encoder = Some(input);
            }
        }
        settings
    }

    pub(crate) fn apply_audio(&self, settings: &mut DeskSettings) {
        if let Some(application) = &self.opus_encoder.application {
            settings.opus_encoder = Some(
                desk_signal_facade::model::desk_settings::OpusEncoderSettings {
                    application: application.clone(),
                    ..Default::default()
                },
            );
        }
    }
}
