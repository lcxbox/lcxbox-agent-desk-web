use desk_signal_facade::model::{
    desk_settings::DeskSettings,
    image_capture::{DisplayInfo, DisplayRect},
};
use desk_utils::error::DeskErrorCode;
use windows::Win32::{
    Foundation::HWND,
    Graphics::Gdi::{
        BI_RGB, BITMAP, BITMAPINFO, BITMAPINFOHEADER, BitBlt, CreateCompatibleBitmap,
        CreateCompatibleDC, DEVMODEW, DIB_RGB_COLORS, DISPLAY_DEVICE_ATTACHED_TO_DESKTOP,
        DISPLAY_DEVICE_STATE_FLAGS, DISPLAY_DEVICEW, DeleteDC, DeleteObject, ENUM_CURRENT_SETTINGS,
        EnumDisplayDevicesW, EnumDisplaySettingsW, GetDC, GetDIBits, GetObjectW, HBITMAP, HDC,
        RGBQUAD, ReleaseDC, SRCCOPY, SelectObject,
    },
    UI::WindowsAndMessaging::{
        CURSORINFO, DI_COMPAT, DI_NORMAL, DrawIconEx, GetCursorInfo, GetIconInfo, ICONINFO,
    },
};
use windows_core::PCWSTR;

use crate::{
    error::CaptureError,
    image_capture::windows::enum_display_resolutions,
    model::image_capture::CursorSyncData,
    model::image_capture::{
        CaptureRequest, CaptureResult, CursorCaptureMode, ImageCapture, ImageCaptureType,
        ImageInfo, ImageOutputEnumerator, ImageType,
    },
};

/// Identity key used to deduplicate `CursorSyncData` emissions.
/// Includes `screen_width` / `screen_height` so a mid-session
/// resolution change forces a fresh emission even when the cursor
/// shape is unchanged (otherwise the front-end's stale
/// `screen_width` makes the cursor sprite scale incorrectly after
/// the resize).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GdiCursorFingerprint {
    Hidden,
    Shape {
        id: u64,
        screen_width: u32,
        screen_height: u32,
    },
}

enum GdiDeviceContextType {
    Get(Option<HWND>),
    Create,
}

struct GdiDeviceContext {
    dc_type: GdiDeviceContextType,
    hdc: HDC,
}

impl GdiDeviceContext {
    fn get_hdc(hwnd: Option<HWND>) -> Self {
        let hdc = unsafe { GetDC(hwnd) };
        Self {
            dc_type: GdiDeviceContextType::Get(hwnd),
            hdc,
        }
    }

    fn create_compatible_hdc(hdc: Option<HDC>) -> Self {
        let new_hdc = unsafe { CreateCompatibleDC(hdc) };
        Self {
            dc_type: GdiDeviceContextType::Create,
            hdc: new_hdc,
        }
    }
}

impl Drop for GdiDeviceContext {
    fn drop(&mut self) {
        match self.dc_type {
            GdiDeviceContextType::Get(hwnd) => unsafe {
                ReleaseDC(hwnd, self.hdc);
            },
            GdiDeviceContextType::Create => unsafe {
                let result = DeleteDC(self.hdc);
                if !result.as_bool() {
                    log::error!("Failed to release DC when drop GdiDeviceContext");
                }
            },
        }
    }
}

struct GdiBitmap {
    hbitmap: HBITMAP,
}

impl Drop for GdiBitmap {
    fn drop(&mut self) {
        let result = unsafe { DeleteObject(self.hbitmap.into()) };
        if !result.as_bool() {
            log::error!("Failed to delete object when drop GdiBitmap");
        }
    }
}

pub struct GdiImageOutputEnumerator {}

/// One `EnumDisplayDevicesW` index.
pub enum GdiOutput {
    /// No device at this index: the enumeration is over.
    End,
    /// A device that is not a display on the desktop: not attached, or no
    /// current mode. A virtual display adapter whose monitor is unplugged
    /// between sessions, or a display detached by exclusive mode, looks
    /// like this; the displays after it must still be listed.
    Inactive,
    Display(DisplayInfo),
}

/// Walk the enumeration, skipping inactive entries, until it ends or
/// `visit` returns `Some`.
fn walk_outputs<T>(
    mut output_at: impl FnMut(u32) -> Result<GdiOutput, CaptureError>,
    mut visit: impl FnMut(DisplayInfo) -> Option<T>,
) -> Result<Option<T>, CaptureError> {
    let mut idevnum = 0u32;
    loop {
        match output_at(idevnum)? {
            GdiOutput::End => return Ok(None),
            GdiOutput::Inactive => {}
            GdiOutput::Display(info) => {
                if let Some(found) = visit(info) {
                    return Ok(Some(found));
                }
            }
        }
        idevnum += 1;
    }
}

impl Default for GdiImageOutputEnumerator {
    fn default() -> Self {
        Self::new()
    }
}

impl GdiImageOutputEnumerator {
    pub fn new() -> Self {
        GdiImageOutputEnumerator {}
    }

    /// Walk `EnumDisplayDevicesW` until the entry whose GDI
    /// `\\.\DISPLAYn` device_name matches `requested`. Returns
    /// `Ok(None)` when the enumeration is exhausted without a match;
    /// callers translate that into INVALID_PARAMS with the list of
    /// available names (see [`select_display_info_by_name`]
    /// in the `monitors` module — GDI cannot reuse it as-is because
    /// it walks devices lazily here to avoid the per-display
    /// `EnumDisplaySettingsW` cost when we only need one entry).
    pub fn get_output_by_name(requested: &str) -> Result<Option<DisplayInfo>, CaptureError> {
        walk_outputs(Self::output_at, |info| {
            (info.device_name == requested).then_some(info)
        })
    }

    /// The display at `idevnum`, or `None` when there is none or it is
    /// not active.
    pub fn get_output(idevnum: u32) -> Result<Option<DisplayInfo>, CaptureError> {
        Ok(match Self::output_at(idevnum)? {
            GdiOutput::Display(info) => Some(info),
            GdiOutput::End | GdiOutput::Inactive => None,
        })
    }

    pub fn output_at(idevnum: u32) -> Result<GdiOutput, CaptureError> {
        let mut display_device = DISPLAY_DEVICEW {
            cb: std::mem::size_of::<DISPLAY_DEVICEW>() as u32,
            DeviceName: [0u16; 32],
            DeviceString: [0u16; 128],
            StateFlags: DISPLAY_DEVICE_STATE_FLAGS(0),
            DeviceID: [0u16; 128],
            DeviceKey: [0u16; 128],
        };
        let null_str = PCWSTR::null();
        let result = unsafe { EnumDisplayDevicesW(null_str, idevnum, &mut display_device, 0) };
        if !result.as_bool() {
            log::debug!("End of enum display devices: idevnum: {}", idevnum);
            return Ok(GdiOutput::End);
        }

        let display_name = u16array_to_string(&display_device.DeviceString);
        let device_name = u16array_to_string(&display_device.DeviceName);
        let device_id = u16array_to_string(&display_device.DeviceID);
        let device_key = u16array_to_string(&display_device.DeviceKey);
        log::debug!(
            "idevnum: {}, display device: {}, device name: {}, device id: {}, device key: {}",
            idevnum,
            display_name,
            device_name,
            device_id,
            device_key
        );

        // Reuse the live-geometry helper instead of inlining
        // EnumDisplaySettingsW + rect math here; this is the same
        // syscall path that `GdiImageCapture::capture` uses every
        // frame to pick up resolution changes.
        if !display_device
            .StateFlags
            .contains(DISPLAY_DEVICE_ATTACHED_TO_DESKTOP)
        {
            log::debug!("Skipping display device {device_name}: not attached to the desktop");
            return Ok(GdiOutput::Inactive);
        }
        let rect = match refresh_device_rect(&device_name)? {
            Some(r) => r,
            None => {
                log::warn!("Failed to get current settings for device {}", device_name);
                return Ok(GdiOutput::Inactive);
            }
        };
        let resolutions = enum_display_resolutions(&device_name)?;
        Ok(GdiOutput::Display(DisplayInfo {
            device_name,
            display_device_name: Some(display_name),
            desktop_coordinates: rect,
            resolutions,
            attached_to_desktop: true,
            rotation: 0,
            current_capture_resolution: None,
        }))
    }
}

/// Re-read the live geometry for `device_name` via
/// `EnumDisplaySettingsW(ENUM_CURRENT_SETTINGS)`. Returns `Ok(None)`
/// when the device disappeared (hot-unplug race) or the syscall
/// otherwise refuses. Cost: one Win32 syscall, sub-millisecond. Safe
/// to call from `GdiImageCapture::capture` every tick to pick up a
/// mid-session resolution change — same per-frame pattern WGC uses
/// with `frame.ContentSize()`.
fn refresh_device_rect(device_name: &str) -> Result<Option<DisplayRect>, CaptureError> {
    let mut dev_mode = DEVMODEW {
        dmSize: std::mem::size_of::<DEVMODEW>() as u16,
        ..Default::default()
    };

    let device_name_utf16 = format!("{}\0", device_name)
        .encode_utf16()
        .collect::<Vec<u16>>();
    let result = unsafe {
        EnumDisplaySettingsW(
            PCWSTR::from_raw(device_name_utf16.as_ptr()),
            ENUM_CURRENT_SETTINGS,
            &mut dev_mode,
        )
    };
    if !result.as_bool() {
        return Ok(None);
    }
    let left = unsafe { dev_mode.Anonymous1.Anonymous2.dmPosition.x };
    let top = unsafe { dev_mode.Anonymous1.Anonymous2.dmPosition.y };
    Ok(Some(DisplayRect {
        left,
        top,
        right: left + dev_mode.dmPelsWidth as i32,
        bottom: top + dev_mode.dmPelsHeight as i32,
    }))
}

/// Log levels emitted by the device-missing latch. Returned by the
/// pure helpers so unit tests can assert on the state-machine
/// transition without going through `log::*` macros.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DeviceMissingLog {
    Warn,
    Debug,
}

/// Mark `device_missing_logged` and return the log level the caller
/// should emit. First miss → `Warn` + flip latch to true. Subsequent
/// misses → `Debug` (state unchanged). Pure on (&mut bool) so it can
/// be exercised without `log::*` side effects.
fn log_device_missing(state: &mut bool) -> DeviceMissingLog {
    if !*state {
        *state = true;
        DeviceMissingLog::Warn
    } else {
        DeviceMissingLog::Debug
    }
}

/// Inverse of `log_device_missing`: returns `Some(())` when the
/// caller should emit a single recovery INFO line (and clears the
/// latch), or `None` if no prior outage was recorded.
fn log_device_recovered(state: &mut bool) -> Option<()> {
    if *state {
        *state = false;
        Some(())
    } else {
        None
    }
}

impl ImageOutputEnumerator for GdiImageOutputEnumerator {
    fn get_output_list(&self) -> Result<Vec<DisplayInfo>, CaptureError> {
        let mut display_info_list = Vec::new();
        walk_outputs::<()>(GdiImageOutputEnumerator::output_at, |info| {
            display_info_list.push(info);
            None
        })?;
        Ok(display_info_list)
    }
}

pub struct GdiImageCapture {
    /// GDI device name (`\\.\DISPLAYn`) of the chosen monitor. Used
    /// for diagnostics and so the shared-capture registry can key on
    /// the realised device (not just whatever was in DeskSettings).
    pub device_name: String,
    pub display_info: DisplayInfo,
    last_cursor_fingerprint: Option<GdiCursorFingerprint>,
    /// Latched flag: true while the device is currently unenumerable
    /// (set by `log_device_missing`, cleared by
    /// `log_device_recovered`). The capture loop polls
    /// `EnumDisplaySettingsW` every frame to pick up mid-session
    /// resolution changes; without this latch, a long outage would
    /// emit one warn per frame at the OS refresh rate (60+ Hz). With
    /// the latch we WARN once on first miss, DEBUG between, INFO once
    /// on recovery.
    device_missing_logged: bool,
}

impl GdiImageCapture {
    pub fn new(settings: &DeskSettings) -> Result<Self, CaptureError> {
        log::debug!("Creating GDIImageCapture with settings: {:?}", settings);
        // When launched via CreateProcessAsUserW (ServiceDaemon → SessionWorker), Tokio
        // worker threads are not automatically attached to the interactive desktop.
        // Explicitly attach this thread to the input desktop so that GDI APIs
        // (EnumDisplayDevicesW, GetDC, etc.) can access display objects.
        #[cfg(target_os = "windows")]
        {
            use windows::Win32::System::StationsAndDesktops::{
                CloseDesktop, DESKTOP_ACCESS_FLAGS, DESKTOP_CONTROL_FLAGS, OpenInputDesktop,
                SetThreadDesktop,
            };
            crate::image_capture::capture_desktop::ensure_input_desktop_allowed()?;
            unsafe {
                if let Ok(hdesk) = OpenInputDesktop(
                    DESKTOP_CONTROL_FLAGS(0),
                    false,
                    DESKTOP_ACCESS_FLAGS(0x00FF),
                ) {
                    if SetThreadDesktop(hdesk).is_err() {
                        let _ = CloseDesktop(hdesk);
                    }
                }
            }
        }
        let requested = &settings.video_device_name;
        if requested.is_empty() {
            return CaptureError::custom_error(
                DeskErrorCode::INVALID_PARAMS,
                "video_device_name is empty: no display has been selected. \
                 Open the desktop dialog in the browser and pick a display \
                 before starting media.",
            );
        }
        let display_info = match GdiImageOutputEnumerator::get_output_by_name(requested)? {
            Some(info) => info,
            None => {
                let available = GdiImageOutputEnumerator::new()
                    .get_output_list()
                    .ok()
                    .map(|list| {
                        list.iter()
                            .map(|i| format!("{:?}", i.device_name))
                            .collect::<Vec<_>>()
                            .join(", ")
                    })
                    .unwrap_or_else(|| "(re-enum failed)".to_string());
                return CaptureError::custom_error(
                    DeskErrorCode::INVALID_PARAMS,
                    &format!(
                        "device_name {:?} not enumerated by GDI; enumerated: [{}]",
                        requested, available
                    ),
                );
            }
        };
        let device_name = display_info.device_name.clone();
        Ok(GdiImageCapture {
            device_name,
            display_info,
            last_cursor_fingerprint: None,
            device_missing_logged: false,
        })
    }

    fn capture_cursor_update(
        &self,
    ) -> Result<Option<(GdiCursorFingerprint, CursorSyncData)>, CaptureError> {
        let mut cursor_info = CURSORINFO {
            cbSize: std::mem::size_of::<CURSORINFO>() as u32,
            ..Default::default()
        };

        let cursor_valid = unsafe {
            GetCursorInfo(&mut cursor_info)?;
            !cursor_info.hCursor.is_invalid()
        };

        let is_visible = cursor_valid
            && (cursor_info.flags == windows::Win32::UI::WindowsAndMessaging::CURSOR_SHOWING);

        if !is_visible {
            return Ok(Some((
                GdiCursorFingerprint::Hidden,
                CursorSyncData {
                    visible: false,
                    ..Default::default()
                },
            )));
        }

        let shape_id = cursor_info.hCursor.0 as u64;
        let mut icon_info = ICONINFO::default();
        unsafe {
            GetIconInfo(cursor_info.hCursor.into(), &mut icon_info)?;
        }

        let screen_dc = GdiDeviceContext::get_hdc(None);
        let mut bmp = BITMAP::default();

        let is_color = !icon_info.hbmColor.is_invalid();
        let target_hbm = if is_color {
            icon_info.hbmColor
        } else {
            icon_info.hbmMask
        };

        unsafe {
            GetObjectW(
                target_hbm.into(),
                std::mem::size_of::<BITMAP>() as i32,
                Some(&mut bmp as *mut _ as _),
            )
        };

        let width = bmp.bmWidth as u32;
        let height = if is_color {
            bmp.bmHeight as u32
        } else {
            (bmp.bmHeight / 2) as u32
        };

        if width == 0 || height == 0 {
            if !icon_info.hbmMask.is_invalid() {
                unsafe {
                    let _ = DeleteObject(icon_info.hbmMask.into());
                }
            }
            if !icon_info.hbmColor.is_invalid() {
                unsafe {
                    let _ = DeleteObject(icon_info.hbmColor.into());
                }
            }
            return Ok(None);
        }

        let mut rgba_buffer = Vec::new();

        if is_color {
            let bi_bit_count = 32u16;
            let mut color_buffer: Vec<u8> = vec![0u8; (width * height * 4) as usize];
            let mut bi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: width as i32,
                    biHeight: -(height as i32),
                    biPlanes: 1,
                    biBitCount: bi_bit_count,
                    biCompression: BI_RGB.0,
                    biSizeImage: 0,
                    biXPelsPerMeter: 0,
                    biYPelsPerMeter: 0,
                    biClrUsed: 0,
                    biClrImportant: 0,
                },
                bmiColors: [RGBQUAD::default()],
            };

            unsafe {
                GetDIBits(
                    screen_dc.hdc,
                    icon_info.hbmColor,
                    0,
                    height,
                    Some(color_buffer.as_mut_ptr() as *mut _),
                    &mut bi,
                    DIB_RGB_COLORS,
                )
            };

            for chunk in color_buffer.as_chunks::<4>().0 {
                rgba_buffer.extend_from_slice(&[chunk[2], chunk[1], chunk[0], chunk[3]]);
            }
        } else {
            let mask_height = bmp.bmHeight as u32;
            let mask_buffer_size = width.div_ceil(32) * 4 * mask_height;
            let mut mask_buffer = vec![0u8; mask_buffer_size as usize];
            let mut mask_bi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: width as i32,
                    biHeight: -(mask_height as i32),
                    biPlanes: 1,
                    biBitCount: 1,
                    biCompression: BI_RGB.0,
                    biSizeImage: 0,
                    biXPelsPerMeter: 0,
                    biYPelsPerMeter: 0,
                    biClrUsed: 0,
                    biClrImportant: 0,
                },
                bmiColors: [RGBQUAD::default()],
            };

            unsafe {
                GetDIBits(
                    screen_dc.hdc,
                    icon_info.hbmMask,
                    0,
                    mask_height,
                    Some(mask_buffer.as_mut_ptr() as *mut _),
                    &mut mask_bi,
                    DIB_RGB_COLORS,
                )
            };

            let pitch = width.div_ceil(32) * 4;
            for y in 0..height {
                let and_row = y as usize * pitch as usize;
                let xor_row = (y + height) as usize * pitch as usize;
                for x in 0..width {
                    let byte_offset = (x / 8) as usize;
                    let bit_offset = x % 8;
                    let mask = 0x80 >> bit_offset;
                    let and_byte = mask_buffer.get(and_row + byte_offset).copied().unwrap_or(0);
                    let xor_byte = mask_buffer.get(xor_row + byte_offset).copied().unwrap_or(0);
                    let and_bit = (and_byte & mask) != 0;
                    let xor_bit = (xor_byte & mask) != 0;
                    let (r, g, b, a) = match (and_bit, xor_bit) {
                        (true, false) => (0, 0, 0, 0),
                        (false, false) => (0, 0, 0, 255),
                        (false, true) => (255, 255, 255, 255),
                        (true, true) => (0, 0, 0, 255),
                    };
                    rgba_buffer.extend_from_slice(&[r, g, b, a]);
                }
            }
        }

        if !icon_info.hbmMask.is_invalid() {
            let result = unsafe { DeleteObject(icon_info.hbmMask.into()) };
            if !result.as_bool() {
                log::error!("Failed to delete cursor mask bitmap");
            }
        }
        if !icon_info.hbmColor.is_invalid() {
            let result = unsafe { DeleteObject(icon_info.hbmColor.into()) };
            if !result.as_bool() {
                log::error!("Failed to delete cursor color bitmap");
            }
        }

        use image::{ImageBuffer, Rgba};
        use std::io::Cursor;
        let img = ImageBuffer::<Rgba<u8>, _>::from_raw(width, height, rgba_buffer)
            .unwrap_or_else(|| ImageBuffer::new(width, height));
        let mut png_data = Cursor::new(Vec::new());
        img.write_to(&mut png_data, image::ImageFormat::Png)
            .map_err(|e| {
                CaptureError::custom_error::<()>(DeskErrorCode::SYSTEM_ERROR, &e.to_string())
                    .unwrap_err()
            })?;
        use base64::Engine;
        let base64_png = base64::engine::general_purpose::STANDARD.encode(png_data.into_inner());

        let screen_width = self.display_info.desktop_coordinates.width() as u32;
        let screen_height = self.display_info.desktop_coordinates.height() as u32;

        Ok(Some((
            GdiCursorFingerprint::Shape {
                id: shape_id,
                screen_width,
                screen_height,
            },
            CursorSyncData {
                base64_png,
                hotspot_x: icon_info.xHotspot as i32,
                hotspot_y: icon_info.yHotspot as i32,
                visible: true,
                shape_id,
                screen_width,
                screen_height,
                embedded: false,
            },
        )))
    }

    /// Reset the cursor fingerprint cache so the next capture pass
    /// re-emits a full `CursorSyncData`. Defensive backstop on the
    /// geometry-change path (`refresh_device_rect` returns a new
    /// `DisplayRect`); the size-aware fingerprint already covers
    /// the common case but resetting here keeps every rebuild
    /// branch symmetric.
    pub fn reset_cursor_cache(&mut self) {
        self.last_cursor_fingerprint = None;
    }
}

pub struct GDIImageInfo {
    pub bitmap_buffer: Vec<u8>,
    pub width: u32,
    pub height: u32,
}

impl ImageInfo for GDIImageInfo {
    fn get_type(&self) -> ImageType {
        ImageType::BGRA
    }

    fn get_data(&self) -> &[u8] {
        self.bitmap_buffer.as_slice()
    }

    fn get_width(&self) -> u32 {
        self.width
    }

    fn get_height(&self) -> u32 {
        self.height
    }
}

impl ImageCapture for GdiImageCapture {
    fn capture(&mut self, request: CaptureRequest) -> Result<CaptureResult, CaptureError> {
        let draw_mouse = matches!(request.cursor_mode, CursorCaptureMode::RenderInFrame);

        // Pick up mid-session resolution changes (and monitor
        // rearrangement) — analogous to WGC's per-frame
        // `frame.ContentSize()` check. Without this, a system display
        // settings change would leave `display_info.desktop_coordinates`
        // stuck at the value captured by `new()`, the BitBlt below would
        // copy the old rect, and downstream encoders / browsers would
        // see a stretched / cropped frame proportional to the
        // old-vs-new resolution ratio.
        match refresh_device_rect(&self.device_name)? {
            Some(rect) => {
                if let Some(()) = log_device_recovered(&mut self.device_missing_logged) {
                    log::info!(
                        "[GDI] device {} re-enumerated; resuming capture",
                        self.device_name
                    );
                }
                if rect != self.display_info.desktop_coordinates {
                    log::info!(
                        "[GDI] geometry change detected for {}: {:?} -> {:?}",
                        self.device_name,
                        self.display_info.desktop_coordinates,
                        rect
                    );
                    self.display_info.desktop_coordinates = rect;
                    // Defensive reset: the size-aware fingerprint
                    // already forces a fresh emission on the next
                    // tick (Shape{..,new_w,new_h} != Shape{..,old_w,old_h}),
                    // but resetting here keeps the geometry-change
                    // path symmetric with DXGI's ACCESS_LOST /
                    // Rebuild branches.
                    self.reset_cursor_cache();
                }
            }
            None => {
                // The device is currently unenumerable. GDI capture
                // always returns content_changed=true, so we cannot
                // quietly fall through with the stale rect — return
                // ACTION_NEED_RETRY and let `shared_capture`'s 16 ms
                // back-off bridge the gap until the device
                // re-enumerates or the session tears down.
                match log_device_missing(&mut self.device_missing_logged) {
                    DeviceMissingLog::Warn => log::warn!(
                        "[GDI] device {} not enumerable; capture will retry",
                        self.device_name
                    ),
                    DeviceMissingLog::Debug => {
                        log::debug!("[GDI] device {} still missing", self.device_name)
                    }
                }
                return CaptureError::custom_error(
                    DeskErrorCode::ACTION_NEED_RETRY,
                    &format!("[GDI] device {} disappeared mid-session", self.device_name),
                );
            }
        }

        let display_info = &self.display_info;
        let width = display_info.desktop_coordinates.width();
        let height = display_info.desktop_coordinates.height();
        let left = display_info.desktop_coordinates.left;
        let top = display_info.desktop_coordinates.top;

        let screen_dc = GdiDeviceContext::get_hdc(None);

        let mem_dc = GdiDeviceContext::create_compatible_hdc(Some(screen_dc.hdc));
        // Create a compatible bitmap from the Window DC.
        let mem_hbm = unsafe { CreateCompatibleBitmap(screen_dc.hdc, width, height) };
        let mem_hbm = GdiBitmap { hbitmap: mem_hbm };
        // Select the compatible bitmap into the compatible memory DC and
        // restore the previous object before `mem_hbm` drops so `DeleteObject`
        // actually frees the HBITMAP.
        struct SelectedObjectGuard {
            hdc: HDC,
            previous: windows::Win32::Graphics::Gdi::HGDIOBJ,
        }
        impl Drop for SelectedObjectGuard {
            fn drop(&mut self) {
                unsafe {
                    SelectObject(self.hdc, self.previous);
                }
            }
        }
        let _selected_bitmap = SelectedObjectGuard {
            hdc: mem_dc.hdc,
            previous: unsafe { SelectObject(mem_dc.hdc, mem_hbm.hbitmap.into()) },
        };
        unsafe {
            BitBlt(
                mem_dc.hdc,
                0,
                0,
                width,
                height,
                Some(screen_dc.hdc),
                left,
                top,
                SRCCOPY,
            )?;
        }
        if draw_mouse {
            /*
             In the code for obtaining the cursor image, the coordinates returned by GetCursorPos are the midpoint of the cursor.
            The DrawIconEx function requires the top-left coordinate of the cursor. Therefore, GetIconInfo should be called to convert the coordinate point.
            */
            let mut cursor_info = CURSORINFO {
                cbSize: std::mem::size_of::<CURSORINFO>() as u32,
                ..Default::default()
            };

            let cursor_valid = unsafe {
                GetCursorInfo(&mut cursor_info)?;
                !cursor_info.hCursor.is_invalid()
            };

            if cursor_valid {
                let mut icon_info = ICONINFO::default();
                unsafe {
                    GetIconInfo(cursor_info.hCursor.into(), &mut icon_info)?;
                }
                let mut cursor_pos = cursor_info.ptScreenPos;
                cursor_pos.x -= icon_info.xHotspot as i32;
                cursor_pos.y -= icon_info.yHotspot as i32;
                if !icon_info.hbmMask.is_invalid() {
                    let result = unsafe { DeleteObject(icon_info.hbmMask.into()) };
                    if !result.as_bool() {
                        log::error!("Failed to delete cursor mask bitmap");
                    }
                }
                if !icon_info.hbmColor.is_invalid() {
                    let result = unsafe { DeleteObject(icon_info.hbmColor.into()) };
                    if !result.as_bool() {
                        log::error!("Failed to delete cursor color bitmap");
                    }
                }
                unsafe {
                    DrawIconEx(
                        mem_dc.hdc,
                        cursor_pos.x - left,
                        cursor_pos.y - top,
                        cursor_info.hCursor.into(),
                        0,
                        0,
                        0,
                        None,
                        DI_NORMAL | DI_COMPAT,
                    )?;
                }
            }
        }

        // Get the BITMAP from the HBITMAP.
        let mut mem_bmp = BITMAP::default();
        unsafe {
            GetObjectW(
                mem_hbm.hbitmap.into(),
                std::mem::size_of::<BITMAP>() as i32,
                Some(&mut mem_bmp as *mut _ as _),
            )
        };
        let bi_bit_count = 32u16;
        let bmp_size = ((width * bi_bit_count as i32 + 31) / 32) * 4 * height;
        let mut bitmap_buffer: Vec<u8> = vec![0u8; bmp_size as usize];

        let mut bi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width,
                biHeight: -height,
                biPlanes: 1,
                biBitCount: bi_bit_count,
                biCompression: BI_RGB.0,
                biSizeImage: 0,
                biXPelsPerMeter: 0,
                biYPelsPerMeter: 0,
                biClrUsed: 0,
                biClrImportant: 0,
            },
            bmiColors: [RGBQUAD::default()],
        };

        // Gets the "bits" from the bitmap, and copies them into a buffer
        // that's pointed to by lpbitmap.
        unsafe {
            GetDIBits(
                mem_dc.hdc,
                mem_hbm.hbitmap,
                0,
                height as u32,
                Some(bitmap_buffer.as_mut_ptr() as *mut _),
                &mut bi,
                DIB_RGB_COLORS,
            )
        };
        let mut cursor_update = None;
        if matches!(request.cursor_mode, CursorCaptureMode::SyncNative) {
            match self.capture_cursor_update() {
                Ok(Some((fingerprint, data))) => {
                    if self.last_cursor_fingerprint != Some(fingerprint) {
                        self.last_cursor_fingerprint = Some(fingerprint);
                        cursor_update = Some(data);
                    }
                }
                Ok(None) => {}
                Err(err) => {
                    log::warn!("Failed to capture cursor update in GDI backend: {}", err);
                }
            }
        } else {
            self.last_cursor_fingerprint = None;
        }

        Ok(CaptureResult {
            image: Box::new(GDIImageInfo {
                bitmap_buffer,
                width: width as u32,
                height: height as u32,
            }),
            cursor_update,
            content_changed: true,
            dirty_rects: None,
        })
    }

    fn supports_cursor_sync(&self) -> bool {
        true
    }

    fn get_capture_type(&self) -> ImageCaptureType {
        ImageCaptureType::GDI
    }

    fn get_current_output(&self) -> Result<DisplayInfo, CaptureError> {
        Ok(self.display_info.clone())
    }
}

fn u16array_to_string(u16array: &[u16]) -> String {
    let null_char_index = u16array
        .iter()
        .position(|&item| item == 0u16)
        .unwrap_or(u16array.len());
    String::from_utf16_lossy(&u16array[..null_char_index])
}

#[cfg(test)]
mod tests {
    use std::{path::PathBuf, sync::Once};

    use crate::model::image_capture::{CaptureRequest, CursorCaptureMode};
    use desk_utils::logs::init_logs;
    use log::LevelFilter;
    use yuv::bgra_to_rgba;

    use super::*;
    static INIT: Once = Once::new();

    fn listed(name: &str) -> GdiOutput {
        GdiOutput::Display(DisplayInfo {
            device_name: name.to_string(),
            display_device_name: None,
            desktop_coordinates: DisplayRect {
                left: 0,
                top: 0,
                right: 1280,
                bottom: 800,
            },
            resolutions: Vec::new(),
            attached_to_desktop: true,
            rotation: 0,
            current_capture_resolution: None,
        })
    }

    /// A virtual display adapter whose monitor is unplugged between
    /// sessions (or a display detached by exclusive mode) is listed but
    /// inactive; the walk used to stop there and hide every later display.
    fn enumeration(index: u32) -> Result<GdiOutput, CaptureError> {
        Ok(match index {
            0 => listed(r"\\.\DISPLAY1"),
            1 => GdiOutput::Inactive,
            2 => listed(r"\\.\DISPLAY2"),
            _ => GdiOutput::End,
        })
    }

    #[test]
    fn the_walk_skips_inactive_devices_instead_of_stopping() {
        let mut names = Vec::new();
        walk_outputs::<()>(enumeration, |info| {
            names.push(info.device_name);
            None
        })
        .unwrap();
        assert_eq!(names, [r"\\.\DISPLAY1", r"\\.\DISPLAY2"]);

        let found = walk_outputs(enumeration, |info| {
            (info.device_name == r"\\.\DISPLAY2").then_some(info.device_name)
        })
        .unwrap();
        assert_eq!(found.as_deref(), Some(r"\\.\DISPLAY2"));
        let missing = walk_outputs(enumeration, |info| {
            (info.device_name == r"\\.\DISPLAY9").then_some(())
        })
        .unwrap();
        assert!(missing.is_none());
    }

    fn initialize() {
        INIT.call_once(|| {
            // initialization code here
            let _ = init_logs(LevelFilter::Debug);
        });
    }

    /// Two `Shape` fingerprints with the same `id` but different
    /// `screen_width` are not equal. A mid-session resolution
    /// change (see `refresh_device_rect` in `capture()`) therefore
    /// emits a fresh `CursorSyncData` even when the cursor shape
    /// has not changed.
    #[test]
    fn gdi_fingerprint_differs_on_screen_width_change() {
        let a = GdiCursorFingerprint::Shape {
            id: 0xdead,
            screen_width: 1920,
            screen_height: 1080,
        };
        let b = GdiCursorFingerprint::Shape {
            id: 0xdead,
            screen_width: 2560,
            screen_height: 1080,
        };
        assert_ne!(a, b);
    }

    #[test]
    fn gdi_fingerprint_differs_on_screen_height_change() {
        let a = GdiCursorFingerprint::Shape {
            id: 0xdead,
            screen_width: 1920,
            screen_height: 1080,
        };
        let b = GdiCursorFingerprint::Shape {
            id: 0xdead,
            screen_width: 1920,
            screen_height: 1440,
        };
        assert_ne!(a, b);
    }

    #[test]
    fn gdi_fingerprint_equal_when_all_fields_match() {
        let a = GdiCursorFingerprint::Shape {
            id: 0xdead,
            screen_width: 1920,
            screen_height: 1080,
        };
        let b = GdiCursorFingerprint::Shape {
            id: 0xdead,
            screen_width: 1920,
            screen_height: 1080,
        };
        assert_eq!(a, b);
    }
    // Disabled in automated runs: this test needs an interactive GUI
    // desktop (BitBlt against a real device context). CI / headless
    // service-mode runs don't have one — same rationale as the DXGI
    // `test_screen` ignore. Run manually with
    // `cargo test -p desk-capture-engine --lib gdi_capture::tests::test_capture_image -- --ignored`.
    #[ignore]
    #[test]
    fn test_capture_image() -> Result<(), CaptureError> {
        initialize();
        let display_info = GdiImageOutputEnumerator::get_output(0)?.unwrap();
        let device_name = display_info.device_name.clone();
        let mut image_capture = GdiImageCapture {
            device_name,
            display_info,
            last_cursor_fingerprint: None,
            device_missing_logged: false,
        };
        let capture_result = image_capture.capture(CaptureRequest {
            cursor_mode: CursorCaptureMode::RenderInFrame,
        })?;
        let image_info = capture_result.image;

        let tmp_dir = PathBuf::from("sample");
        if !tmp_dir.exists() {
            std::fs::create_dir_all(&tmp_dir).unwrap();
        }
        let bmp_path = tmp_dir.join("screenshot_gdi.bmp");

        let src_stride = image_info.get_width() * 4;
        let dst_stride = image_info.get_width() * 4;
        let mut rgb_data = vec![0u8; image_info.get_data().len()];
        let rgb_data_array = rgb_data.as_mut_slice();
        // convert bgra to rgba
        bgra_to_rgba(
            image_info.get_data(),
            src_stride,
            rgb_data_array,
            dst_stride,
            image_info.get_width(),
            image_info.get_height(),
        )?;
        image::save_buffer(
            bmp_path,
            rgb_data_array,
            image_info.get_width(),
            image_info.get_height(),
            image::ExtendedColorType::Rgba8,
        )
        .unwrap();

        let output_list = GdiImageOutputEnumerator::new().get_output_list()?;
        log::info!("output_list={:?}", output_list);
        Ok(())
    }

    /// `EnumDisplaySettingsW` returns FALSE for a device name that
    /// matches no GDI display. The helper must surface this as
    /// `Ok(None)` (the "device disappeared" signal) and must not
    /// panic. Safe to run headless.
    #[test]
    fn refresh_device_rect_unknown_device_returns_none() {
        let result = refresh_device_rect(r"\\.\DISPLAY_NONEXISTENT_99")
            .expect("refresh_device_rect should not error on unknown device");
        assert!(result.is_none());
    }

    /// First miss flips the latch and asks the caller to WARN; the
    /// second miss observes the latch already set and downgrades to
    /// DEBUG. The latch survives across calls.
    #[test]
    fn device_missing_log_latch_warn_then_debug() {
        let mut state = false;
        assert_eq!(log_device_missing(&mut state), DeviceMissingLog::Warn);
        assert!(state, "first miss must set the latch");
        assert_eq!(log_device_missing(&mut state), DeviceMissingLog::Debug);
        assert!(state, "second miss must keep the latch set");
    }

    /// Recovery is only signalled if a prior outage was recorded.
    /// `None` return value (no prior outage) means the caller should
    /// not emit anything.
    #[test]
    fn device_recovery_log_latch_info_when_was_missing() {
        // Prior outage → recovery emits the signal and clears the latch.
        let mut state = true;
        assert!(log_device_recovered(&mut state).is_some());
        assert!(!state, "recovery must clear the latch");

        // Steady-state (no outage) → no signal.
        let mut clean = false;
        assert!(log_device_recovered(&mut clean).is_none());
        assert!(!clean, "no-op call must not flip the latch");
    }
}
