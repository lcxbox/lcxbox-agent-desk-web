use std::sync::LazyLock;

use prometheus::{Histogram, register_histogram};
use yuv::{
    YuvChromaSubsampling, YuvConversionMode, YuvPlanarImageMut, YuvRange, YuvStandardMatrix,
    bgra_to_yuv420, rgb_to_yuv420,
};

use crate::{
    error::CaptureError,
    model::image_capture::{DirtyRect, ImageInfo, ImageType},
};

pub static CONVERT_TO_YUV_HISTOGRAM: LazyLock<Histogram> =
    LazyLock::new(|| register_histogram!("convert_to_yuv_histogram", "help").unwrap());

/// Persistent YUV420 buffer that keeps frame state between captures so only changed
/// regions need to be re-converted from BGRA.
///
/// Memory layout: [Y plane | U plane | V plane] contiguous in a single Vec<u8>.
/// Strides match the libvpx / yuv-crate I420 convention: `y_stride = width`,
/// `u/v_stride = ceil(width / 2)` and chroma rows = `ceil(height / 2)`. Using
/// `ceil` (not floor) matters when width or height is odd — the yuv crate's
/// `YuvPlanarImageMut::alloc` allocates chroma with `div_ceil(2)`, so a floor
/// here would mismatch the source slice in `update_full` and panic from
/// `copy_from_slice` (e.g. captured frame 1568x789 → src u_plane=309680
/// vs dest=308896, panic at yuv_utils.rs).
pub struct PersistentYuvBuffer {
    data: Vec<u8>,
    pub width: u32,
    pub height: u32,
    y_offset: usize,
    u_offset: usize,
    v_offset: usize,
    pub y_stride: u32,
    pub u_stride: u32,
    pub v_stride: u32,
    /// True once a full-frame conversion has populated `data`. Until
    /// then, `update()` must ignore the `dirty_rects` hint and run a
    /// full conversion anyway — partial-only updates against a
    /// freshly-allocated zero buffer leave large regions as Y=U=V=0,
    /// which decodes as a green wash on Limited-range BT.601 once the
    /// stream lands in the browser. This is exactly the "screen turns
    /// green after a few seconds" failure observed when the encoder is
    /// rebuilt on an ABR quality change (encoder rebuild → yuv_buffer
    /// reset to None → next capture gives a small dirty rect → only
    /// that rect is populated, the rest stays zero).
    initialized: bool,
}

impl PersistentYuvBuffer {
    pub fn new(width: u32, height: u32) -> Self {
        let y_size = (width as usize) * (height as usize);
        // div_ceil so chroma allocation matches the yuv crate's
        // YuvPlanarImageMut::alloc behaviour for odd dimensions.
        let chroma_w = (width as usize).div_ceil(2);
        let chroma_h = (height as usize).div_ceil(2);
        let uv_size = chroma_w * chroma_h;
        Self {
            data: vec![0u8; y_size + 2 * uv_size],
            width,
            height,
            y_offset: 0,
            u_offset: y_size,
            v_offset: y_size + uv_size,
            y_stride: width,
            u_stride: chroma_w as u32,
            v_stride: chroma_w as u32,
            initialized: false,
        }
    }

    pub fn y_plane(&self) -> &[u8] {
        &self.data[self.y_offset..self.u_offset]
    }

    pub fn u_plane(&self) -> &[u8] {
        &self.data[self.u_offset..self.v_offset]
    }

    pub fn v_plane(&self) -> &[u8] {
        &self.data[self.v_offset..]
    }

    /// Returns the entire buffer as a contiguous I420 slice (Y | U | V).
    pub fn as_i420_slice(&self) -> &[u8] {
        &self.data
    }

    /// Converts the full frame from BGRA to YUV420 and stores it.
    /// Marks the buffer as initialised so subsequent `update()` calls
    /// can honour the dirty-rect hint.
    pub fn update_full(&mut self, image_info: &dyn ImageInfo) -> Result<(), CaptureError> {
        let convert_timer = CONVERT_TO_YUV_HISTOGRAM.start_timer();
        let src_stride = image_info.get_stride();
        let mut temp =
            YuvPlanarImageMut::<u8>::alloc(self.width, self.height, YuvChromaSubsampling::Yuv420);
        match image_info.get_type() {
            ImageType::BGRA => bgra_to_yuv420(
                &mut temp,
                image_info.get_data(),
                src_stride,
                YuvRange::Limited,
                YuvStandardMatrix::Bt601,
                YuvConversionMode::Balanced,
            )?,
            ImageType::RGB => rgb_to_yuv420(
                &mut temp,
                image_info.get_data(),
                src_stride,
                YuvRange::Limited,
                YuvStandardMatrix::Bt601,
                YuvConversionMode::Balanced,
            )?,
        }
        self.data[self.y_offset..self.u_offset].copy_from_slice(temp.y_plane.borrow());
        self.data[self.u_offset..self.v_offset].copy_from_slice(temp.u_plane.borrow());
        self.data[self.v_offset..].copy_from_slice(temp.v_plane.borrow());
        self.initialized = true;
        convert_timer.stop_and_record();
        Ok(())
    }

    /// Converts only the dirty regions from BGRA to YUV420 and patches them into the buffer.
    pub fn update_partial(
        &mut self,
        image_info: &dyn ImageInfo,
        rects: &[DirtyRect],
    ) -> Result<(), CaptureError> {
        let src_stride = image_info.get_stride() as usize;
        let src_data = image_info.get_data();
        let y_stride = self.y_stride as usize;
        let u_stride = self.u_stride as usize;
        let v_stride = self.v_stride as usize;

        for rect in rects {
            if rect.width == 0 || rect.height == 0 {
                continue;
            }
            let rw = rect.width as usize;
            let rh = rect.height as usize;
            let rx = rect.x as usize;
            let ry = rect.y as usize;
            if rect
                .x
                .checked_add(rect.width)
                .is_none_or(|end| end > self.width)
                || rect
                    .y
                    .checked_add(rect.height)
                    .is_none_or(|end| end > self.height)
            {
                return Err(CaptureError::AnyhowError(anyhow::anyhow!(
                    "dirty rect ({}, {}, {}x{}) exceeds frame bounds ({}x{})",
                    rect.x,
                    rect.y,
                    rect.width,
                    rect.height,
                    self.width,
                    self.height
                )));
            }
            let mut temp = YuvPlanarImageMut::<u8>::alloc(
                rect.width,
                rect.height,
                YuvChromaSubsampling::Yuv420,
            );
            // Offset src to the top-left of the rect using the real pixel pitch
            // so 3-bpp RGB frames never read past the end of `src_data`.
            let bytes_per_pixel = match image_info.get_type() {
                ImageType::BGRA => 4usize,
                ImageType::RGB => 3usize,
            };
            let row_bytes = rw.checked_mul(bytes_per_pixel).ok_or_else(|| {
                CaptureError::AnyhowError(anyhow::anyhow!("dirty rect row size overflow"))
            })?;
            let src_start = ry
                .checked_mul(src_stride)
                .and_then(|row_off| {
                    rx.checked_mul(bytes_per_pixel)
                        .and_then(|col_off| row_off.checked_add(col_off))
                })
                .filter(|&off| off <= src_data.len())
                .ok_or_else(|| {
                    CaptureError::AnyhowError(anyhow::anyhow!(
                        "dirty rect ({}, {}) exceeds source buffer bounds",
                        rect.x,
                        rect.y
                    ))
                })?;
            let min_required = (rh - 1)
                .checked_mul(src_stride)
                .and_then(|off| off.checked_add(row_bytes))
                .and_then(|off| src_start.checked_add(off))
                .filter(|&end| end <= src_data.len());
            if min_required.is_none() {
                return Err(CaptureError::AnyhowError(anyhow::anyhow!(
                    "dirty rect ({}, {}, {}x{}) exceeds source buffer length",
                    rect.x,
                    rect.y,
                    rect.width,
                    rect.height
                )));
            }
            // yuv 0.8's Yuv420 loop iterates `rgba.chunks_exact(stride * 2)`, so
            // a bottom-right dirty rect whose last row lacks trailing stride
            // padding silently skips its final two rows when height is even.
            // Tightly pack the rect rows whenever the remaining slice is shorter
            // than `src_stride * rh`.
            let needs_pack = src_data.len() - src_start < src_stride.saturating_mul(rh);
            let packed = if needs_pack {
                let mut buf = vec![0u8; row_bytes * rh];
                for row in 0..rh {
                    let s = src_start + row * src_stride;
                    let d = row * row_bytes;
                    buf[d..d + row_bytes].copy_from_slice(&src_data[s..s + row_bytes]);
                }
                Some(buf)
            } else {
                None
            };
            let (conv_src, conv_stride): (&[u8], u32) = match packed.as_deref() {
                Some(buf) => (buf, row_bytes as u32),
                None => (&src_data[src_start..], src_stride as u32),
            };
            match image_info.get_type() {
                ImageType::BGRA => bgra_to_yuv420(
                    &mut temp,
                    conv_src,
                    conv_stride,
                    YuvRange::Limited,
                    YuvStandardMatrix::Bt601,
                    YuvConversionMode::Balanced,
                )?,
                ImageType::RGB => rgb_to_yuv420(
                    &mut temp,
                    conv_src,
                    conv_stride,
                    YuvRange::Limited,
                    YuvStandardMatrix::Bt601,
                    YuvConversionMode::Balanced,
                )?,
            }
            let ty = temp.y_plane.borrow();
            let tu = temp.u_plane.borrow();
            let tv = temp.v_plane.borrow();
            let temp_y_stride = temp.y_stride as usize;
            let temp_u_stride = temp.u_stride as usize;
            let temp_v_stride = temp.v_stride as usize;

            for row in 0..rh {
                let src_off = row * temp_y_stride;
                let dst_off = self.y_offset + (ry + row) * y_stride + rx;
                self.data[dst_off..dst_off + rw].copy_from_slice(&ty[src_off..src_off + rw]);
            }
            let chroma_w = rw / 2;
            for row in 0..(rh / 2) {
                let src_off = row * temp_u_stride;
                let dst_off = self.u_offset + (ry / 2 + row) * u_stride + rx / 2;
                self.data[dst_off..dst_off + chroma_w]
                    .copy_from_slice(&tu[src_off..src_off + chroma_w]);
            }
            for row in 0..(rh / 2) {
                let src_off = row * temp_v_stride;
                let dst_off = self.v_offset + (ry / 2 + row) * v_stride + rx / 2;
                self.data[dst_off..dst_off + chroma_w]
                    .copy_from_slice(&tv[src_off..src_off + chroma_w]);
            }
        }
        Ok(())
    }

    /// Updates the buffer based on dirty rect information from the image.
    /// - `get_dirty_rects() == None`       → full-frame update
    /// - `get_dirty_rects() == Some([])`   → no change, skip
    /// - `get_dirty_rects() == Some(rects)` → partial update
    ///
    /// **Exception**: until the buffer has been seeded with at least
    /// one full-frame conversion, every call upgrades to a full
    /// update regardless of `get_dirty_rects()`. Otherwise the
    /// untouched regions of the freshly-allocated zero buffer leak
    /// into the encoder as Y=U=V=0 and the decoded frame shows a
    /// green wash for everything outside the first dirty rect.
    ///
    /// When `enable_dirty_rect` is `false` the partial path is bypassed
    /// entirely: every call performs a full BGRA→YUV conversion. The
    /// dirty-rect hint from the backend is ignored. Use this as a
    /// kill-switch when partial updates surface rendering artefacts.
    pub fn update(
        &mut self,
        image_info: &dyn ImageInfo,
        enable_dirty_rect: bool,
    ) -> Result<(), CaptureError> {
        if !self.initialized || !enable_dirty_rect {
            return self.update_full(image_info);
        }
        match image_info.get_dirty_rects() {
            None => self.update_full(image_info),
            Some([]) => Ok(()),
            Some(rects) => self.update_partial(image_info, rects),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Minimal `ImageInfo` impl for unit tests — owns a BGRA buffer at the
    /// given dimensions, no dirty-rect info so `update_full` is exercised.
    struct StubBgraImage {
        width: u32,
        height: u32,
        data: Vec<u8>,
    }

    impl StubBgraImage {
        fn new(width: u32, height: u32) -> Self {
            Self {
                width,
                height,
                data: vec![0x80u8; (width as usize) * (height as usize) * 4],
            }
        }
    }

    impl ImageInfo for StubBgraImage {
        fn get_type(&self) -> ImageType {
            ImageType::BGRA
        }
        fn get_data(&self) -> &[u8] {
            &self.data
        }
        fn get_width(&self) -> u32 {
            self.width
        }
        fn get_height(&self) -> u32 {
            self.height
        }
    }

    /// `PersistentYuvBuffer::new(width, height)` must allocate chroma planes
    /// large enough to receive a `YuvPlanarImageMut::alloc` of the same
    /// dimensions, regardless of parity. Pre-fix the chroma allocation used
    /// `width / 2` (floor), which mismatched yuv-crate's `div_ceil(2)` and
    /// panicked from `copy_from_slice` whenever capture produced an odd-sided
    /// frame (observed live: 1568x789 from adaptive resolution).
    #[test]
    fn new_allocates_chroma_to_match_yuv_crate_alloc_for_odd_dimensions() {
        let buf = PersistentYuvBuffer::new(1568, 789);
        let temp = YuvPlanarImageMut::<u8>::alloc(1568, 789, YuvChromaSubsampling::Yuv420);
        assert_eq!(
            buf.v_offset - buf.u_offset,
            temp.u_plane.borrow().len(),
            "self.U slice must equal yuv-crate U plane length so update_full can copy_from_slice"
        );
        assert_eq!(
            buf.data.len() - buf.v_offset,
            temp.v_plane.borrow().len(),
            "self.V slice must equal yuv-crate V plane length"
        );
        assert_eq!(buf.u_stride, temp.u_stride);
        assert_eq!(buf.v_stride, temp.v_stride);
    }

    /// Regression: `update_full` panicked at the U-plane copy when the
    /// captured frame had odd width or height. Test exercises both axes
    /// odd (the worst case) by running the actual conversion path.
    #[test]
    fn update_full_does_not_panic_on_odd_dimensions() {
        for (w, h) in [(1568u32, 789u32), (101, 51), (3, 3), (1920, 1081)] {
            let img = StubBgraImage::new(w, h);
            let mut buf = PersistentYuvBuffer::new(w, h);
            buf.update_full(&img)
                .unwrap_or_else(|e| panic!("update_full({w}x{h}) returned error: {e:?}"));
        }
    }

    /// Even-dimension path is the common case and must keep its tight I420
    /// layout (Y=W*H, U=V=(W/2)*(H/2)) — change-detector for any future
    /// refactor that accidentally inflates the buffer.
    #[test]
    fn new_keeps_tight_layout_for_even_dimensions() {
        let buf = PersistentYuvBuffer::new(1920, 1080);
        assert_eq!(buf.y_stride, 1920);
        assert_eq!(buf.u_stride, 960);
        assert_eq!(buf.v_stride, 960);
        assert_eq!(buf.u_offset, 1920 * 1080);
        assert_eq!(buf.v_offset - buf.u_offset, 960 * 540);
        assert_eq!(buf.data.len(), 1920 * 1080 + 2 * 960 * 540);
    }

    /// `ImageInfo` stub that lets a test specify `get_dirty_rects()`
    /// — the regression that drives the green-screen bug only fires
    /// when the very first capture supplies dirty-rect metadata
    /// (DXGI's typical mode), so a `Some([rect])` stub is the
    /// simplest reproducer.
    struct StubBgraImageWithRects {
        width: u32,
        height: u32,
        data: Vec<u8>,
        rects: Vec<DirtyRect>,
    }

    impl StubBgraImageWithRects {
        fn solid(width: u32, height: u32, fill: u8, rects: Vec<DirtyRect>) -> Self {
            Self {
                width,
                height,
                data: vec![fill; (width as usize) * (height as usize) * 4],
                rects,
            }
        }
    }

    impl ImageInfo for StubBgraImageWithRects {
        fn get_type(&self) -> ImageType {
            ImageType::BGRA
        }
        fn get_data(&self) -> &[u8] {
            &self.data
        }
        fn get_width(&self) -> u32 {
            self.width
        }
        fn get_height(&self) -> u32 {
            self.height
        }
        fn get_dirty_rects(&self) -> Option<&[DirtyRect]> {
            Some(&self.rects)
        }
    }

    /// Regression for the "screen turns green after a few seconds"
    /// bug. Pre-fix: a freshly-allocated `PersistentYuvBuffer` is full
    /// of zeros (decodes as green under Limited-range BT.601), and
    /// the very first `update()` only patched the supplied dirty
    /// rect — so any region outside that rect stayed zero in the
    /// buffer fed to the encoder. Post-fix: the first `update()`
    /// must do a full conversion regardless of `get_dirty_rects()`,
    /// so untouched regions reflect real captured pixels (here a
    /// non-zero `0x80` BGRA fill, which converts to non-zero
    /// luma/chroma).
    #[test]
    fn first_update_with_dirty_rects_seeds_full_frame_not_just_rect() {
        let img = StubBgraImageWithRects::solid(
            64,
            64,
            0x80,
            vec![DirtyRect {
                x: 0,
                y: 0,
                width: 8,
                height: 8,
            }],
        );
        let mut buf = PersistentYuvBuffer::new(64, 64);
        buf.update(&img, true).unwrap();

        // Sample the Y plane at (50, 50) — well outside the dirty
        // rect (0..8, 0..8). Pre-fix this byte was 0; post-fix it
        // must equal whatever BGRA(0x80, 0x80, 0x80) converts to
        // under Limited BT.601 (a non-zero mid-grey luma).
        let y_outside_rect = buf.y_plane()[50 * (buf.y_stride as usize) + 50];
        assert!(
            y_outside_rect != 0,
            "Y plane outside dirty rect must be populated by the first update — \
             leaving it at zero produces the green-screen artifact in the encoder. \
             y_outside_rect={y_outside_rect}"
        );
    }

    /// After the buffer is initialised, the dirty-rect optimisation
    /// must still kick in — a `Some([])` hint should be a no-op
    /// (skip the conversion entirely), preserving whatever was
    /// converted on the prior frame. Without this guard the green-
    /// screen fix would regress capture performance back to
    /// full-frame conversion every tick.
    #[test]
    fn empty_dirty_rects_after_init_skips_conversion() {
        // Seed with a full conversion at fill=0x40.
        let seed = StubBgraImageWithRects::solid(8, 8, 0x40, vec![]);
        let mut buf = PersistentYuvBuffer::new(8, 8);
        buf.update(&seed, true).unwrap();
        let seeded_y0 = buf.y_plane()[0];

        // Now hand a different fill (0xC0) but with `Some([])` — the
        // updated path must skip and leave the prior Y plane intact.
        let no_change = StubBgraImageWithRects::solid(8, 8, 0xC0, vec![]);
        buf.update(&no_change, true).unwrap();
        assert_eq!(
            buf.y_plane()[0],
            seeded_y0,
            "Some([]) after init must skip — Y plane should still reflect the seed"
        );
    }

    /// After the buffer is initialised, partial updates must apply
    /// only to the listed rect. Confirms the post-init dirty-rect
    /// path was not damaged by the first-update upgrade.
    #[test]
    fn partial_dirty_rect_after_init_only_patches_rect() {
        // Seed with fill=0x40 full-frame.
        let seed = StubBgraImageWithRects::solid(16, 16, 0x40, vec![]);
        let mut buf = PersistentYuvBuffer::new(16, 16);
        buf.update(&seed, true).unwrap();

        // Partial update with fill=0xFF on a 4x4 top-left rect. The
        // outside-rect Y must remain at the seed's mid-grey value.
        let patch = StubBgraImageWithRects::solid(
            16,
            16,
            0xFF,
            vec![DirtyRect {
                x: 0,
                y: 0,
                width: 4,
                height: 4,
            }],
        );
        let prior_outside = buf.y_plane()[10 * 16 + 10];
        buf.update(&patch, true).unwrap();
        let after_outside = buf.y_plane()[10 * 16 + 10];
        let after_inside = buf.y_plane()[2 * 16 + 2];
        assert_eq!(
            after_outside, prior_outside,
            "outside-rect Y must be untouched by a partial update"
        );
        assert!(
            after_inside > prior_outside,
            "inside-rect Y must reflect the brighter patch (0xFF vs 0x40)"
        );
    }

    /// Kill-switch path: when `enable_dirty_rect` is false, an
    /// initialised buffer must ignore the dirty-rect hint and run a
    /// full conversion every call — even when the hint is `Some([])`
    /// (which normally skips). This is the user-facing escape hatch
    /// from partial-update rendering artefacts.
    #[test]
    fn disabled_dirty_rect_forces_full_update_even_when_hint_says_skip() {
        // Seed with fill=0x40 full-frame so the buffer is initialised.
        let seed = StubBgraImageWithRects::solid(8, 8, 0x40, vec![]);
        let mut buf = PersistentYuvBuffer::new(8, 8);
        buf.update(&seed, true).unwrap();
        let seeded_y0 = buf.y_plane()[0];

        // Hand a different fill (0xC0) with `Some([])` and switch the
        // dirty-rect optimisation off. The full-frame path must
        // overwrite the Y plane with the new fill's luma rather than
        // honour the "nothing changed" hint.
        let new_frame = StubBgraImageWithRects::solid(8, 8, 0xC0, vec![]);
        buf.update(&new_frame, false).unwrap();
        assert_ne!(
            buf.y_plane()[0],
            seeded_y0,
            "disabling dirty-rect must force a full conversion — Y plane should reflect the new fill"
        );
    }

    /// Disabling the dirty-rect optimisation must also ignore a
    /// non-empty rect hint and rebuild the entire frame, so partial
    /// updates can never leak stale pixels into untouched regions.
    #[test]
    fn disabled_dirty_rect_ignores_partial_rect_hint() {
        // Seed with fill=0x40 full-frame.
        let seed = StubBgraImageWithRects::solid(16, 16, 0x40, vec![]);
        let mut buf = PersistentYuvBuffer::new(16, 16);
        buf.update(&seed, true).unwrap();
        let prior_outside = buf.y_plane()[10 * 16 + 10];

        // Partial-rect hint covering only top-left 4x4, but supply a
        // brighter fill (0xFF) and switch dirty-rect off — the whole
        // buffer must be overwritten with the new fill.
        let patch = StubBgraImageWithRects::solid(
            16,
            16,
            0xFF,
            vec![DirtyRect {
                x: 0,
                y: 0,
                width: 4,
                height: 4,
            }],
        );
        buf.update(&patch, false).unwrap();
        let after_outside = buf.y_plane()[10 * 16 + 10];
        assert!(
            after_outside > prior_outside,
            "outside-rect Y must change when dirty-rect is disabled — full conversion expected"
        );
    }

    struct StubRgbImageWithRects {
        width: u32,
        height: u32,
        data: Vec<u8>,
        rects: Vec<DirtyRect>,
    }

    impl ImageInfo for StubRgbImageWithRects {
        fn get_data(&self) -> &[u8] {
            &self.data
        }
        fn get_width(&self) -> u32 {
            self.width
        }
        fn get_height(&self) -> u32 {
            self.height
        }
        fn get_type(&self) -> ImageType {
            ImageType::RGB
        }
        fn get_stride(&self) -> u32 {
            self.width * 3
        }
        fn get_dirty_rects(&self) -> Option<&[DirtyRect]> {
            Some(&self.rects)
        }
    }

    #[test]
    fn update_partial_rgb_3bpp_uses_3_byte_pitch_without_oob() {
        let seed = StubRgbImageWithRects {
            width: 8,
            height: 8,
            data: vec![0x20; 8 * 8 * 3],
            rects: vec![],
        };
        let mut buf = PersistentYuvBuffer::new(8, 8);
        buf.update(&seed, true).unwrap();
        let before = buf.y_plane()[7 * 8 + 7];

        let patch = StubRgbImageWithRects {
            width: 8,
            height: 8,
            data: vec![0xE0; 8 * 8 * 3],
            rects: vec![DirtyRect {
                x: 4,
                y: 4,
                width: 4,
                height: 4,
            }],
        };
        buf.update(&patch, true).unwrap();
        let after = buf.y_plane()[7 * 8 + 7];
        assert!(
            after > before,
            "expected patched RGB pixel luma to rise: before={before}, after={after}"
        );
    }
}
