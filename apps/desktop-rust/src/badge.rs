// FILE: badge.rs
// Purpose: Cross-OS app icon notification badge rendering and application
//          (macOS Dock badge label, Windows taskbar overlay icon, Linux Unity
//          launcher count + composited window icon badge).
// Layer: Desktop Rust shell

#[cfg(target_os = "linux")]
use std::sync::OnceLock;

/// Formats a notification count for OS badge labels (`0` clears the badge).
#[allow(dead_code)]
pub fn format_badge_label(count: u32) -> Option<String> {
    match count {
        0 => None,
        1..=99 => Some(count.to_string()),
        _ => Some("99+".to_string()),
    }
}

/// Formats a compact badge string that fits comfortably inside small 16–32px
/// taskbar overlay icons (Windows) and badged window icons (Linux).
#[allow(dead_code)]
pub fn format_compact_badge_label(count: u32) -> Option<String> {
    match count {
        0 => None,
        1..=9 => Some(count.to_string()),
        _ => Some("9+".to_string()),
    }
}

/// 5x7 crisp bitmap font rows (MSB = leftmost pixel in the 5-bit row).
fn glyph_5x7(ch: char) -> [u8; 7] {
    match ch {
        '0' => [0b01110, 0b10001, 0b10011, 0b10101, 0b11001, 0b10001, 0b01110],
        '1' => [0b00100, 0b01100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110],
        '2' => [0b01110, 0b10001, 0b00001, 0b00110, 0b01000, 0b10000, 0b11111],
        '3' => [0b11110, 0b00001, 0b00001, 0b01110, 0b00001, 0b00001, 0b11110],
        '4' => [0b00010, 0b00110, 0b01010, 0b10010, 0b11111, 0b00010, 0b00010],
        '5' => [0b11111, 0b10000, 0b11110, 0b00001, 0b00001, 0b10001, 0b01110],
        '6' => [0b01110, 0b10000, 0b11110, 0b10001, 0b10001, 0b10001, 0b01110],
        '7' => [0b11111, 0b00001, 0b00010, 0b00100, 0b01000, 0b01000, 0b01000],
        '8' => [0b01110, 0b10001, 0b10001, 0b01110, 0b10001, 0b10001, 0b01110],
        '9' => [0b01110, 0b10001, 0b10001, 0b01111, 0b00001, 0b00001, 0b01110],
        '+' => [0b00000, 0b00100, 0b00100, 0b11111, 0b00100, 0b00100, 0b00000],
        _ => [0; 7],
    }
}

fn blend_pixel(dst: &mut [u8], sr: u8, sg: u8, sb: u8, sa: u8) {
    if sa == 0 {
        return;
    }
    if sa == 255 || dst[3] == 0 {
        dst[0] = sr;
        dst[1] = sg;
        dst[2] = sb;
        dst[3] = sa;
        return;
    }
    let a_src = f32::from(sa) / 255.0;
    let a_dst = f32::from(dst[3]) / 255.0;
    let a_out = a_src + a_dst * (1.0 - a_src);
    if a_out <= 0.0 {
        dst.copy_from_slice(&[0, 0, 0, 0]);
        return;
    }
    let blend = |s: u8, d: u8| -> u8 {
        ((f32::from(s) * a_src + f32::from(d) * a_dst * (1.0 - a_src)) / a_out)
            .round()
            .clamp(0.0, 255.0) as u8
    };
    dst[0] = blend(sr, dst[0]);
    dst[1] = blend(sg, dst[1]);
    dst[2] = blend(sb, dst[2]);
    dst[3] = (a_out * 255.0).round().clamp(0.0, 255.0) as u8;
}

/// Draws an anti-aliased red circular notification badge (`#E53935` with white
/// border ring and crisp white digits) onto an RGBA buffer centered at `(cx, cy)`.
fn draw_badge_circle(
    rgba: &mut [u8],
    width: u32,
    height: u32,
    cx: f32,
    cy: f32,
    radius: f32,
    label: &str,
) {
    let border_width = (radius * 0.14).clamp(1.25, 3.0);
    let inner_radius = radius - border_width;

    let min_x = ((cx - radius - 2.0).floor().max(0.0)) as u32;
    let max_x = ((cx + radius + 2.0).ceil().min((width - 1) as f32)) as u32;
    let min_y = ((cy - radius - 2.0).floor().max(0.0)) as u32;
    let max_y = ((cy + radius + 2.0).ceil().min((height - 1) as f32)) as u32;

    for y in min_y..=max_y {
        let dy = (y as f32 + 0.5) - cy;
        for x in min_x..=max_x {
            let dx = (x as f32 + 0.5) - cx;
            let dist = (dx * dx + dy * dy).sqrt();
            if dist > radius + 1.0 {
                continue;
            }
            let idx = ((y * width + x) * 4) as usize;
            let outer_alpha = (radius + 0.5 - dist).clamp(0.0, 1.0);
            if outer_alpha <= 0.0 {
                continue;
            }
            // Smooth transition between inner red fill and crisp white outer ring.
            let ring_mix = (dist - (inner_radius - 0.5)).clamp(0.0, 1.0);
            let r = (229.0 * (1.0 - ring_mix) + 255.0 * ring_mix).round() as u8;
            let g = (57.0 * (1.0 - ring_mix) + 255.0 * ring_mix).round() as u8;
            let b = (53.0 * (1.0 - ring_mix) + 255.0 * ring_mix).round() as u8;
            let a = (outer_alpha * 255.0).round() as u8;
            blend_pixel(&mut rgba[idx..idx + 4], r, g, b, a);
        }
    }

    // Draw crisp white bitmap text centered inside the badge circle.
    let chars: Vec<char> = label.chars().collect();
    if chars.is_empty() {
        return;
    }
    let scale = if chars.len() == 1 {
        ((radius * 0.14).round() as u32).max(2)
    } else {
        ((radius * 0.11).round() as u32).max(2)
    };
    let glyph_w = 5 * scale;
    let glyph_h = 7 * scale;
    let gap = scale.max(1);
    let total_w = chars.len() as u32 * glyph_w + (chars.len().saturating_sub(1) as u32) * gap;
    let start_x = (cx - (total_w as f32) / 2.0).round() as i32;
    let start_y = (cy - (glyph_h as f32) / 2.0).round() as i32;

    for (ci, ch) in chars.iter().enumerate() {
        let rows = glyph_5x7(*ch);
        let char_x = start_x + (ci as i32) * ((glyph_w + gap) as i32);
        for (ry, bits) in rows.iter().enumerate() {
            for rx in 0..5u32 {
                if (bits & (1 << (4 - rx))) == 0 {
                    continue;
                }
                for sy in 0..scale {
                    let py = start_y + (ry as i32) * (scale as i32) + (sy as i32);
                    if py < 0 || py >= height as i32 {
                        continue;
                    }
                    for sx in 0..scale {
                        let px = char_x + (rx as i32) * (scale as i32) + (sx as i32);
                        if px < 0 || px >= width as i32 {
                            continue;
                        }
                        let idx = (((py as u32) * width + (px as u32)) * 4) as usize;
                        blend_pixel(&mut rgba[idx..idx + 4], 255, 255, 255, 255);
                    }
                }
            }
        }
    }
}

/// Renders a 32x32 RGBA Windows taskbar overlay badge icon (`ITaskbarList3::SetOverlayIcon`).
#[allow(dead_code)]
pub fn render_windows_badge_overlay_rgba(count: u32) -> Option<(u32, u32, Vec<u8>)> {
    let label = format_compact_badge_label(count)?;
    let size = 32u32;
    let mut rgba = vec![0u8; (size * size * 4) as usize];
    draw_badge_circle(&mut rgba, size, size, 16.0, 16.0, 14.5, &label);
    Some((size, size, rgba))
}

/// Decodes a PNG byte slice into `(width, height, rgba)`.
#[allow(dead_code)]
pub fn decode_png_rgba(bytes: &[u8]) -> Result<(u32, u32, Vec<u8>), String> {
    let mut decoder = png::Decoder::new(std::io::Cursor::new(bytes));
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder
        .read_info()
        .map_err(|e| format!("Failed to read icon PNG header: {e}"))?;
    let buf_size = reader
        .output_buffer_size()
        .ok_or_else(|| "Icon PNG exceeds maximum buffer size".to_string())?;
    let mut buf = vec![0u8; buf_size];
    let info = reader
        .next_frame(&mut buf)
        .map_err(|e| format!("Failed to decode icon PNG frame: {e}"))?;
    let raw = &buf[..info.buffer_size()];
    let pixel_count = (info.width * info.height) as usize;
    let rgba = match info.color_type {
        png::ColorType::Rgba => raw.to_vec(),
        png::ColorType::Rgb => {
            let mut out = Vec::with_capacity(pixel_count * 4);
            for chunk in raw.chunks_exact(3) {
                out.extend_from_slice(&[chunk[0], chunk[1], chunk[2], 255]);
            }
            out
        }
        png::ColorType::GrayscaleAlpha => {
            let mut out = Vec::with_capacity(pixel_count * 4);
            for chunk in raw.chunks_exact(2) {
                out.extend_from_slice(&[chunk[0], chunk[0], chunk[0], chunk[1]]);
            }
            out
        }
        png::ColorType::Grayscale => {
            let mut out = Vec::with_capacity(pixel_count * 4);
            for &g in raw {
                out.extend_from_slice(&[g, g, g, 255]);
            }
            out
        }
        other => return Err(format!("Unsupported PNG color type: {other:?}")),
    };
    Ok((info.width, info.height, rgba))
}

/// Composites a top-right notification badge onto a decoded RGBA window icon (used on Linux
/// desktop environments so docks/taskbars without `libunity` still show the badge).
#[allow(dead_code)]
pub fn composite_badge_onto_icon(
    width: u32,
    height: u32,
    base_rgba: &[u8],
    count: u32,
) -> Vec<u8> {
    let mut rgba = base_rgba.to_vec();
    let Some(label) = format_compact_badge_label(count) else {
        return rgba;
    };
    let min_dim = width.min(height) as f32;
    let radius = (min_dim * 0.25).max(8.0);
    let margin = (min_dim * 0.03).max(1.0);
    let cx = (width as f32) - radius - margin;
    let cy = radius + margin;
    draw_badge_circle(&mut rgba, width, height, cx, cy, radius, &label);
    rgba
}

#[cfg(target_os = "linux")]
fn linux_base_icon() -> Option<&'static (u32, u32, Vec<u8>)> {
    static BASE: OnceLock<Option<(u32, u32, Vec<u8>)>> = OnceLock::new();
    BASE.get_or_init(|| decode_png_rgba(include_bytes!("../icons/128x128.png")).ok())
        .as_ref()
}

/// Applies the app icon notification badge count to the main desktop window across
/// macOS, Windows, and Linux. Passing `0` clears the badge.
pub fn apply_app_badge_count(window: &tauri::WebviewWindow, count: u32) -> bool {
    #[cfg(target_os = "macos")]
    {
        return window.set_badge_label(format_badge_label(count)).is_ok();
    }

    #[cfg(target_os = "windows")]
    {
        let overlay = render_windows_badge_overlay_rgba(count)
            .map(|(w, h, rgba)| tauri::image::Image::new_owned(rgba, w, h));
        return window.set_overlay_icon(overlay).is_ok();
    }

    #[cfg(target_os = "linux")]
    {
        let launcher_ok = window
            .set_badge_count(if count > 0 { Some(i64::from(count)) } else { None })
            .is_ok();
        let icon_ok = if let Some((w, h, base_rgba)) = linux_base_icon() {
            let rgba = composite_badge_onto_icon(*w, *h, base_rgba, count);
            window
                .set_icon(tauri::image::Image::new_owned(rgba, *w, *h))
                .is_ok()
        } else {
            false
        };
        return launcher_ok || icon_ok;
    }

    #[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
    {
        let _ = (window, count);
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_badge_labels_with_caps() {
        assert_eq!(format_badge_label(0), None);
        assert_eq!(format_badge_label(1), Some("1".to_string()));
        assert_eq!(format_badge_label(99), Some("99".to_string()));
        assert_eq!(format_badge_label(100), Some("99+".to_string()));

        assert_eq!(format_compact_badge_label(0), None);
        assert_eq!(format_compact_badge_label(1), Some("1".to_string()));
        assert_eq!(format_compact_badge_label(9), Some("9".to_string()));
        assert_eq!(format_compact_badge_label(10), Some("9+".to_string()));
    }

    #[test]
    fn renders_windows_overlay_badge_pixels_with_red_fill_and_white_digit() {
        assert!(render_windows_badge_overlay_rgba(0).is_none());

        let (w, h, rgba) = render_windows_badge_overlay_rgba(3).expect("overlay badge for 3");
        assert_eq!((w, h), (32, 32));
        assert_eq!(rgba.len(), (32 * 32 * 4) as usize);

        // Corners outside the badge circle must stay transparent.
        assert_eq!(rgba[3], 0);

        // Must contain both red badge pixels and white numeral pixels.
        let mut red_pixels = 0usize;
        let mut white_pixels = 0usize;
        for px in rgba.chunks_exact(4) {
            if px[3] > 200 && px[0] > 200 && px[1] < 80 && px[2] < 80 {
                red_pixels += 1;
            }
            if px[3] > 200 && px[0] > 240 && px[1] > 240 && px[2] > 240 {
                white_pixels += 1;
            }
        }
        assert!(red_pixels > 200, "expected red badge fill, got {red_pixels}");
        assert!(white_pixels > 40, "expected white ring + digit, got {white_pixels}");

        // Two-character `9+` badge also renders cleanly.
        let (_, _, rgba_plus) = render_windows_badge_overlay_rgba(42).expect("overlay badge for 42");
        assert_eq!(rgba_plus.len(), (32 * 32 * 4) as usize);
    }

    #[test]
    fn composites_badge_onto_embedded_128px_icon_and_restores_clean_on_zero() {
        let (w, h, base) = decode_png_rgba(include_bytes!("../icons/128x128.png"))
            .expect("embedded 128x128.png should decode");
        assert_eq!((w, h), (128, 128));

        let restored = composite_badge_onto_icon(w, h, &base, 0);
        assert_eq!(restored, base);

        let badged = composite_badge_onto_icon(w, h, &base, 5);
        assert_ne!(badged, base);
        let red_pixels = badged
            .chunks_exact(4)
            .filter(|px| px[3] > 200 && px[0] > 200 && px[1] < 80 && px[2] < 80)
            .count();
        assert!(red_pixels > 500, "expected visible red badge on 128x128 icon, got {red_pixels}");
    }
}
