//! Encoders that declare `is_zero_delay()` must hand back, from each
//! `encode` call, the picture of exactly the frame that call was given.
//! Each output is decoded and compared against its own input, so an
//! encoder that delays or reorders output fails even when the output count
//! per call still looks right.

use desk_signal_facade::model::desk_settings::{H264EncoderSettings, X264EncoderSettings};
use desk_signal_facade::model::image_capture::{DisplayInfo, DisplayRect};
use openh264::decoder::Decoder;
use openh264::formats::YUVSource;

use crate::model::image_capture::{ImageInfo, ImageType};
use crate::model::video_encoder::VideoEncoder;
use desk_signal_facade::model::desk_settings::VpxEncoderSettings;

use crate::video_encoder::h264_encoder::H264Encoder;
use crate::video_encoder::vpx_encoder::VpxEncoder;
use crate::video_encoder::x264_encoder::X264Encoder;

const WIDTH: u32 = 128;
const HEIGHT: u32 = 128;

struct SolidBgraImage {
    data: Vec<u8>,
}

impl SolidBgraImage {
    fn new(fill: u8) -> Self {
        Self {
            data: vec![fill; (WIDTH * HEIGHT * 4) as usize],
        }
    }
}

impl ImageInfo for SolidBgraImage {
    fn get_type(&self) -> ImageType {
        ImageType::BGRA
    }
    fn get_data(&self) -> &[u8] {
        &self.data
    }
    fn get_width(&self) -> u32 {
        WIDTH
    }
    fn get_height(&self) -> u32 {
        HEIGHT
    }
}

fn display_info() -> DisplayInfo {
    DisplayInfo {
        desktop_coordinates: DisplayRect {
            left: 0,
            top: 0,
            right: WIDTH as i32,
            bottom: HEIGHT as i32,
        },
        ..Default::default()
    }
}

fn mean_luma(decoder: &mut Decoder, bitstream: &[u8]) -> u32 {
    let picture = decoder
        .decode(bitstream)
        .expect("decode output")
        .expect("each output must decode to a picture on its own");
    let (width, height) = picture.dimensions();
    let (y_stride, _, _) = picture.strides();
    let luma = picture.y();
    let sum: u64 = (0..height)
        .flat_map(|row| &luma[row * y_stride..row * y_stride + width])
        .map(|&v| u64::from(v))
        .sum();
    (sum / (width * height) as u64) as u32
}

/// Alternates dark and bright frames; every call must yield exactly one
/// non-empty output whose decoded brightness matches that call's input.
fn assert_each_output_is_its_input(encoder: &mut dyn VideoEncoder) {
    assert!(encoder.is_zero_delay());
    let mut decoder = Decoder::new().expect("openh264 decoder");
    let dark = SolidBgraImage::new(0x10);
    let bright = SolidBgraImage::new(0xF0);
    for (index, (frame, is_bright)) in [(&dark, false), (&bright, true)]
        .into_iter()
        .cycle()
        .take(6)
        .enumerate()
    {
        let outputs = encoder.encode(frame, false).expect("encode frame");
        assert_eq!(outputs.len(), 1, "frame {index}: one output per call");
        assert!(!outputs[0].nal_bytes.is_empty(), "frame {index}: payload");
        let luma = mean_luma(&mut decoder, &outputs[0].nal_bytes);
        if is_bright {
            assert!(luma > 180, "frame {index}: expected bright, luma {luma}");
        } else {
            assert!(luma < 60, "frame {index}: expected dark, luma {luma}");
        }
    }
}

#[test]
fn openh264_returns_the_picture_it_was_given() {
    let mut encoder = H264Encoder::new(H264EncoderSettings::default());
    assert_each_output_is_its_input(&mut encoder);
}

#[test]
fn x264_returns_the_picture_it_was_given() {
    let mut encoder = X264Encoder::new(X264EncoderSettings::default(), &display_info(), 30)
        .expect("create x264 encoder");
    assert_each_output_is_its_input(&mut encoder);
}

/// Encodes alternating frames with distinct timestamps straight through the
/// libvpx encoder this wrapper configured, and reports the timestamps of the
/// packets each call returned.
fn vpx_output_timestamps(codec: vpx_encode::VideoCodecId, calls: i64) -> (bool, Vec<Vec<i64>>) {
    let mut encoder = VpxEncoder::new(codec, VpxEncoderSettings::default(), &display_info())
        .expect("create vpx encoder");
    let size = (WIDTH * HEIGHT * 3 / 2) as usize;
    let outputs = (0..calls)
        .map(|i| {
            let frame = vec![if i % 2 == 0 { 0x20 } else { 0xD0 }; size];
            encoder
                .encoder
                .encode(i, &frame)
                .expect("encode frame")
                .map(|packet| packet.pts)
                .collect()
        })
        .collect();
    (encoder.is_zero_delay(), outputs)
}

#[test]
fn vp8_returns_the_frame_it_was_given() {
    let (zero_delay, outputs) = vpx_output_timestamps(vpx_encode::VideoCodecId::VP8, 30);
    assert!(zero_delay);
    for (i, packets) in outputs.iter().enumerate() {
        assert_eq!(packets, &vec![i as i64], "call {i}");
    }
}

/// VP9 keeps libvpx's default look-ahead, so a call returns a frame
/// submitted many calls earlier. If this starts failing because VP9 now
/// answers each call with its own frame, it can be marked zero-delay.
#[test]
fn vp9_holds_frames_back_and_is_not_zero_delay() {
    let (zero_delay, outputs) = vpx_output_timestamps(vpx_encode::VideoCodecId::VP9, 30);
    assert!(!zero_delay);
    assert!(outputs[0].is_empty(), "the first call returns nothing");
    let first_output = outputs
        .iter()
        .position(|p| !p.is_empty())
        .expect("VP9 eventually emits");
    assert_eq!(outputs[first_output], vec![0], "output trails the input");
}
