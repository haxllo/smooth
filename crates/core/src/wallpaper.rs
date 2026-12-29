//! Pure logic for desktop wallpapers: extension filtering, image/video cover crop, URL encoding,
//! auto-pause decisions, and restore state encoding.
use std::path::Path;

pub const VIDEO_EXTENSIONS: &[&str] = &["mp4", "mkv", "webm", "mov", "wmv", "avi", "m4v"];
pub const IMAGE_EXTENSIONS: &[&str] = &["png", "jpg", "jpeg", "bmp", "webp", "gif", "tif", "tiff", "jxl"];

/// Returns `true` if `path` has a supported local video file extension.
pub fn is_video_path(path: &str) -> bool {
    Path::new(path).extension().and_then(|e| e.to_str()).is_some_and(|e| VIDEO_EXTENSIONS.contains(&e.to_ascii_lowercase().as_str()))
}

/// Returns `true` if `path` has a supported local image wallpaper extension.
pub fn is_image_path(path: &str) -> bool {
    Path::new(path).extension().and_then(|e| e.to_str()).is_some_and(|e| IMAGE_EXTENSIONS.contains(&e.to_ascii_lowercase().as_str()))
}

/// Decides whether live wallpaper playback should be paused right now.
/// Auto-pauses when the display is locked/off or when a full-screen app/game covers the desktop.
pub fn should_pause(user_paused: bool, display_visible: bool, fullscreen_covered: bool, auto_pause: bool) -> bool {
    user_paused || !display_visible || (auto_pause && fullscreen_covered)
}

/// Converts a local Windows path (e.g. `C:\My Videos\a.mp4`) into a `file:///` URL
/// suitable for Media Foundation `IMFMediaEngine::SetSource`.
pub fn file_url(path: &str) -> String {
    let normalized = path.replace('\\', "/");
    let trimmed = normalized.trim_start_matches('/');
    let mut out = String::with_capacity(trimmed.len() + 16);
    out.push_str("file:///");
    for b in trimmed.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'/' | b':' => out.push(b as char),
            _ => {
                out.push('%');
                out.push(hex((b >> 4) & 0xf));
                out.push(hex(b & 0xf));
            }
        }
    }
    out
}

fn hex(n: u8) -> char {
    match n {
        0..=9 => (b'0' + n) as char,
        _ => (b'A' + (n - 10)) as char,
    }
}

/// Computes a normalized `[left, top, right, bottom]` source crop rectangle in `0.0..=1.0`
/// so a video of `(src_w, src_h)` fills a surface of `(dst_w, dst_h)` without distortion
/// or letterboxing (CSS `object-fit: cover` equivalent).
pub fn cover_source_rect(src_w: u32, src_h: u32, dst_w: i32, dst_h: i32) -> (f32, f32, f32, f32) {
    if src_w == 0 || src_h == 0 || dst_w <= 0 || dst_h <= 0 {
        return (0.0, 0.0, 1.0, 1.0);
    }
    let src_aspect = src_w as f32 / src_h as f32;
    let dst_aspect = dst_w as f32 / dst_h as f32;
    if (src_aspect - dst_aspect).abs() < 1e-3 {
        return (0.0, 0.0, 1.0, 1.0);
    }
    if src_aspect > dst_aspect {
        // Video is wider than destination: crop left/right symmetrically.
        let keep = (dst_aspect / src_aspect).clamp(0.0, 1.0);
        let pad = (1.0 - keep) * 0.5;
        (pad, 0.0, 1.0 - pad, 1.0)
    } else {
        // Video is taller than destination: crop top/bottom symmetrically.
        let keep = (src_aspect / dst_aspect).clamp(0.0, 1.0);
        let pad = (1.0 - keep) * 0.5;
        (0.0, pad, 1.0, 1.0 - pad)
    }
}

/// Pixel source rectangle `(x, y, w, h)` that covers a `(dst_w, dst_h)` surface without distortion.
pub fn cover_source_pixels(src_w: u32, src_h: u32, dst_w: i32, dst_h: i32) -> (i32, i32, i32, i32) {
    if src_w == 0 || src_h == 0 {
        return (0, 0, src_w as i32, src_h as i32);
    }
    let (l, t, r, b) = cover_source_rect(src_w, src_h, dst_w, dst_h);
    let (sw, sh) = (src_w as i32, src_h as i32);
    let (x0, y0, x1, y1) = ((l * sw as f32).round() as i32, (t * sh as f32).round() as i32, (r * sw as f32).round() as i32, (b * sh as f32).round() as i32);
    let (w, h) = ((x1 - x0).clamp(1, sw), (y1 - y0).clamp(1, sh));
    (x0.clamp(0, sw - w), y0.clamp(0, sh - h), w, h)
}

/// Human-readable error category for a Media Foundation `MF_MEDIA_ENGINE_ERR` code.
pub fn media_error_label(code: u16) -> &'static str {
    match code {
        1 => "aborted",
        2 => "network error",
        3 => "decode error",
        4 => "unsupported format or source",
        5 => "encrypted media",
        _ => "unknown error",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_video_extensions_case_insensitively() {
        assert!(is_video_path(r"C:\Walls\night.mp4"));
        assert!(is_video_path(r"D:\Clips\LOOP.WEBM"));
        assert!(is_video_path("demo.Mov"));
        assert!(!is_video_path(r"C:\Walls\photo.jpg"));
        assert!(!is_video_path(""));
        assert!(is_image_path(r"C:\Walls\photo.jpg"));
        assert!(is_image_path("art/SCENE.PNG"));
        assert!(!is_image_path(r"C:\Walls\night.mp4"));
        assert!(!is_image_path(""));
    }

    #[test]
    fn auto_pause_respects_user_display_and_fullscreen_state() {
        assert!(!should_pause(false, true, false, true));
        assert!(should_pause(true, true, false, true));
        assert!(should_pause(false, false, false, true));
        assert!(should_pause(false, true, true, true));
        assert!(!should_pause(false, true, true, false));
    }

    #[test]
    fn file_url_encodes_spaces_and_normalizes_slashes() {
        assert_eq!(file_url(r"C:\My Walls\blue sky.mp4"), "file:///C:/My%20Walls/blue%20sky.mp4");
        assert_eq!(file_url("D:/a#b.mkv"), "file:///D:/a%23b.mkv");
    }

    #[test]
    fn cover_source_rect_crops_without_distortion() {
        assert_eq!(cover_source_rect(1920, 1080, 1920, 1080), (0.0, 0.0, 1.0, 1.0));
        assert_eq!(cover_source_rect(0, 1080, 1920, 1080), (0.0, 0.0, 1.0, 1.0));
        // Ultrawide video on 16:9 screen crops horizontally.
        let (l, t, r, b) = cover_source_rect(3840, 1080, 1920, 1080);
        assert!((l - 0.25).abs() < 1e-4 && (r - 0.75).abs() < 1e-4 && t == 0.0 && b == 1.0);
        // Portrait video on landscape screen crops vertically.
        let (l, t, r, b) = cover_source_rect(1080, 1920, 1080, 1080);
        assert!(l == 0.0 && r == 1.0 && t > 0.2 && b < 0.8);
    }

    #[test]
    fn cover_source_pixels_crops_centered_inside_the_image() {
        assert_eq!(cover_source_pixels(1920, 1080, 1920, 1080), (0, 0, 1920, 1080));
        assert_eq!(cover_source_pixels(3840, 1080, 1920, 1080), (960, 0, 1920, 1080));
        assert_eq!(cover_source_pixels(1080, 1920, 1080, 1080), (0, 420, 1080, 1080));
        assert_eq!(cover_source_pixels(0, 1080, 1920, 1080), (0, 0, 0, 1080));
    }
}
