pub mod icons;

use crate::config::PillStyle;
use crate::render::icons::{
    draw_animated_checkmark, draw_cancel_glyph, draw_retry_glyph, draw_stop_glyph, draw_tape_reel,
    end_arc_path, key_path, push_rounded_rect, rounded_rect_path,
};
use crate::state::{
    HitZone, PillPhase, PillSnapshot, PillStateMachine, BAR_COUNT, LABEL_SIZE_DIP,
};
use fontdue::{Font, FontSettings};
use std::path::Path;
use std::time::Duration;
use tiny_skia::{
    Color, FillRule, FilterQuality, Paint, PathBuilder, Pixmap, PixmapPaint, Rect, Stroke, Transform,
};

pub(crate) type Rgb = (u8, u8, u8);

// Shared hardware palette (Teenage Engineering TP-7 / Braun ET66 / Swiss OLED)
pub(crate) const INK: Rgb = (17, 17, 19);
pub(crate) const PAPER: Rgb = (242, 242, 240);
pub(crate) const GRAPHITE: Rgb = (142, 142, 147);

/// The one colour that means "press me". Nothing else on the pill may use it.
pub(crate) const SIGNAL: Rgb = (255, 74, 28);
const SIGNAL_LIT: Rgb = (255, 90, 42);
const SIGNAL_DEEP: Rgb = (222, 58, 18);

const OLED_BG: Rgb = (11, 12, 15);
const OLED_DIM_LED: Rgb = (30, 32, 38);
const OLED_IVORY: Rgb = (244, 242, 234);
const OLED_MINT: Rgb = (70, 222, 152);

/// LED rows either side of the display's centre line.
const LED_HALF_ROWS: i32 = 2;

/// The materials that make up one appearance. Every finish shares the same construction.
struct Finish {
    body: Rgb,
    /// The cancel key is cut from the body, and only shows itself under the pointer.
    body_touched: Rgb,
    legend: Rgb,
    edge: Rgb,
    edge_opacity: f32,
    /// Edge opacity of the recessed display, or `None` for a body with no display in it.
    display_edge: Option<f32>,
}

impl Finish {
    fn of(style: PillStyle) -> &'static Self {
        match style {
            PillStyle::FieldAluminum => &Self {
                body: (234, 232, 225),
                body_touched: (209, 205, 195),
                legend: INK,
                edge: (0, 0, 0),
                edge_opacity: 0.16,
                display_edge: Some(0.0),
            },
            PillStyle::FieldCarbon => &Self {
                body: (32, 33, 39),
                body_touched: (62, 65, 76),
                legend: PAPER,
                edge: PAPER,
                edge_opacity: 0.13,
                display_edge: Some(0.07),
            },
            PillStyle::Monolith => &Self {
                body: INK,
                body_touched: (50, 50, 54),
                legend: PAPER,
                edge: PAPER,
                edge_opacity: 0.12,
                display_edge: None,
            },
        }
    }
}

/// Pill placement in physical pixels for one frame: a body with a key running under each end.
#[derive(Clone, Copy, PartialEq)]
struct Frame {
    left: f32,
    body_x: f32,
    body_w: f32,
    right: f32,
    y: f32,
    h: f32,
    s: f32,
}

impl Frame {
    /// Lock the body to whole pixels once it is at rest.
    fn new(snap: &PillSnapshot, scale: f32, canvas_w: u32) -> Self {
        let (_, top, body_w, h) =
            PillStateMachine::body_rect_in_window(snap.body_width, snap.slide_y);
        let canvas_w = canvas_w as f32;
        // Same parity as the canvas, so the centred body starts on a whole pixel.
        let body_w = snap_parity(body_w * scale, canvas_w);
        let body_x = (canvas_w - body_w) * 0.5;
        let y = top * scale;
        Self {
            left: body_x - snap.cancel_key * scale,
            body_x,
            body_w,
            right: body_x + body_w + snap.action_key * scale,
            y: if snap.slide_y == 0.0 { y.round() } else { y },
            h: snap_parity(h * scale, led_size(scale)),
            s: scale,
        }
    }

    fn r(&self) -> f32 {
        self.h * 0.5
    }

    fn cy(&self) -> f32 {
        self.y + self.r()
    }

    fn body_right(&self) -> f32 {
        self.body_x + self.body_w
    }

    fn body_cx(&self) -> f32 {
        self.body_x + self.body_w * 0.5
    }

    /// Nearest x to `x` that sits on the pixel grid the same way the centre line does,
    /// so glyphs come out symmetrical.
    fn align(&self, x: f32) -> f32 {
        let half = self.cy().fract();
        (x - half).round() + half
    }

    /// The recessed display (x, y, w, h), the same distance from the body's edge all round.
    fn display(&self) -> (f32, f32, f32, f32) {
        let h = snap_parity(
            self.h - PillStateMachine::DISPLAY_INSET_DIP * 2.0 * self.s,
            self.h,
        );
        let inset = (self.h - h) * 0.5;
        (self.body_x + inset, self.y + inset, self.body_w - inset * 2.0, h)
    }

    fn line(&self) -> f32 {
        (self.s * 0.5).round().max(1.0)
    }
}

/// LED side and spacing in whole pixels, so every dot is equally crisp at any scale.
fn led_size(scale: f32) -> f32 {
    (1.6 * scale).round().max(2.0)
}

fn led_pitch(scale: f32) -> f32 {
    (2.8 * scale).round().max(3.0)
}

fn bar_width(scale: f32) -> f32 {
    (2.0 * scale).floor().max(2.0)
}

/// Nearest whole number of pixels to `size` that is odd or even like `reference`, so one
/// centres inside the other without landing on half pixels.
fn snap_parity(size: f32, reference: f32) -> f32 {
    let odd = reference.round().rem_euclid(2.0);
    ((size - odd) * 0.5).round() * 2.0 + odd
}

/// Everything the look of an empty pill depends on.
#[derive(Clone, Copy, PartialEq)]
struct Casing {
    frame: Frame,
    style: PillStyle,
    cancel_glow: f32,
    action_glow: f32,
    action_face: HitZone,
}

pub struct PillRenderer {
    pixmap: Pixmap,
    /// The pill without its contents, and what it looked like when it was drawn. It holds
    /// still for most of a dictation, and is most of the work of drawing a frame.
    empty: Pixmap,
    casing: Option<Casing>,
    scale: f32,
    font: Option<Font>,
    font_attempted: bool,
}

fn canvas(scale: f32) -> Option<Pixmap> {
    let (w, h) = PillStateMachine::window_logical_size();
    Pixmap::new((w * scale).ceil() as u32, (h * scale).ceil() as u32)
}

impl PillRenderer {
    pub fn new(scale: f32) -> Self {
        let s = scale.clamp(1.0, 4.0);
        let pixmap = canvas(s).expect("allocate pill pixmap");
        Self {
            empty: pixmap.clone(),
            pixmap,
            casing: None,
            scale: s,
            font: None,
            font_attempted: false,
        }
    }

    /// The font is only needed for error labels, so idle and dictation never load it.
    fn ensure_font(&mut self) {
        if !self.font_attempted {
            self.font_attempted = true;
            self.font = load_system_ui_font();
        }
    }

    pub fn set_scale(&mut self, scale: f32) {
        let s = scale.clamp(1.0, 4.0);
        if (s - self.scale).abs() < 0.01 {
            return;
        }
        self.scale = s;
        if let Some(pixmap) = canvas(s) {
            self.empty = pixmap.clone();
            self.pixmap = pixmap;
            self.casing = None;
        }
    }

    pub fn pixel_size(&self) -> (u32, u32) {
        (self.pixmap.width(), self.pixmap.height())
    }

    pub fn scale(&self) -> f32 {
        self.scale
    }

    pub fn pixmap(&self) -> &Pixmap {
        &self.pixmap
    }

    /// Render the current pill snapshot in the selected hardware finish. Opacity is left to
    /// the window, so the pill fades as one object instead of as see-through layers.
    pub fn render(&mut self, snap: &PillSnapshot, style: PillStyle) {
        if snap.phase == PillPhase::Hidden {
            self.pixmap.fill(Color::TRANSPARENT);
            return;
        }

        let f = Frame::new(snap, self.scale, self.pixmap.width());
        let finish = Finish::of(style);
        let casing = Casing {
            frame: f,
            style,
            cancel_glow: snap.cancel_glow,
            action_glow: snap.action_glow,
            action_face: snap.action_face,
        };
        if self.casing == Some(casing) {
            self.pixmap.data_mut().copy_from_slice(self.empty.data());
        } else {
            self.pixmap.fill(Color::TRANSPARENT);
            draw_shadow(&mut self.pixmap, &f);
            self.draw_cancel_key(&f, snap, finish);
            self.draw_action_key(&f, snap);
            self.draw_body(&f, snap, finish);
            if let Some(edge) = finish.display_edge {
                self.draw_glass(&f, edge);
            }
            self.empty.data_mut().copy_from_slice(self.pixmap.data());
            self.casing = Some(casing);
        }

        // Contents fade in as the body grows to make room for them.
        let growth = (snap.target_width - snap.body_width).max(0.0);
        let ink = (1.0 - growth / 24.0).clamp(0.0, 1.0);
        match finish.display_edge {
            Some(_) => self.draw_display(&f, snap, ink),
            None => self.draw_bare_face(&f, snap, ink),
        }
    }

    /// Cancel: the left end of the body. At rest only its legend shows; under the pointer
    /// the whole end darkens and separates into a key.
    fn draw_cancel_key(&mut self, f: &Frame, snap: &PillSnapshot, finish: &Finish) {
        if f.body_x - f.left < 0.5 {
            return;
        }
        let glow = snap.cancel_glow;
        let metal = mix(finish.body, finish.body_touched, glow);
        self.fill(key_path(f.body_x + f.r(), f.left, f.y, f.h), tone(metal, 1.0, 1.0));
        draw_contact_shade(&mut self.pixmap, f, -1.0, 0.24 * glow);

        let cx = f.align(f.left + (PillStateMachine::CANCEL_KEY_DIP * 0.5 + 0.9) * f.s);
        let legend = tone(finish.legend, 0.6 + 0.4 * glow, 1.0);
        draw_cancel_glyph(&mut self.pixmap, cx, f.cy(), 2.7 * f.s, 1.35 * f.s, legend);
    }

    /// Stop (or retry): the signal-orange end of the pill. Pressing it pushes it into the body.
    fn draw_action_key(&mut self, f: &Frame, snap: &PillSnapshot) {
        if f.right - f.body_right() < 0.5 {
            return;
        }
        let pushed = (PillStateMachine::ACTION_KEY_DIP - snap.action_key)
            / PillStateMachine::KEY_PRESS_DIP;
        let color = mix(mix(SIGNAL, SIGNAL_LIT, snap.action_glow), SIGNAL_DEEP, pushed);
        self.fill(
            key_path(f.body_right() - f.r(), f.right, f.y, f.h),
            tone(color, 1.0, 1.0),
        );
        draw_contact_shade(&mut self.pixmap, f, 1.0, 0.34);

        let cx = f.align(f.right - (PillStateMachine::ACTION_KEY_DIP * 0.5 + 0.2) * f.s);
        let legend = tone(INK, 0.95, 1.0);
        if snap.action_face == HitZone::RetryButton {
            draw_retry_glyph(&mut self.pixmap, cx, f.cy() + 0.4 * f.s, 3.3 * f.s, 1.4 * f.s, legend);
        } else {
            let side = snap_parity(6.8 * f.s, f.h);
            draw_stop_glyph(&mut self.pixmap, cx, f.cy(), side, 0.8 * f.s, legend);
        }
    }

    fn draw_body(&mut self, f: &Frame, snap: &PillSnapshot, finish: &Finish) {
        self.fill_capsule(f.body_x, f.y, f.body_w, f.h, tone(finish.body, 1.0, 1.0));

        // One hairline round the whole silhouette, plus one where each key meets the body.
        // The cancel seam stays almost invisible until the pointer finds it.
        let line = f.line();
        let edge = |strength: f32| tone(finish.edge, finish.edge_opacity * strength, 1.0);
        let (y, h) = (f.y + line * 0.5, f.h - line);
        let (left, right) = (f.left + line * 0.5, f.right - line * 0.5);
        self.stroke(rounded_rect_path(left, y, right - left, h, h * 0.5), line, edge(1.0));
        if f.body_x - f.left > 0.5 {
            let seam = 0.3 + 0.7 * snap.cancel_glow;
            self.stroke(end_arc_path(f.body_x + line * 0.5, y, h, -1.0), line, edge(seam));
        }
        if f.right - f.body_right() > 0.5 {
            self.stroke(end_arc_path(f.body_right() - line * 0.5, y, h, 1.0), line, edge(1.0));
        }
    }

    /// The recessed display, switched off.
    fn draw_glass(&mut self, f: &Frame, edge: f32) {
        let (x, y, w, h) = f.display();
        self.fill_capsule(x, y, w, h, tone(OLED_BG, 1.0, 1.0));
        if edge > 0.0 {
            let line = f.line();
            let rim = rounded_rect_path(
                x + line * 0.5,
                y + line * 0.5,
                w - line,
                h - line,
                (h - line) * 0.5,
            );
            self.stroke(rim, line, tone(PAPER, edge, 1.0));
        }
    }

    /// What the display shows: tape hub, LED grid, or a line of text.
    fn draw_display(&mut self, f: &Frame, snap: &PillSnapshot, ink: f32) {
        let (x, _, w, h) = f.display();
        match &snap.phase {
            PillPhase::Starting | PillPhase::Listening | PillPhase::Processing => {
                // The hub shares the display's own rounded end.
                let glow = if snap.phase == PillPhase::Listening { 0.94 } else { 0.55 };
                draw_tape_reel(
                    &mut self.pixmap,
                    x + h * 0.5,
                    f.cy(),
                    5.2 * f.s,
                    snap.reel_angle,
                    f.s,
                    tone(OLED_IVORY, glow, ink),
                );

                let left = x + h + 1.0 * f.s;
                let right = x + w - 6.2 * f.s;
                let working = snap.phase == PillPhase::Processing;
                self.draw_leds(f, (left + right) * 0.5, BAR_COUNT, OLED_IVORY, ink, |col, row| {
                    let sweep = if working { sweep_led(snap.phase_elapsed, col, row) } else { 0.0 };
                    meter_led(snap.bars[col], row).max(sweep)
                });
            }
            PillPhase::Success => {
                // Two LEDs thick, lit left to right. Each entry is the lower of the two.
                const TICK: [i32; 7] = [1, 2, 2, 1, 0, -1, -2];
                let shown = (snap.check_progress * TICK.len() as f32).ceil() as usize;
                self.draw_leds(f, x + w * 0.5, TICK.len(), OLED_MINT, ink, |col, row| {
                    let stroke = TICK[col] - 1..=TICK[col];
                    if col < shown && stroke.contains(&row) { 1.0 } else { 0.0 }
                });
            }
            PillPhase::Error { message, .. } => {
                let px = LABEL_SIZE_DIP * f.s;
                self.draw_centered_label(message, x + w * 0.5, w - 14.0 * f.s, f, px, OLED_IVORY, ink);
            }
            PillPhase::Hidden => {}
        }
    }

    /// Draw a grid of LEDs centred on `cx`. `brightness` gives 0..1 for a column and row,
    /// where row 0 is the centre line.
    fn draw_leds(
        &mut self,
        f: &Frame,
        cx: f32,
        cols: usize,
        lit: Rgb,
        ink: f32,
        brightness: impl Fn(usize, i32) -> f32,
    ) {
        const STEPS: usize = 8;

        let (dot, pitch) = (led_size(f.s), led_pitch(f.s));
        let left = (cx - (pitch * (cols as f32 - 1.0) + dot) * 0.5).round();
        let top = f.cy() - dot * 0.5;

        // One path per brightness step is far cheaper to rasterize than one per LED.
        let mut steps: [PathBuilder; STEPS + 1] = std::array::from_fn(|_| PathBuilder::new());
        for col in 0..cols {
            for row in -LED_HALF_ROWS..=LED_HALF_ROWS {
                let step = (brightness(col, row).clamp(0.0, 1.0) * STEPS as f32).round() as usize;
                let (x, y) = (left + col as f32 * pitch, top + row as f32 * pitch);
                push_rounded_rect(&mut steps[step], x, y, dot, dot, dot * 0.42);
            }
        }
        for (step, dots) in steps.into_iter().enumerate() {
            let color = mix(OLED_DIM_LED, lit, step as f32 / STEPS as f32);
            self.fill(dots.finish(), tone(color, 1.0, ink));
        }
    }

    /// Monolith has no display: its contents sit straight on the body.
    fn draw_bare_face(&mut self, f: &Frame, snap: &PillSnapshot, ink: f32) {
        match &snap.phase {
            PillPhase::Starting | PillPhase::Listening => {
                let max_h = 14.0 * f.s;
                let live = snap.phase == PillPhase::Listening;
                self.draw_bars(f, BAR_COUNT, 4.6, ink, |i, bar| {
                    let v = snap.bars[i].clamp(0.0, 1.0);
                    let color = if live && v >= 0.08 { PAPER } else { GRAPHITE };
                    (bar + (max_h - bar) * v, color)
                });
            }
            PillPhase::Processing => {
                const DOTS: usize = 7;
                let head = (snap.phase_elapsed * 11.0) % (DOTS as f32 + 4.0) - 2.0;
                self.draw_bars(f, DOTS, 5.0, ink, |i, bar| {
                    let distance = i as f32 - head;
                    let lit = (-distance * distance / 1.6).exp();
                    (bar + 4.0 * f.s * lit, mix(GRAPHITE, PAPER, lit))
                });
            }
            PillPhase::Success => draw_animated_checkmark(
                &mut self.pixmap,
                f.body_cx(),
                f.cy(),
                f.s,
                snap.check_progress,
                tone(PAPER, 1.0, ink),
            ),
            PillPhase::Error { message, .. } => {
                let px = LABEL_SIZE_DIP * f.s;
                let max_w = f.body_w - 18.0 * f.s;
                self.draw_centered_label(message, f.body_cx(), max_w, f, px, PAPER, ink);
            }
            PillPhase::Hidden => {}
        }
    }

    /// Evenly spaced vertical bars centred on the body. `shape` gives each one's height and colour.
    fn draw_bars(
        &mut self,
        f: &Frame,
        count: usize,
        pitch_dip: f32,
        ink: f32,
        shape: impl Fn(usize, f32) -> (f32, Rgb),
    ) {
        let bar = bar_width(f.s);
        let pitch = (pitch_dip * f.s).round();
        let left = (f.body_cx() - (pitch * (count as f32 - 1.0) + bar) * 0.5).round();
        for i in 0..count {
            let (height, color) = shape(i, bar);
            let height = snap_parity(height, f.h);
            self.fill_capsule(
                left + i as f32 * pitch,
                f.cy() - height * 0.5,
                bar,
                height,
                tone(color, 1.0, ink),
            );
        }
    }

    fn fill(&mut self, path: Option<tiny_skia::Path>, color: Color) {
        let Some(path) = path else {
            return;
        };
        let mut paint = Paint::default();
        paint.set_color(color);
        paint.anti_alias = true;
        self.pixmap
            .fill_path(&path, &paint, FillRule::Winding, Transform::identity(), None);
    }

    fn fill_capsule(&mut self, x: f32, y: f32, w: f32, h: f32, color: Color) {
        self.fill(rounded_rect_path(x, y, w, h, w.min(h) * 0.5), color);
    }

    fn stroke(&mut self, path: Option<tiny_skia::Path>, width: f32, color: Color) {
        let Some(path) = path else {
            return;
        };
        let mut paint = Paint::default();
        paint.set_color(color);
        paint.anti_alias = true;
        let stroke = Stroke {
            width,
            ..Stroke::default()
        };
        self.pixmap
            .stroke_path(&path, &paint, &stroke, Transform::identity(), None);
    }

    fn text_width(&mut self, text: &str, px: f32) -> f32 {
        self.ensure_font();
        self.font.as_ref().map_or(0.0, |font| {
            text.chars().map(|c| font.metrics(c, px).advance_width).sum()
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_centered_label(
        &mut self,
        text: &str,
        cx: f32,
        max_w: f32,
        f: &Frame,
        px: f32,
        color: Rgb,
        ink: f32,
    ) {
        let width = self.text_width(text, px).min(max_w);
        self.draw_label(text, cx - width * 0.5, f.cy(), max_w + 1.0, px, tone(color, 0.96, ink));
    }

    fn draw_label(&mut self, text: &str, x: f32, cy: f32, max_w: f32, px: f32, color: Color) {
        self.ensure_font();
        let Some(ref font) = self.font else {
            return;
        };
        let advance = |c: char| font.metrics(c, px).advance_width;

        let mut shown = text.to_string();
        if text.chars().map(advance).sum::<f32>() > max_w {
            let mut room = max_w - advance('…');
            shown = text
                .chars()
                .take_while(|&c| {
                    room -= advance(c);
                    room >= 0.0
                })
                .collect();
            shown.truncate(shown.trim_end().len());
            shown.push('…');
        }

        let baseline_y = (cy + px * 0.35).round();
        let mut pen_x = x;

        let cr = (color.red() * 255.0).round();
        let cg = (color.green() * 255.0).round();
        let cb = (color.blue() * 255.0).round();
        let ca = color.alpha();

        let pw = self.pixmap.width() as i32;
        let ph = self.pixmap.height() as i32;
        let data = self.pixmap.data_mut();

        for ch in shown.chars() {
            let (metrics, bitmap) = font.rasterize(ch, px);
            let gx0 = (pen_x + metrics.xmin as f32).round() as i32;
            let gy0 = (baseline_y - metrics.height as f32 - metrics.ymin as f32).round() as i32;

            for row in 0..metrics.height {
                let dy = gy0 + row as i32;
                if dy < 0 || dy >= ph {
                    continue;
                }
                for col in 0..metrics.width {
                    let dx = gx0 + col as i32;
                    if dx < 0 || dx >= pw {
                        continue;
                    }
                    let cov = bitmap[row * metrics.width + col];
                    if cov == 0 {
                        continue;
                    }
                    let src_a = (cov as f32 / 255.0) * ca;
                    let idx = ((dy * pw + dx) * 4) as usize;

                    let inv_a = 1.0 - src_a;
                    for (k, channel) in [cr, cg, cb, 255.0].into_iter().enumerate() {
                        data[idx + k] =
                            (channel * src_a + data[idx + k] as f32 * inv_a).clamp(0.0, 255.0) as u8;
                    }
                }
            }
            pen_x += metrics.advance_width;
        }
    }

    pub fn copy_to_bgra(&self, dst: &mut [u8]) {
        let src = self.pixmap.data();
        let len = src.len().min(dst.len());
        for (s, d) in src[..len].chunks_exact(4).zip(dst[..len].chunks_exact_mut(4)) {
            d[0] = s[2];
            d[1] = s[1];
            d[2] = s[0];
            d[3] = s[3];
        }
    }
}

/// How brightly a meter LED burns: each column fills outwards from the centre line, and the
/// outermost lit LED fades rather than blinks.
fn meter_led(value: f32, row: i32) -> f32 {
    let idle = if row == 0 { 0.25 } else { 0.0 };
    (value.clamp(0.0, 1.0) * 3.2 - row.abs() as f32).clamp(idle, 1.0)
}

/// Working light: a pulse that crosses the grid about once a second, starting on the left
/// the moment Stop is pressed.
fn sweep_led(elapsed: f32, col: usize, row: i32) -> f32 {
    let head = (elapsed * 13.0) % (BAR_COUNT as f32 + 3.0) - 1.5;
    let distance = col as f32 - head;
    let energy = (-distance * distance / 1.4).exp();
    match row.abs() {
        0 => energy,
        1 => energy - 0.35,
        _ => 0.0,
    }
}

/// Two-layer soft shadow under the whole silhouette.
fn draw_shadow(pixmap: &mut Pixmap, f: &Frame) {
    const LAYERS: [(f32, f32, f32); 2] = [(1.0, 1.3, 0.20), (4.2, 4.2, 0.24)];

    let r = f.r();
    let (spine_left, spine_right) = (f.left + r, f.right - r);
    let width = pixmap.width() as usize;
    let column = |x: f32| (x.max(0.0) as usize).min(width);
    // Most of the window is empty: stop where the shadow has faded to nothing.
    let reach = PillStateMachine::SHADOW_PAD_DIP * f.s;
    let cols = column(f.left - reach)..column(f.right + reach + 1.0);
    let flat = column(spine_left + 1.0)..column(spine_right);

    for (row, line) in pixmap.data_mut().chunks_exact_mut(width * 4).enumerate() {
        let y = row as f32 + 0.5;
        let alpha_at = |dx: f32| {
            let mut clear = 1.0;
            for (drop, soft, opacity) in LAYERS {
                let dy = y - (f.cy() + drop * f.s);
                let steps = ((dx * dx + dy * dy).sqrt() - r) / (soft * f.s);
                if steps < 4.5 {
                    clear *= 1.0 - opacity / (1.0 + (1.7 * steps).exp());
                }
            }
            ((1.0 - clear) * 255.0) as u8
        };

        // Between the two rounded ends the shadow only changes from row to row.
        let middle = alpha_at(0.0);
        for col in cols.clone() {
            line[col * 4 + 3] = if flat.contains(&col) {
                middle
            } else {
                let x = col as f32 + 0.5;
                alpha_at(x - x.clamp(spine_left, spine_right))
            };
        }
    }
}

/// Darken a key where it runs in under the body, so the two read as stacked parts rather
/// than butted together. `side` is -1 for the left key and 1 for the right.
fn draw_contact_shade(pixmap: &mut Pixmap, f: &Frame, side: f32, strength: f32) {
    if strength <= 0.0 {
        return;
    }
    let r = f.r();
    let soft = 1.3 * f.s;
    let (from, to, spine) = if side < 0.0 {
        (f.left, f.body_x + r, f.body_x + r)
    } else {
        (f.body_right() - r, f.right, f.body_right() - r)
    };

    let (width, height) = (pixmap.width() as usize, pixmap.height() as usize);
    let cols = (from.floor().max(0.0) as usize)..(to.ceil() as usize).min(width);
    let rows = (f.y.floor().max(0.0) as usize)..((f.y + f.h).ceil() as usize).min(height);
    let data = pixmap.data_mut();
    for row in rows {
        for col in cols.clone() {
            let gap = (col as f32 + 0.5 - spine).hypot(row as f32 + 0.5 - f.cy()) - r;
            // Skip what the body covers and what lies too far out to matter.
            if !(-1.0..soft * 5.0).contains(&gap) {
                continue;
            }
            let keep = 1.0 - strength * (-gap.max(0.0) / soft).exp();
            for channel in &mut data[(row * width + col) * 4..][..3] {
                *channel = (*channel as f32 * keep) as u8;
            }
        }
    }
}

fn mix(a: Rgb, b: Rgb, t: f32) -> Rgb {
    let channel = |a: u8, b: u8| (a as f32 + (b as f32 - a as f32) * t.clamp(0.0, 1.0)) as u8;
    (channel(a.0, b.0), channel(a.1, b.1), channel(a.2, b.2))
}

pub(crate) fn tone((r, g, b): Rgb, opacity: f32, alpha: f32) -> Color {
    let a = (opacity * alpha * 255.0).round().clamp(0.0, 255.0) as u8;
    Color::from_rgba8(r, g, b, a)
}

fn load_system_ui_font() -> Option<Font> {
    let candidates = [
        r"C:\Windows\Fonts\seguisb.ttf",
        r"C:\Windows\Fonts\segoeuib.ttf",
        r"C:\Windows\Fonts\segoeui.ttf",
        r"C:\Windows\Fonts\arial.ttf",
    ];
    for path in candidates {
        if let Ok(bytes) = std::fs::read(path) {
            if let Ok(font) = Font::from_bytes(
                bytes,
                FontSettings {
                    scale: 24.0,
                    ..FontSettings::default()
                },
            ) {
                return Some(font);
            }
        }
    }
    None
}

/// A pill with the pointer in a given place and every animation run to rest.
fn preview_snapshot(
    enter: impl FnOnce(&mut PillStateMachine),
    (hovered, pressed): (HitZone, HitZone),
    bars: [f32; BAR_COUNT],
) -> PillSnapshot {
    let mut sm = PillStateMachine::new();
    sm.begin_starting(1);
    enter(&mut sm);
    sm.hovered = hovered;
    sm.pressed = pressed;
    let mut now = sm.last_tick;
    for _ in 0..30 {
        now += Duration::from_millis(16);
        sm.tick(now, &bars, 0.6);
    }
    sm.reel_angle = 0.26;
    sm.snapshot(now)
}

fn save_board(
    path: &Path,
    scales: &[f32],
    samples: &[(&str, PillStyle, PillSnapshot)],
) -> Result<(), String> {
    const GUTTER: u32 = 12;
    let mut renderers: Vec<PillRenderer> = scales.iter().map(|&s| PillRenderer::new(s)).collect();
    let half = renderers.iter().map(|r| r.pixel_size().0 + GUTTER).sum::<u32>() + GUTTER;
    let row_h = renderers.iter().map(|r| r.pixel_size().1).max().unwrap_or(1) + GUTTER;
    let height = row_h * samples.len() as u32 + GUTTER;

    let mut board = Pixmap::new(half * 2, height).ok_or_else(|| "board alloc failed".to_string())?;
    board.fill(Color::from_rgba8(24, 25, 29, 255));
    let mut light = Paint::default();
    light.set_color(Color::from_rgba8(242, 241, 238, 255));
    if let Some(rect) = Rect::from_xywh(half as f32, 0.0, half as f32, height as f32) {
        board.fill_rect(rect, &light, Transform::identity(), None);
    }

    for (row, (_, style, snap)) in samples.iter().enumerate() {
        let y = (GUTTER + row as u32 * row_h) as i32;
        let mut x = GUTTER;
        for renderer in &mut renderers {
            renderer.render(snap, *style);
            for left in [x, half + x] {
                board.draw_pixmap(
                    left as i32,
                    y,
                    renderer.pixmap().as_ref(),
                    &PixmapPaint::default(),
                    Transform::identity(),
                    None,
                );
            }
            x += renderer.pixel_size().0 + GUTTER;
        }
    }

    board
        .save_png(path)
        .map_err(|e| format!("save_png {}: {e}", path.display()))
}

/// Every key at rest, under the pointer and held down, magnified.
fn save_key_sheet(path: &Path, style: PillStyle, rows: &[[PillSnapshot; 3]]) -> Result<(), String> {
    const CELL_DIP: f32 = 40.0;
    let blocks = [(4.0_f32, 2_u32), (1.75, 4)];
    let block_w = |(scale, zoom): (f32, u32)| (CELL_DIP * scale) as u32 * zoom * 3;
    let width = blocks.iter().map(|&b| block_w(b)).sum::<u32>() + 24;
    let height = block_w(blocks[1]).max(block_w(blocks[0]));
    let mut sheet = Pixmap::new(width, height).ok_or_else(|| "sheet alloc failed".to_string())?;
    sheet.fill(Color::from_rgba8(28, 29, 34, 255));

    let mut left = 0;
    for (scale, zoom) in blocks {
        let mut renderer = PillRenderer::new(scale);
        let cell_px = (CELL_DIP * scale) as u32;
        for (row, states) in rows.iter().enumerate() {
            for (column, snap) in states.iter().enumerate() {
                renderer.render(snap, style);
                let f = Frame::new(snap, scale, renderer.pixmap.width());
                let cx = if row == 0 { f.body_x } else { f.body_right() };
                let mut cell = Pixmap::new(cell_px, cell_px)
                    .ok_or_else(|| "cell alloc failed".to_string())?;
                cell.draw_pixmap(
                    (cell_px as f32 * 0.5 - cx).round() as i32,
                    (cell_px as f32 * 0.5 - f.cy()).round() as i32,
                    renderer.pixmap.as_ref(),
                    &PixmapPaint::default(),
                    Transform::identity(),
                    None,
                );
                let size = (cell_px * zoom) as f32;
                let paint = PixmapPaint {
                    quality: FilterQuality::Nearest,
                    ..PixmapPaint::default()
                };
                let place = Transform::from_row(
                    zoom as f32,
                    0.0,
                    0.0,
                    zoom as f32,
                    left as f32 + column as f32 * size,
                    row as f32 * size,
                );
                sheet.draw_pixmap(0, 0, cell.as_ref(), &paint, place, None);
            }
        }
        left += block_w((scale, zoom)) + 24;
    }

    sheet
        .save_png(path)
        .map_err(|e| format!("save_png {}: {e}", path.display()))
}

pub fn dump_preview_states(out_dir: &Path) -> Result<(), String> {
    std::fs::create_dir_all(out_dir).map_err(|e| format!("mkdir failed: {e}"))?;

    let speaking: [f32; BAR_COUNT] =
        [0.14, 0.30, 0.58, 0.42, 0.84, 0.96, 0.76, 0.88, 0.48, 0.28, 0.14];
    let quiet = [0.0; BAR_COUNT];

    const AWAY: (HitZone, HitZone) = (HitZone::None, HitZone::None);
    let hover = |zone: HitZone| (zone, HitZone::None);
    let listening = |touch, bars| preview_snapshot(|sm| sm.enter_listening(), touch, bars);
    let error = |message: &str, can_retry: bool, touch| {
        preview_snapshot(|sm| sm.enter_error(message, can_retry), touch, quiet)
    };
    let processing = preview_snapshot(|sm| sm.enter_processing(), AWAY, quiet);
    let success = preview_snapshot(|sm| sm.enter_success(), AWAY, quiet);

    use PillStyle::{FieldAluminum, FieldCarbon, Monolith};
    let [cancel, stop, retry] = [HitZone::CancelButton, HitZone::StopButton, HitZone::RetryButton];
    let starting = preview_snapshot(|_| {}, AWAY, quiet);
    let samples: Vec<(&str, PillStyle, PillSnapshot)> = vec![
        ("01_aluminum_starting.png", FieldAluminum, starting),
        ("02_aluminum_speaking.png", FieldAluminum, listening(AWAY, speaking)),
        ("03_aluminum_hover_stop.png", FieldAluminum, listening(hover(stop), speaking)),
        ("04_aluminum_hover_cancel.png", FieldAluminum, listening(hover(cancel), speaking)),
        ("05_aluminum_processing.png", FieldAluminum, processing.clone()),
        ("06_aluminum_success.png", FieldAluminum, success.clone()),
        ("07_aluminum_error.png", FieldAluminum, error("Server offline", true, AWAY)),
        ("08_carbon_speaking.png", FieldCarbon, listening(AWAY, speaking)),
        ("09_carbon_hover_cancel.png", FieldCarbon, listening(hover(cancel), speaking)),
        ("10_carbon_error.png", FieldCarbon, error("Server offline", true, AWAY)),
        ("11_monolith_speaking.png", Monolith, listening(AWAY, speaking)),
        ("12_monolith_processing.png", Monolith, processing),
    ];

    let touches = |zone: HitZone| [AWAY, hover(zone), (zone, zone)];
    let keys = [
        touches(cancel).map(|touch| listening(touch, speaking)),
        touches(stop).map(|touch| listening(touch, speaking)),
        touches(retry).map(|touch| error("Server offline", true, touch)),
    ];
    save_key_sheet(&out_dir.join("00_keys_zoom.png"), FieldAluminum, &keys)?;

    let mut renderer = PillRenderer::new(2.0);
    for (name, style, snap) in &samples {
        renderer.render(snap, *style);
        renderer
            .pixmap()
            .save_png(out_dir.join(name))
            .map_err(|e| format!("save_png {name}: {e}"))?;
    }

    for (name, active, dark_taskbar) in [
        ("tray_idle_dark.png", false, true),
        ("tray_idle_light.png", false, false),
        ("tray_active.png", true, true),
    ] {
        icons::tray_pixmap(active, dark_taskbar, 32)
            .ok_or_else(|| "tray pixmap alloc failed".to_string())?
            .save_png(out_dir.join(name))
            .map_err(|e| format!("save_png {name}: {e}"))?;
    }

    save_board(&out_dir.join("00_contrast_board.png"), &[2.0], &samples)?;
    save_board(&out_dir.join("00_actual_size.png"), &[1.0, 1.25, 1.5, 1.75], &samples)
}

#[cfg(test)]
mod tests {
    use super::*;

    const STYLES: [PillStyle; 3] =
        [PillStyle::FieldAluminum, PillStyle::FieldCarbon, PillStyle::Monolith];

    /// Whether `used` shows exactly what it would if nothing had been kept from earlier frames.
    fn up_to_date(used: &mut PillRenderer, snap: &PillSnapshot, style: PillStyle) -> bool {
        used.render(snap, style);
        let shown = used.pixmap().data().to_vec();
        used.casing = None;
        used.render(snap, style);
        shown == used.pixmap().data()
    }

    /// The casing is only redrawn when it changes, so any change it failed to notice would
    /// leave the old one on screen.
    #[test]
    fn every_change_to_the_casing_is_noticed() {
        const AWAY: (HitZone, HitZone) = (HitZone::None, HitZone::None);
        let at_rest = preview_snapshot(|sm| sm.enter_listening(), AWAY, [0.5; BAR_COUNT]);
        type Change = (&'static str, fn(&mut PillSnapshot));
        let changes: [Change; 8] = [
            ("cancel glow", |s| s.cancel_glow = 1.0),
            ("action glow", |s| s.action_glow = 1.0),
            ("action face", |s| s.action_face = HitZone::RetryButton),
            ("cancel key", |s| s.cancel_key -= 2.0),
            ("action key", |s| s.action_key -= 2.0),
            ("width", |s| s.body_width += 20.0),
            ("position", |s| s.slide_y = 3.0),
            ("contents", |s| s.reel_angle += 0.4),
        ];
        let mut renderer = PillRenderer::new(1.75);
        for style in STYLES {
            for (what, change) in changes {
                renderer.render(&at_rest, style);
                let resting = renderer.casing;
                let mut snap = at_rest.clone();
                change(&mut snap);
                assert!(up_to_date(&mut renderer, &snap, style), "{what}, {style:?}");
                // The whole point: what plays on the display leaves the casing alone.
                assert_eq!(renderer.casing == resting, what == "contents", "{what}");
            }
        }
        for style in STYLES {
            assert!(up_to_date(&mut renderer, &at_rest, style), "switched to {style:?}");
        }
        for scale in [1.0, 2.0] {
            renderer.set_scale(scale);
            assert!(up_to_date(&mut renderer, &at_rest, STYLES[0]), "moved to {scale}");
        }
        // To another screen and back without being drawn there.
        renderer.set_scale(1.0);
        renderer.set_scale(2.0);
        assert!(up_to_date(&mut renderer, &at_rest, STYLES[0]), "moved there and back");
    }

    #[test]
    fn a_whole_session_never_shows_a_stale_casing() {
        for style in STYLES {
            let mut renderer = PillRenderer::new(1.25);
            let mut sm = PillStateMachine::new();
            let mut now = sm.last_tick;
            let mut run = |sm: &mut PillStateMachine| {
                for i in 0..40 {
                    now = now.max(sm.last_tick) + Duration::from_micros(8_333);
                    let bars = std::array::from_fn(|k| 0.5 + 0.5 * ((i + k) as f32 * 0.6).sin());
                    sm.tick(now, &bars, 0.6);
                    let snap = sm.snapshot(now);
                    assert!(up_to_date(&mut renderer, &snap, style), "{:?}, frame {i}", snap.phase);
                }
            };

            sm.begin_starting(1);
            run(&mut sm);
            sm.enter_listening();
            run(&mut sm);
            for zone in [HitZone::StopButton, HitZone::CancelButton] {
                sm.hovered = zone;
                run(&mut sm);
                sm.pressed = zone;
                run(&mut sm);
                sm.pressed = HitZone::None;
            }
            sm.enter_processing();
            run(&mut sm);
            sm.enter_error("Server offline", true);
            run(&mut sm);
            sm.enter_success();
            run(&mut sm);
            sm.begin_dismiss();
            run(&mut sm);
        }
    }
}
