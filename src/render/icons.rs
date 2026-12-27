use super::{tone, INK, PAPER, SIGNAL};
use std::f32::consts::TAU;
use tiny_skia::{
    Color, FillRule, LineCap, LineJoin, Paint, Path, PathBuilder, Pixmap, Stroke, Transform,
};
use windows::Win32::Graphics::Gdi::{
    CreateBitmap, CreateDIBSection, DeleteObject, BITMAPINFO, BITMAPINFOHEADER, BI_RGB,
    DIB_RGB_COLORS, HBITMAP,
};
use windows::Win32::UI::WindowsAndMessaging::{CreateIconIndirect, HICON, ICONINFO};

/// Bezier handle length that makes a cubic follow a quarter circle of radius 1.
const KAPPA: f32 = 0.552_284_8;

/// Build a smooth rounded-rectangle path using cubic Bezier quarter-circles.
pub fn rounded_rect_path(x: f32, y: f32, w: f32, h: f32, radius: f32) -> Option<Path> {
    let mut pb = PathBuilder::new();
    push_rounded_rect(&mut pb, x, y, w, h, radius);
    pb.finish()
}

pub fn push_rounded_rect(pb: &mut PathBuilder, x: f32, y: f32, w: f32, h: f32, radius: f32) {
    if w <= 0.0 || h <= 0.0 {
        return;
    }
    let r = radius.min(w * 0.5).min(h * 0.5).max(0.0);
    let k = KAPPA * r;
    let x1 = x + w;
    let y1 = y + h;

    pb.move_to(x + r, y);
    pb.line_to(x1 - r, y);
    pb.cubic_to(x1 - r + k, y, x1, y + r - k, x1, y + r);
    pb.line_to(x1, y1 - r);
    pb.cubic_to(x1, y1 - r + k, x1 - r + k, y1, x1 - r, y1);
    pb.line_to(x + r, y1);
    pb.cubic_to(x + r - k, y1, x, y1 - r + k, x, y1 - r);
    pb.line_to(x, y + r);
    pb.cubic_to(x, y + r - k, x + r - k, y, x + r, y);
    pb.close();
}

/// The half-circle end of a capsule of height `h` whose outermost point is `tip`,
/// drawn top to bottom. `facing` is 1 for a right end and -1 for a left one.
pub fn end_arc_path(tip: f32, y: f32, h: f32, facing: f32) -> Option<Path> {
    let mut pb = PathBuilder::new();
    push_end_arc(&mut pb, tip, y, h, facing);
    pb.finish()
}

fn push_end_arc(pb: &mut PathBuilder, tip: f32, y: f32, h: f32, facing: f32) {
    let r = h * 0.5;
    let k = KAPPA * r;
    let shoulder = tip - facing * r;
    pb.move_to(shoulder, y);
    pb.cubic_to(shoulder + facing * k, y, tip, y + r - k, tip, y + r);
    pb.cubic_to(tip, y + r + k, shoulder + facing * k, y + h, shoulder, y + h);
}

/// A key: square where it runs under the body at `root`, round at its `tip`.
pub fn key_path(root: f32, tip: f32, y: f32, h: f32) -> Option<Path> {
    let mut pb = PathBuilder::new();
    push_end_arc(&mut pb, tip, y, h, (tip - root).signum());
    pb.line_to(root, y + h);
    pb.line_to(root, y);
    pb.close();
    pb.finish()
}

pub fn draw_ring(pixmap: &mut Pixmap, cx: f32, cy: f32, r: f32, stroke_w: f32, color: Color) {
    if r <= 0.0 || color.alpha() <= 0.001 {
        return;
    }
    if let Some(path) = PathBuilder::from_circle(cx, cy, r) {
        let mut paint = Paint::default();
        paint.set_color(color);
        paint.anti_alias = true;
        let stroke = Stroke {
            width: stroke_w,
            ..Stroke::default()
        };
        pixmap.stroke_path(&path, &paint, &stroke, Transform::identity(), None);
    }
}

/// A compact-cassette hub: a ring with six drive teeth pointing inwards.
pub fn draw_tape_reel(
    pixmap: &mut Pixmap,
    cx: f32,
    cy: f32,
    radius: f32,
    angle: f32,
    scale: f32,
    color: Color,
) {
    const TEETH: u8 = 6;

    let line = (1.2 * scale).max(1.0);
    draw_ring(pixmap, cx, cy, radius, line, color);

    let mut teeth = PathBuilder::new();
    for tooth in 0..TEETH {
        let (sin, cos) = (angle + f32::from(tooth) * TAU / f32::from(TEETH)).sin_cos();
        let (root, tip) = (radius - line * 0.4, radius * 0.5);
        teeth.move_to(cx + root * cos, cy + root * sin);
        teeth.line_to(cx + tip * cos, cy + tip * sin);
    }
    stroke_glyph(pixmap, teeth, line, color);
}

/// Every glyph is cut square at its ends, like a legend engraved on a real key.
fn stroke_glyph(pixmap: &mut Pixmap, glyph: PathBuilder, width: f32, color: Color) {
    let Some(path) = glyph.finish() else {
        return;
    };
    let mut paint = Paint::default();
    paint.set_color(color);
    paint.anti_alias = true;
    let stroke = Stroke {
        width,
        line_cap: LineCap::Butt,
        ..Stroke::default()
    };
    pixmap.stroke_path(&path, &paint, &stroke, Transform::identity(), None);
}

pub fn draw_cancel_glyph(pixmap: &mut Pixmap, cx: f32, cy: f32, half: f32, stroke_w: f32, color: Color) {
    let mut pb = PathBuilder::new();
    pb.move_to(cx - half, cy - half);
    pb.line_to(cx + half, cy + half);
    pb.move_to(cx + half, cy - half);
    pb.line_to(cx - half, cy + half);
    stroke_glyph(pixmap, pb, stroke_w, color);
}

pub fn draw_stop_glyph(pixmap: &mut Pixmap, cx: f32, cy: f32, size: f32, radius: f32, color: Color) {
    if let Some(path) = rounded_rect_path(cx - size * 0.5, cy - size * 0.5, size, size, radius) {
        let mut paint = Paint::default();
        paint.set_color(color);
        paint.anti_alias = true;
        pixmap.fill_path(&path, &paint, FillRule::Winding, Transform::identity(), None);
    }
}

pub fn draw_animated_checkmark(
    pixmap: &mut Pixmap,
    cx: f32,
    cy: f32,
    scale: f32,
    progress: f32,
    color: Color,
) {
    let p = progress.clamp(0.0, 1.0);
    if p <= 0.01 {
        return;
    }

    let p0 = (cx - 4.75 * scale, cy + 0.25 * scale);
    let p1 = (cx - 1.5 * scale, cy + 3.25 * scale);
    let p2 = (cx + 4.75 * scale, cy - 3.25 * scale);

    let mut pb = PathBuilder::new();
    pb.move_to(p0.0, p0.1);
    if p <= 0.42 {
        let t = p / 0.42;
        pb.line_to(p0.0 + (p1.0 - p0.0) * t, p0.1 + (p1.1 - p0.1) * t);
    } else {
        pb.line_to(p1.0, p1.1);
        let t = ((p - 0.42) / 0.58).min(1.0);
        pb.line_to(p1.0 + (p2.0 - p1.0) * t, p1.1 + (p2.1 - p1.1) * t);
    }

    if let Some(path) = pb.finish() {
        let mut paint = Paint::default();
        paint.set_color(color);
        paint.anti_alias = true;
        let stroke = Stroke {
            width: 1.6 * scale,
            line_cap: LineCap::Round,
            line_join: LineJoin::Round,
            ..Stroke::default()
        };
        pixmap.stroke_path(&path, &paint, &stroke, Transform::identity(), None);
    }
}

/// A clockwise open ring ending in a solid arrowhead.
pub fn draw_retry_glyph(pixmap: &mut Pixmap, cx: f32, cy: f32, r: f32, stroke_w: f32, color: Color) {
    const START_DEG: f32 = -10.0;
    const END_DEG: f32 = 272.0;
    const STEPS: u16 = 24;

    let mut ring = PathBuilder::new();
    for step in 0..=STEPS {
        let deg = START_DEG + (END_DEG - START_DEG) * f32::from(step) / f32::from(STEPS);
        let (sin, cos) = deg.to_radians().sin_cos();
        let (x, y) = (cx + r * cos, cy + r * sin);
        if step == 0 {
            ring.move_to(x, y);
        } else {
            ring.line_to(x, y);
        }
    }
    stroke_glyph(pixmap, ring, stroke_w, color);

    let (sin, cos) = END_DEG.to_radians().sin_cos();
    let (ex, ey) = (cx + r * cos, cy + r * sin);
    let (length, half) = (r * 0.86, r * 0.62);
    let mut head = PathBuilder::new();
    head.move_to(ex - sin * length, ey + cos * length);
    head.line_to(ex + cos * half, ey + sin * half);
    head.line_to(ex - cos * half, ey - sin * half);
    head.close();
    if let Some(path) = head.finish() {
        let mut paint = Paint::default();
        paint.set_color(color);
        paint.anti_alias = true;
        pixmap.fill_path(&path, &paint, FillRule::Winding, Transform::identity(), None);
    }
}

/// Echo's tray icon, `size` pixels square: the split stepped-pixel hardware mark on a 16×16 grid.
/// Idle uses Paper (`#F2F2F0`) on dark taskbars or Ink (`#111113`) on light taskbars paired with
/// the Signal Orange action key; active recording lights the whole mark in Signal Orange.
pub fn create_tray_hicon(active: bool, dark_taskbar: bool, size: u32) -> Result<HICON, String> {
    let pixmap =
        tray_pixmap(active, dark_taskbar, size).ok_or_else(|| "Pixmap alloc failed".to_string())?;
    pixmap_to_hicon(&pixmap)
}

pub fn tray_pixmap(active: bool, dark_taskbar: bool, size: u32) -> Option<Pixmap> {
    let mut pixmap = Pixmap::new(size, size)?;
    let scale = size as f32 / 16.0;
    let transform = Transform::from_scale(scale, scale);
    let anti_alias = size % 16 != 0;

    // Small-size cut (`echo-symbol-small-*`), snapped to an exact 16×16 integer grid.
    let mut chassis = PathBuilder::new();
    chassis.move_to(2.0, 2.0);
    chassis.line_to(10.0, 2.0);
    chassis.line_to(10.0, 14.0);
    chassis.line_to(2.0, 14.0);
    chassis.line_to(2.0, 13.0);
    chassis.line_to(1.0, 13.0);
    chassis.line_to(1.0, 3.0);
    chassis.line_to(2.0, 3.0);
    chassis.close();
    // Three punched-out OLED voice bars (transparent holes via EvenOdd).
    for (x, y, w, h) in [(3.0, 6.0, 1.0, 4.0), (5.0, 4.0, 1.0, 8.0), (7.0, 5.0, 1.0, 6.0)] {
        chassis.move_to(x, y);
        chassis.line_to(x + w, y);
        chassis.line_to(x + w, y + h);
        chassis.line_to(x, y + h);
        chassis.close();
    }

    let chassis_rgb = if active {
        SIGNAL
    } else if dark_taskbar {
        PAPER
    } else {
        INK
    };
    let mut chassis_paint = Paint::default();
    chassis_paint.set_color(tone(chassis_rgb, 1.0, 1.0));
    chassis_paint.anti_alias = anti_alias;
    pixmap.fill_path(&chassis.finish()?, &chassis_paint, FillRule::EvenOdd, transform, None);

    // Right Signal Orange action key.
    let mut key = PathBuilder::new();
    key.move_to(11.0, 2.0);
    key.line_to(14.0, 2.0);
    key.line_to(14.0, 3.0);
    key.line_to(15.0, 3.0);
    key.line_to(15.0, 13.0);
    key.line_to(14.0, 13.0);
    key.line_to(14.0, 14.0);
    key.line_to(11.0, 14.0);
    key.close();

    let mut key_paint = Paint::default();
    key_paint.set_color(tone(SIGNAL, 1.0, 1.0));
    key_paint.anti_alias = anti_alias;
    pixmap.fill_path(&key.finish()?, &key_paint, FillRule::Winding, transform, None);

    Some(pixmap)
}

fn pixmap_to_hicon(pixmap: &Pixmap) -> Result<HICON, String> {
    let w = pixmap.width() as i32;
    let h = pixmap.height() as i32;

    let bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: w,
            biHeight: -h,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };

    unsafe {
        let mut bits_ptr: *mut std::ffi::c_void = std::ptr::null_mut();
        let color_bmp: HBITMAP = CreateDIBSection(None, &bmi, DIB_RGB_COLORS, &mut bits_ptr, None, 0)
            .map_err(|e| format!("CreateDIBSection icon failed: {e}"))?;
        if bits_ptr.is_null() {
            let _ = DeleteObject(color_bmp.into());
            return Err("Icon DIB bits null".to_string());
        }

        // Unlike layered windows, icons want their colours plain, not multiplied by opacity.
        let dst = std::slice::from_raw_parts_mut(bits_ptr as *mut u8, pixmap.data().len());
        for (pixel, bgra) in pixmap.pixels().iter().zip(dst.chunks_exact_mut(4)) {
            let c = pixel.demultiply();
            bgra.copy_from_slice(&[c.blue(), c.green(), c.red(), c.alpha()]);
        }

        let mask_bmp = CreateBitmap(w, h, 1, 1, None);
        let icon_info = ICONINFO {
            fIcon: true.into(),
            xHotspot: 0,
            yHotspot: 0,
            hbmMask: mask_bmp,
            hbmColor: color_bmp,
        };
        let icon = CreateIconIndirect(&icon_info);
        let _ = DeleteObject(color_bmp.into());
        let _ = DeleteObject(mask_bmp.into());
        icon.map_err(|e| format!("CreateIconIndirect failed: {e}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tray_icon_matches_designed_windows_pngs_pixel_for_pixel() {
        let cases: [(&[u8], bool, u32); 4] = [
            (include_bytes!("../../assets/brand/windows/tray-dark-16.png"), true, 16),
            (include_bytes!("../../assets/brand/windows/tray-light-16.png"), false, 16),
            (include_bytes!("../../assets/brand/windows/tray-dark-32.png"), true, 32),
            (include_bytes!("../../assets/brand/windows/tray-light-32.png"), false, 32),
        ];
        for (png, dark_taskbar, size) in cases {
            let expected = Pixmap::decode_png(png).unwrap();
            let actual = tray_pixmap(false, dark_taskbar, size).unwrap();
            assert_eq!(actual.width(), expected.width());
            assert_eq!(actual.height(), expected.height());
            assert_eq!(
                actual.data(),
                expected.data(),
                "mismatch for dark_taskbar={dark_taskbar} size={size}"
            );
        }
    }

    #[test]
    fn active_tray_icon_uses_signal_orange_mono_and_scales_to_fractional_dpi() {
        let active = tray_pixmap(true, true, 16).unwrap();
        let signal = active
            .pixels()
            .iter()
            .filter(|p| {
                let c = p.demultiply();
                (c.red(), c.green(), c.blue(), c.alpha()) == (SIGNAL.0, SIGNAL.1, SIGNAL.2, 255)
            })
            .count();
        let clear = active.pixels().iter().filter(|p| p.alpha() == 0).count();
        assert_eq!((signal, clear), (134, 122));

        for size in [20, 24, 48] {
            let icon = tray_pixmap(false, true, size).unwrap();
            assert_eq!((icon.width(), icon.height()), (size, size));
            assert!(icon.pixels().iter().any(|p| p.alpha() > 0));
        }
    }
}
