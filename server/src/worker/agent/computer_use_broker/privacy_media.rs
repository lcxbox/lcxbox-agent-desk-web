//! Isolated privacy blackout, H5 observation evidence rejection, budgeted JPEG
//! output, and non-sensitive post-action observation helpers.

use desk_agent_protocol::{AgentError, AgentErrorKind};
use image::{ImageBuffer, Rgba, codecs::jpeg::JpegEncoder, imageops::FilterType};

/// Pixel rectangle in raw capture coordinates to redact from an isolated copy.
#[cfg_attr(not(test), allow(dead_code))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SensitiveRect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

/// Result of enumerating all visible top-level windows for sensitive content.
#[cfg_attr(not(test), allow(dead_code))]
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum SensitiveScanOutcome {
    /// Complete scan found no sensitive windows.
    Clean,
    /// Complete scan found one or more sensitive windows to redact.
    Sensitive(Vec<SensitiveRect>),
    /// Visible windows could not be reliably enumerated (e.g. GNOME Wayland).
    /// Callers must fail closed: deny capture or fully black out the isolated copy.
    EnumerationUnavailable,
}

/// Output of direct budgeted JPEG encoding with raw vs scaled geometry kept
/// strictly separate so input coordinates never confuse the two spaces.
#[cfg_attr(not(test), allow(dead_code))]
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct BudgetedJpegOutput {
    pub jpeg_bytes: Vec<u8>,
    pub raw_width: u32,
    pub raw_height: u32,
    pub scaled_width: u32,
    pub scaled_height: u32,
    pub quality: u8,
}

/// Non-sensitive post-action observation summary returned by default.
/// Screenshots and UI reads require independent observation authorization and a
/// fresh post-action frame.
#[cfg_attr(not(test), allow(dead_code))]
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PostActionObservation {
    pub changed: bool,
    pub verified: bool,
    pub summary: String,
    pub reference_ids: Vec<String>,
    pub change_hints: Vec<String>,
    pub includes_screenshot: bool,
    pub includes_ui_read: bool,
}

/// Reject client-submitted observation identifiers or remote-JPEG tokens from
/// acting as device-issued `RawInput` evidence (H5).
#[must_use]
pub(crate) fn is_client_or_remote_jpeg_evidence(observation_id: &str) -> bool {
    let trimmed = observation_id.trim();
    if trimmed.is_empty() {
        return true;
    }
    let lower = trimmed.to_ascii_lowercase();
    lower.starts_with("client:")
        || lower.starts_with("remote:")
        || lower.starts_with("jpeg:")
        || lower.starts_with("data:image/")
        || lower.starts_with("http://")
        || lower.starts_with("https://")
        || lower.ends_with(".jpg")
        || lower.ends_with(".jpeg")
}

/// Produce an isolated BGRA copy with every sensitive window blacked out.
///
/// The input `raw_bgra` slice (owned by the encoder's shared frame) is NEVER
/// mutated. When `scan` is [`SensitiveScanOutcome::EnumerationUnavailable`],
/// this returns `PermissionDenied` when `deny_on_unavailable` is true, or an
/// isolated fully-black frame otherwise.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn blackout_sensitive_rects_isolated(
    raw_bgra: &[u8],
    width: u32,
    height: u32,
    stride: u32,
    scan: &SensitiveScanOutcome,
    deny_on_unavailable: bool,
) -> Result<Vec<u8>, AgentError> {
    let min_row_bytes = width.saturating_mul(4) as usize;
    let stride_usize = stride as usize;
    let expected = stride_usize.saturating_mul(height as usize);
    if width == 0 || height == 0 || stride_usize < min_row_bytes || raw_bgra.len() < expected {
        return Err(error(
            AgentErrorKind::InvalidInput,
            "invalid frame buffer dimensions for isolated privacy redaction",
            false,
        ));
    }

    match scan {
        SensitiveScanOutcome::Clean => Ok(raw_bgra[..expected].to_vec()),
        SensitiveScanOutcome::EnumerationUnavailable => {
            if deny_on_unavailable {
                Err(error(
                    AgentErrorKind::PermissionDenied,
                    "visible windows cannot be reliably enumerated; active screenshot denied",
                    false,
                ))
            } else {
                // Opaque black RGBA/BGRA buffer in an isolated allocation.
                let mut out = vec![0u8; expected];
                for y in 0..height as usize {
                    let row_start = y * stride_usize;
                    for x in 0..width as usize {
                        out[row_start + x * 4 + 3] = 255;
                    }
                }
                Ok(out)
            }
        }
        SensitiveScanOutcome::Sensitive(rects) => {
            let mut out = raw_bgra[..expected].to_vec();
            for rect in rects {
                let x0 = rect.x.min(width) as usize;
                let y0 = rect.y.min(height) as usize;
                let x1 = rect.x.saturating_add(rect.width).min(width) as usize;
                let y1 = rect.y.saturating_add(rect.height).min(height) as usize;
                for y in y0..y1 {
                    let row_start = y * stride_usize;
                    for x in x0..x1 {
                        let px = row_start + x * 4;
                        out[px] = 0;
                        out[px + 1] = 0;
                        out[px + 2] = 0;
                        out[px + 3] = 255;
                    }
                }
            }
            Ok(out)
        }
    }
}

/// Encode BGRA pixels directly into a size-budgeted JPEG while preserving raw
/// capture dimensions separately from scaled output dimensions.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn encode_budgeted_jpeg_preserving_geometry(
    bgra: &[u8],
    raw_width: u32,
    raw_height: u32,
    stride: u32,
    max_dimension: u32,
    max_bytes: usize,
) -> Result<BudgetedJpegOutput, AgentError> {
    if raw_width == 0 || raw_height == 0 || max_dimension == 0 || max_bytes == 0 {
        return Err(error(
            AgentErrorKind::InvalidInput,
            "JPEG encoding dimensions and byte budget must be positive",
            false,
        ));
    }
    let stride_usize = stride as usize;
    let min_row_bytes = raw_width.saturating_mul(4) as usize;
    if stride_usize < min_row_bytes || bgra.len() < stride_usize.saturating_mul(raw_height as usize)
    {
        return Err(error(
            AgentErrorKind::InvalidInput,
            "BGRA buffer smaller than declared geometry",
            false,
        ));
    }

    let mut rgba = Vec::with_capacity((raw_width as usize) * (raw_height as usize) * 4);
    for y in 0..raw_height as usize {
        let row = &bgra[y * stride_usize..y * stride_usize + min_row_bytes];
        for px in row.as_chunks::<4>().0 {
            rgba.extend_from_slice(&[px[2], px[1], px[0], 255]);
        }
    }
    let img = ImageBuffer::<Rgba<u8>, Vec<u8>>::from_raw(raw_width, raw_height, rgba).ok_or_else(
        || {
            error(
                AgentErrorKind::Internal,
                "failed to construct image buffer",
                false,
            )
        },
    )?;

    let longest = raw_width.max(raw_height);
    let (mut scaled_w, mut scaled_h) = if longest > max_dimension {
        let scale = f64::from(max_dimension) / f64::from(longest);
        (
            ((f64::from(raw_width) * scale).round() as u32).max(1),
            ((f64::from(raw_height) * scale).round() as u32).max(1),
        )
    } else {
        (raw_width, raw_height)
    };

    let mut working = if (scaled_w, scaled_h) == (raw_width, raw_height) {
        image::DynamicImage::ImageRgba8(img).to_rgb8()
    } else {
        image::DynamicImage::ImageRgba8(img)
            .resize_exact(scaled_w, scaled_h, FilterType::Triangle)
            .to_rgb8()
    };

    for _ in 0..4 {
        for quality in [80u8, 65, 50, 35] {
            let mut buf = Vec::new();
            let mut encoder = JpegEncoder::new_with_quality(&mut buf, quality);
            encoder.encode_image(&working).map_err(|e| {
                error(
                    AgentErrorKind::Internal,
                    &format!("JPEG encode failed: {e}"),
                    false,
                )
            })?;
            if buf.len() <= max_bytes {
                return Ok(BudgetedJpegOutput {
                    jpeg_bytes: buf,
                    raw_width,
                    raw_height,
                    scaled_width: scaled_w,
                    scaled_height: scaled_h,
                    quality,
                });
            }
        }
        if scaled_w <= 64 || scaled_h <= 64 {
            break;
        }
        scaled_w = (scaled_w / 2).max(1);
        scaled_h = (scaled_h / 2).max(1);
        working = image::DynamicImage::ImageRgb8(working)
            .resize_exact(scaled_w, scaled_h, FilterType::Triangle)
            .to_rgb8();
    }

    Err(error(
        AgentErrorKind::HostAtCapacity,
        "encoded JPEG could not fit within the requested byte budget",
        false,
    ))
}

/// Visual-read gating flags passed to [`build_post_action_observation`].
#[cfg_attr(not(test), allow(dead_code))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PostActionVisualGate {
    pub observation_authorized: bool,
    pub has_fresh_post_action_frame: bool,
    pub requested_screenshot: bool,
    pub requested_ui_read: bool,
}

/// Logical screen-space rectangle used for projecting UIA / AT-SPI / AX bounds.
#[cfg_attr(not(test), allow(dead_code))]
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct LogicalRect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

/// Build a post-action observation containing only non-sensitive execution
/// facts, references, and change hints unless independent observation auth AND
/// a fresh post-action frame are both present.
#[cfg_attr(not(test), allow(dead_code))]
#[must_use]
pub(crate) fn build_post_action_observation(
    changed: bool,
    verified: bool,
    summary: String,
    reference_ids: Vec<String>,
    change_hints: Vec<String>,
    gate: PostActionVisualGate,
) -> PostActionObservation {
    let allow_visual = gate.observation_authorized && gate.has_fresh_post_action_frame;
    PostActionObservation {
        changed,
        verified,
        summary,
        reference_ids,
        change_hints,
        includes_screenshot: allow_visual && gate.requested_screenshot,
        includes_ui_read: allow_visual && gate.requested_ui_read,
    }
}

/// Project a screen-space element rectangle (from UIA, AT-SPI, or AX) into
/// original window screenshot pixel coordinates.
#[cfg_attr(not(test), allow(dead_code))]
#[must_use]
pub(crate) fn project_rect_to_window_pixels(
    window_rect: LogicalRect,
    screenshot_pixel_width: u32,
    screenshot_pixel_height: u32,
    elem_rect: LogicalRect,
) -> Option<desk_agent_protocol::computer_use::UiNodeBounds> {
    if ![
        window_rect.x,
        window_rect.y,
        window_rect.width,
        window_rect.height,
        elem_rect.x,
        elem_rect.y,
        elem_rect.width,
        elem_rect.height,
    ]
    .iter()
    .all(|v| v.is_finite())
        || window_rect.width <= 0.0
        || window_rect.height <= 0.0
        || screenshot_pixel_width == 0
        || screenshot_pixel_height == 0
        || elem_rect.width <= 0.0
        || elem_rect.height <= 0.0
    {
        return None;
    }
    let scale_x = f64::from(screenshot_pixel_width) / window_rect.width;
    let scale_y = f64::from(screenshot_pixel_height) / window_rect.height;
    let max_x = f64::from(screenshot_pixel_width);
    let max_y = f64::from(screenshot_pixel_height);

    let left = ((elem_rect.x - window_rect.x) * scale_x).clamp(0.0, max_x);
    let top = ((elem_rect.y - window_rect.y) * scale_y).clamp(0.0, max_y);
    let right = ((elem_rect.x + elem_rect.width - window_rect.x) * scale_x).clamp(0.0, max_x);
    let bottom = ((elem_rect.y + elem_rect.height - window_rect.y) * scale_y).clamp(0.0, max_y);
    let x = left.floor() as u32;
    let y = top.floor() as u32;
    let r = right.ceil() as u32;
    let b = bottom.ceil() as u32;
    (r > x && b > y).then_some(desk_agent_protocol::computer_use::UiNodeBounds {
        x,
        y,
        width: r - x,
        height: b - y,
    })
}

fn error(kind: AgentErrorKind, message: &str, retryable: bool) -> AgentError {
    AgentError {
        kind,
        message: message.to_string(),
        retryable,
        safe_for_model: true,
        error_code: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_client_or_remote_jpeg_observation_ids() {
        assert!(is_client_or_remote_jpeg_evidence(""));
        assert!(is_client_or_remote_jpeg_evidence("client:obs-1"));
        assert!(is_client_or_remote_jpeg_evidence("remote:frame-9"));
        assert!(is_client_or_remote_jpeg_evidence("jpeg:abc"));
        assert!(is_client_or_remote_jpeg_evidence(
            "data:image/jpeg;base64,AAA"
        ));
        assert!(is_client_or_remote_jpeg_evidence("frame.JPG"));
        assert!(!is_client_or_remote_jpeg_evidence("dev-obs-01928374"));
    }

    #[test]
    fn isolated_blackout_never_mutates_source_frame_and_fails_closed() {
        // 4x2 BGRA frame filled with bright blue (B=255, G=100, R=50, A=255).
        let mut source = Vec::with_capacity(4 * 2 * 4);
        for _ in 0..8 {
            source.extend_from_slice(&[255, 100, 50, 255]);
        }
        let snapshot = source.clone();

        let redacted = blackout_sensitive_rects_isolated(
            &source,
            4,
            2,
            16,
            &SensitiveScanOutcome::Sensitive(vec![SensitiveRect {
                x: 1,
                y: 0,
                width: 2,
                height: 1,
            }]),
            true,
        )
        .unwrap();

        // Source shared frame MUST remain untouched.
        assert_eq!(source, snapshot);
        // Pixel (1,0) is blacked out with opaque alpha.
        assert_eq!(&redacted[4..8], &[0, 0, 0, 255]);
        // Pixel (0,0) and (0,1) remain intact.
        assert_eq!(&redacted[0..4], &[255, 100, 50, 255]);
        assert_eq!(&redacted[16..20], &[255, 100, 50, 255]);

        // Unavailable window enumeration denies when deny_on_unavailable=true.
        assert_eq!(
            blackout_sensitive_rects_isolated(
                &source,
                4,
                2,
                16,
                &SensitiveScanOutcome::EnumerationUnavailable,
                true,
            )
            .unwrap_err()
            .kind,
            AgentErrorKind::PermissionDenied
        );

        // Or fully blacks out an isolated buffer when deny_on_unavailable=false.
        let clean = blackout_sensitive_rects_isolated(
            &source,
            4,
            2,
            16,
            &SensitiveScanOutcome::Clean,
            true,
        )
        .unwrap();
        assert_eq!(clean, source);

        let full_black = blackout_sensitive_rects_isolated(
            &source,
            4,
            2,
            16,
            &SensitiveScanOutcome::EnumerationUnavailable,
            false,
        )
        .unwrap();
        assert_eq!(source, snapshot);
        for px in full_black.as_chunks::<4>().0 {
            assert_eq!(px, &[0, 0, 0, 255]);
        }
    }

    #[test]
    fn budgeted_jpeg_separates_raw_and_scaled_geometry() {
        let mut bgra = Vec::with_capacity(64 * 32 * 4);
        for y in 0..32u8 {
            for x in 0..64u8 {
                bgra.extend_from_slice(&[x * 4, y * 8, 128, 255]);
            }
        }
        let out =
            encode_budgeted_jpeg_preserving_geometry(&bgra, 64, 32, 64 * 4, 32, 16 * 1024).unwrap();
        assert_eq!((out.raw_width, out.raw_height), (64, 32));
        assert_eq!((out.scaled_width, out.scaled_height), (32, 16));
        assert!(!out.jpeg_bytes.is_empty());
        assert!(out.jpeg_bytes.len() <= 16 * 1024);
        assert_eq!(&out.jpeg_bytes[..2], &[0xFF, 0xD8]);
    }

    #[test]
    fn post_action_observation_gates_visual_reads_on_auth_and_freshness() {
        let default_obs = build_post_action_observation(
            true,
            false,
            "clicked".into(),
            vec!["ref-1".into()],
            vec!["window-updated".into()],
            PostActionVisualGate {
                observation_authorized: false,
                has_fresh_post_action_frame: true,
                requested_screenshot: true,
                requested_ui_read: true,
            },
        );
        assert!(!default_obs.includes_screenshot);
        assert!(!default_obs.includes_ui_read);

        let stale_obs = build_post_action_observation(
            true,
            false,
            "clicked".into(),
            vec!["ref-1".into()],
            vec![],
            PostActionVisualGate {
                observation_authorized: true,
                has_fresh_post_action_frame: false,
                requested_screenshot: true,
                requested_ui_read: true,
            },
        );
        assert!(!stale_obs.includes_screenshot);
        assert!(!stale_obs.includes_ui_read);

        let allowed_obs = build_post_action_observation(
            true,
            true,
            "clicked".into(),
            vec!["ref-1".into()],
            vec![],
            PostActionVisualGate {
                observation_authorized: true,
                has_fresh_post_action_frame: true,
                requested_screenshot: true,
                requested_ui_read: false,
            },
        );
        assert!(allowed_obs.includes_screenshot);
        assert!(!allowed_obs.includes_ui_read);
    }

    #[test]
    fn projects_uia_and_atspi_bounds_into_window_screenshot_pixels() {
        let window = LogicalRect {
            x: 100.0,
            y: 50.0,
            width: 800.0,
            height: 600.0,
        };
        let bounds = project_rect_to_window_pixels(
            window,
            1600,
            1200,
            LogicalRect {
                x: 120.0,
                y: 100.0,
                width: 100.0,
                height: 40.0,
            },
        )
        .unwrap();
        assert_eq!(bounds.x, 40);
        assert_eq!(bounds.y, 100);
        assert_eq!(bounds.width, 200);
        assert_eq!(bounds.height, 80);

        // Fully outside window clips to None.
        assert!(
            project_rect_to_window_pixels(
                window,
                1600,
                1200,
                LogicalRect {
                    x: 950.0,
                    y: 50.0,
                    width: 50.0,
                    height: 40.0,
                },
            )
            .is_none()
        );
    }
}
