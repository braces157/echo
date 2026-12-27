//! Pure `tiny-skia` + `fontdue` Settings window layout, hit-testing, and rendering.
//!
//! Styled in the same spare, neutral hardware palette as Echo's pill: warm charcoal, hairline
//! rules, plain labels, and zero decorative chrome.

use crate::audio::AudioDevice;
use crate::config::{EchoConfig, PasteMode, PillStyle, ProviderKind, RecordingMode};
use crate::provider::engine;
use crate::render::icons::rounded_rect_path;
use crate::training::TrainingStats;
use fontdue::{Font, FontSettings, Metrics};
use std::collections::HashMap;
use std::path::PathBuf;
use tiny_skia::{Color, FillRule, LineCap, LineJoin, Paint, PathBuilder, Pixmap, Stroke, Transform};

pub const WINDOW_W_DIP: f32 = 620.0;
pub const WINDOW_H_DIP: f32 = 508.0;
pub const HEADER_H_DIP: f32 = 40.0;
const SIDEBAR_W_DIP: f32 = 148.0;
const CONTENT_X_DIP: f32 = SIDEBAR_W_DIP;
const CONTENT_W_DIP: f32 = WINDOW_W_DIP - SIDEBAR_W_DIP;
const CONTENT_PAD_X: f32 = 28.0;
const CONTENT_PAD_Y: f32 = 14.0;

// Neutral warm-charcoal hardware palette matching Echo's pill (zero blue-slate, zero neon).
type Rgb = (u8, u8, u8);
const BG: Rgb = (20, 20, 21);          // #141415
const SIDEBAR_BG: Rgb = (25, 25, 27);  // #19191B
const SURFACE: Rgb = (31, 31, 34);     // #1F1F22
const RAISED: Rgb = (44, 44, 48);      // #2C2C30
const HOVER: Rgb = (37, 37, 41);       // #252529
const PRESSED: Rgb = (52, 52, 56);     // #343438
const HAIRLINE: Rgb = (38, 38, 41);    // #262629
const BORDER: Rgb = (48, 48, 52);      // #303034
const PAPER: Rgb = (238, 237, 232);    // #EEEDE8 warm off-white ink
const MUTED: Rgb = (142, 142, 147);    // #8E8E93
const DIM: Rgb = (102, 102, 107);      // #66666B
const SIGNAL: Rgb = (255, 74, 28);     // #FF4A1C Echo's single hardware accent
const STATUS_OK: Rgb = (116, 198, 157);
const STATUS_WARN: Rgb = (218, 165, 68);
const STATUS_ERR: Rgb = (224, 98, 92);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingsTab {
    General,
    Microphone,
    Engine,
    Appearance,
    Training,
}

impl SettingsTab {
    pub const ALL: [Self; 5] = [
        Self::General,
        Self::Microphone,
        Self::Engine,
        Self::Appearance,
        Self::Training,
    ];

    fn label(self) -> &'static str {
        match self {
            Self::General => "General",
            Self::Microphone => "Microphone",
            Self::Engine => "Model",
            Self::Appearance => "Appearance",
            Self::Training => "Training",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatusTone {
    Ready,
    Starting,
    Failed,
}

/// Live data shown inside the Settings window, refreshed whenever Echo's state changes.
#[derive(Debug, Clone)]
pub struct SettingsModel {
    pub config: EchoConfig,
    pub provider_name: String,
    pub status_label: String,
    pub status_tone: StatusTone,
    pub hotkey_error: Option<String>,
    pub devices: Vec<AudioDevice>,
    pub models: Vec<PathBuf>,
    pub training_stats: TrainingStats,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SliderKind {
    AutoStopSeconds,
    SoundVolume,
    SilenceThreshold,
}

impl SliderKind {
    pub fn range(self) -> (f32, f32) {
        match self {
            Self::AutoStopSeconds => (3.0, 15.0),
            Self::SoundVolume => (0.0, 1.0),
            Self::SilenceThreshold => (0.0, 0.012),
        }
    }

    pub fn value_from_fraction(self, t: f32) -> f32 {
        let t = t.clamp(0.0, 1.0);
        let (min, max) = self.range();
        let raw = min + (max - min) * t;
        match self {
            Self::AutoStopSeconds => (raw * 2.0).round() * 0.5,
            Self::SoundVolume => (raw * 20.0).round() / 20.0,
            Self::SilenceThreshold => (raw * 2000.0).round() / 2000.0,
        }
    }

    pub fn fraction_from_value(self, value: f32) -> f32 {
        let (min, max) = self.range();
        ((value - min) / (max - min)).clamp(0.0, 1.0)
    }
}

/// User actions emitted by the Settings window back to the Win32 controller.
#[derive(Debug, Clone, PartialEq)]
pub enum SettingsAction {
    Close,
    BeginCaptureHotkey,
    CancelCaptureHotkey,
    SetHotkey(String),
    SetRecordingMode(RecordingMode),
    ToggleAutoStop,
    SetAutoStopSeconds { seconds: f32, commit: bool },
    ToggleSoundEffects,
    SetSoundVolume { volume: f32, commit: bool },
    ToggleLaunchAtStartup,
    SetPasteMode(PasteMode),
    ToggleRestoreClipboard,
    SelectMicDevice(Option<String>),
    RefreshMicDevices,
    ToggleNoiseSuppression,
    ToggleAutoGain,
    SetSilenceThreshold { threshold: f32, commit: bool },
    SetMaxRecordingSeconds(u32),
    SetProvider(ProviderKind),
    SelectModel(Option<PathBuf>),
    AddModel,
    ToggleLocalAutoStart,
    SetSleepAfterMinutes(u32),
    SetLanguage(String),
    SetPillStyle(PillStyle),
    ToggleRememberPosition,
    PreviewPill,
    ResetPillPosition,
    ToggleTrainingEnabled,
    OpenTrainingReview,
    FlagLastClip,
    DeleteLastClip,
    OpenTrainingFolder,
    OpenConfigFile,
    ReloadConfig,
}

#[derive(Debug, Clone, Copy)]
pub struct UiRect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl UiRect {
    fn new(x: f32, y: f32, w: f32, h: f32) -> Self {
        Self { x, y, w, h }
    }

    pub fn contains(self, px: f32, py: f32) -> bool {
        px >= self.x && px <= self.x + self.w && py >= self.y && py <= self.y + self.h
    }
}

#[derive(Debug, Clone)]
enum HitBehavior {
    Click(SettingsAction),
    SelectTab(SettingsTab),
    Slider(SliderKind),
}

#[derive(Debug, Clone)]
struct HitRegion {
    id: u32,
    rect: UiRect,
    behavior: HitBehavior,
    scrollable: bool,
}

#[derive(Debug, Clone, Copy)]
struct ActiveSlider {
    kind: SliderKind,
    track_x: f32,
    track_w: f32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum FontKind {
    Regular,
    Semibold,
    Mono,
}

struct FontBank {
    regular: Option<Font>,
    semibold: Option<Font>,
    mono: Option<Font>,
    cache: HashMap<(FontKind, char, u16), (Metrics, Vec<u8>)>,
}

impl FontBank {
    fn load() -> Self {
        let regular = load_first_font(&[
            r"C:\Windows\Fonts\segoeui.ttf",
            r"C:\Windows\Fonts\arial.ttf",
        ]);
        let semibold = load_first_font(&[
            r"C:\Windows\Fonts\seguisb.ttf",
            r"C:\Windows\Fonts\segoeuib.ttf",
            r"C:\Windows\Fonts\segoeui.ttf",
            r"C:\Windows\Fonts\arialbd.ttf",
        ]);
        let mono = load_first_font(&[
            r"C:\Windows\Fonts\CascadiaMono.ttf",
            r"C:\Windows\Fonts\consola.ttf",
            r"C:\Windows\Fonts\segoeui.ttf",
        ]);
        Self {
            regular,
            semibold,
            mono,
            cache: HashMap::with_capacity(512),
        }
    }

    fn font(&self, kind: FontKind) -> Option<&Font> {
        match kind {
            FontKind::Regular => self.regular.as_ref().or(self.semibold.as_ref()),
            FontKind::Semibold => self.semibold.as_ref().or(self.regular.as_ref()),
            FontKind::Mono => self.mono.as_ref().or(self.regular.as_ref()),
        }
    }

    fn glyph(&mut self, kind: FontKind, ch: char, px_size: f32) -> Option<(Metrics, &[u8])> {
        let key_size = (px_size.clamp(6.0, 72.0) * 2.0).round() as u16;
        let key = (kind, ch, key_size);
        if !self.cache.contains_key(&key) {
            let font = self.font(kind)?;
            let raster = font.rasterize(ch, key_size as f32 * 0.5);
            self.cache.insert(key, raster);
        }
        self.cache.get(&key).map(|(m, b)| (*m, b.as_slice()))
    }

    fn measure(&mut self, kind: FontKind, text: &str, px_size: f32) -> f32 {
        let mut w = 0.0;
        for ch in text.chars() {
            if let Some((m, _)) = self.glyph(kind, ch, px_size) {
                w += m.advance_width;
            }
        }
        w
    }

    fn ellipsize(&mut self, kind: FontKind, text: &str, px_size: f32, max_w: f32) -> String {
        if self.measure(kind, text, px_size) <= max_w {
            return text.to_string();
        }
        let ellipsis_w = self.measure(kind, "…", px_size);
        let budget = (max_w - ellipsis_w).max(0.0);
        let mut out = String::new();
        let mut used = 0.0;
        for ch in text.chars() {
            let adv = self.glyph(kind, ch, px_size).map_or(0.0, |(m, _)| m.advance_width);
            if used + adv > budget {
                break;
            }
            used += adv;
            out.push(ch);
        }
        while out.ends_with(' ') {
            out.pop();
        }
        out.push('…');
        out
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_text(
        &mut self,
        pixmap: &mut Pixmap,
        kind: FontKind,
        text: &str,
        x: f32,
        baseline_y: f32,
        px_size: f32,
        color: Color,
        clip_y: Option<(f32, f32)>,
    ) {
        let (tr, tg, tb, ta) = (
            (color.red() * 255.0).round() as u32,
            (color.green() * 255.0).round() as u32,
            (color.blue() * 255.0).round() as u32,
            (color.alpha() * 255.0).round() as u32,
        );
        if ta == 0 {
            return;
        }
        let pw = pixmap.width() as i32;
        let ph = pixmap.height() as i32;
        let (min_y, max_y) = clip_y.map_or((0, ph), |(a, b)| {
            ((a.floor() as i32).max(0), (b.ceil() as i32).min(ph))
        });

        let mut pen_x = x;
        for ch in text.chars() {
            let Some((metrics, bitmap)) = self.glyph(kind, ch, px_size) else {
                continue;
            };
            let gx = (pen_x + metrics.xmin as f32).round() as i32;
            let gy = (baseline_y - metrics.height as f32 - metrics.ymin as f32).round() as i32;
            let data = pixmap.data_mut();
            for row in 0..metrics.height {
                let dy = gy + row as i32;
                if dy < min_y || dy >= max_y {
                    continue;
                }
                let row_off = row * metrics.width;
                for col in 0..metrics.width {
                    let dx = gx + col as i32;
                    if dx < 0 || dx >= pw {
                        continue;
                    }
                    let cov = bitmap[row_off + col] as u32;
                    if cov == 0 {
                        continue;
                    }
                    let alpha = (cov * ta + 127) / 255;
                    if alpha == 0 {
                        continue;
                    }
                    let inv = 255 - alpha;
                    let idx = ((dy * pw + dx) * 4) as usize;
                    data[idx] = ((data[idx] as u32 * inv + tr * alpha + 127) / 255) as u8;
                    data[idx + 1] = ((data[idx + 1] as u32 * inv + tg * alpha + 127) / 255) as u8;
                    data[idx + 2] = ((data[idx + 2] as u32 * inv + tb * alpha + 127) / 255) as u8;
                    data[idx + 3] = 255;
                }
            }
            pen_x += metrics.advance_width;
        }
    }
}

fn load_first_font(candidates: &[&str]) -> Option<Font> {
    for path in candidates {
        if let Ok(bytes) = std::fs::read(path) {
            if let Ok(font) = Font::from_bytes(
                bytes,
                FontSettings {
                    scale: 28.0,
                    ..FontSettings::default()
                },
            ) {
                return Some(font);
            }
        }
    }
    None
}

/// Interactive state and renderer for the Settings window.
pub struct SettingsView {
    pixmap: Pixmap,
    scale: f32,
    fonts: FontBank,
    pub tab: SettingsTab,
    pub scroll_y: f32,
    pub max_scroll: f32,
    pub hovered_id: Option<u32>,
    pub pressed_id: Option<u32>,
    pub capturing_hotkey: bool,
    active_slider: Option<ActiveSlider>,
    hit_regions: Vec<HitRegion>,
    header_close_rect: UiRect,
}

impl SettingsView {
    pub fn new(scale: f32) -> Self {
        let s = scale.clamp(1.0, 4.0);
        let pixmap = alloc_pixmap(s);
        Self {
            pixmap,
            scale: s,
            fonts: FontBank::load(),
            tab: SettingsTab::General,
            scroll_y: 0.0,
            max_scroll: 0.0,
            hovered_id: None,
            pressed_id: None,
            capturing_hotkey: false,
            active_slider: None,
            hit_regions: Vec::with_capacity(64),
            header_close_rect: UiRect::new(WINDOW_W_DIP - 36.0, 6.0, 28.0, 28.0),
        }
    }

    pub fn set_scale(&mut self, scale: f32) {
        let s = scale.clamp(1.0, 4.0);
        if (s - self.scale).abs() > 0.01 {
            self.scale = s;
            self.pixmap = alloc_pixmap(s);
            self.fonts.cache.clear();
        }
    }

    pub fn scale(&self) -> f32 {
        self.scale
    }

    pub fn pixel_size(&self) -> (u32, u32) {
        (self.pixmap.width(), self.pixmap.height())
    }

    #[cfg(test)]
    pub fn pixmap(&self) -> &Pixmap {
        &self.pixmap
    }

    pub fn copy_to_bgra(&self, dst: &mut [u8]) {
        let src = self.pixmap.data();
        let len = src.len().min(dst.len());
        for (s, d) in src[..len]
            .as_chunks::<4>()
            .0
            .iter()
            .zip(dst[..len].as_chunks_mut::<4>().0.iter_mut())
        {
            d[0] = s[2];
            d[1] = s[1];
            d[2] = s[0];
            d[3] = s[3];
        }
    }

    /// True if `(lx, ly)` in logical DIPs is on the draggable top strip (outside buttons).
    pub fn is_drag_header(&self, lx: f32, ly: f32) -> bool {
        (0.0..HEADER_H_DIP).contains(&ly) && !self.header_close_rect.contains(lx, ly)
    }

    pub fn is_dragging_slider(&self) -> bool {
        self.active_slider.is_some()
    }

    pub fn is_hovering_interactive(&self) -> bool {
        self.hovered_id.is_some()
    }

    pub fn set_tab(&mut self, tab: SettingsTab) -> bool {
        if self.tab != tab {
            self.tab = tab;
            self.scroll_y = 0.0;
            self.hovered_id = None;
            self.pressed_id = None;
            self.active_slider = None;
            true
        } else {
            false
        }
    }

    pub fn scroll_by(&mut self, delta_dip: f32) -> bool {
        let next = (self.scroll_y + delta_dip).clamp(0.0, self.max_scroll);
        if (next - self.scroll_y).abs() > 0.1 {
            self.scroll_y = next;
            true
        } else {
            false
        }
    }

    fn hit_at(&self, lx: f32, ly: f32) -> Option<&HitRegion> {
        let in_content = ly >= HEADER_H_DIP && lx >= CONTENT_X_DIP;
        self.hit_regions.iter().rev().find(|region| {
            if region.scrollable && !in_content {
                return false;
            }
            region.rect.contains(lx, ly)
        })
    }

    pub fn on_mouse_move(&mut self, lx: f32, ly: f32) -> (bool, Option<SettingsAction>) {
        if let Some(slider) = self.active_slider {
            let t = (lx - slider.track_x) / slider.track_w.max(1.0);
            let action = slider_action(slider.kind, slider.kind.value_from_fraction(t), false);
            return (true, Some(action));
        }
        let next_hover = self.hit_at(lx, ly).map(|r| r.id);
        if next_hover != self.hovered_id {
            self.hovered_id = next_hover;
            (true, None)
        } else {
            (false, None)
        }
    }

    pub fn on_mouse_leave(&mut self) -> bool {
        if self.active_slider.is_some() {
            return false;
        }
        let changed = self.hovered_id.is_some() || self.pressed_id.is_some();
        self.hovered_id = None;
        self.pressed_id = None;
        changed
    }

    pub fn on_mouse_down(&mut self, lx: f32, ly: f32) -> (bool, Option<SettingsAction>) {
        let Some(hit) = self.hit_at(lx, ly).cloned() else {
            let changed = self.pressed_id.is_some();
            self.pressed_id = None;
            return (changed, None);
        };
        self.pressed_id = Some(hit.id);
        match hit.behavior {
            HitBehavior::Slider(kind) => {
                let track_x = hit.rect.x + 6.0;
                let track_w = (hit.rect.w - 12.0).max(1.0);
                self.active_slider = Some(ActiveSlider { kind, track_x, track_w });
                let t = (lx - track_x) / track_w;
                let action = slider_action(kind, kind.value_from_fraction(t), false);
                (true, Some(action))
            }
            _ => (true, None),
        }
    }

    pub fn on_mouse_up(&mut self, lx: f32, ly: f32) -> (bool, Option<SettingsAction>) {
        if let Some(slider) = self.active_slider.take() {
            self.pressed_id = None;
            let t = (lx - slider.track_x) / slider.track_w.max(1.0);
            let action = slider_action(slider.kind, slider.kind.value_from_fraction(t), true);
            return (true, Some(action));
        }
        let pressed = self.pressed_id.take();
        let Some(hit) = self.hit_at(lx, ly).cloned() else {
            return (pressed.is_some(), None);
        };
        if pressed != Some(hit.id) {
            return (pressed.is_some(), None);
        }
        match hit.behavior {
            HitBehavior::SelectTab(tab) => {
                let changed = self.set_tab(tab);
                (changed || pressed.is_some(), None)
            }
            HitBehavior::Click(action) => (true, Some(action)),
            HitBehavior::Slider(_) => (true, None),
        }
    }

    /// Render the full Settings window for `model` and rebuild hit regions cleanly.
    pub fn render(&mut self, model: &SettingsModel) {
        self.hit_regions.clear();
        self.pixmap.fill(rgb(BG));

        let s = self.scale;
        let clip_content = Some((HEADER_H_DIP * s, WINDOW_H_DIP * s));
        let mut next_id = 1u32;
        let mut alloc_id = || {
            let id = next_id;
            next_id += 1;
            id
        };

        // 1. Scrollable right content pane.
        let content_top = HEADER_H_DIP + CONTENT_PAD_Y - self.scroll_y;
        let content_end = match self.tab {
            SettingsTab::General => {
                self.render_general(model, content_top, clip_content, &mut alloc_id)
            }
            SettingsTab::Microphone => {
                self.render_microphone(model, content_top, clip_content, &mut alloc_id)
            }
            SettingsTab::Engine => {
                self.render_engine(model, content_top, clip_content, &mut alloc_id)
            }
            SettingsTab::Appearance => {
                self.render_appearance(model, content_top, clip_content, &mut alloc_id)
            }
            SettingsTab::Training => {
                self.render_training(model, content_top, clip_content, &mut alloc_id)
            }
        };

        let total_content_h = (content_end - content_top) + CONTENT_PAD_Y * 2.0 + 10.0;
        let viewport_h = WINDOW_H_DIP - HEADER_H_DIP;
        self.max_scroll = (total_content_h - viewport_h).max(0.0);
        if self.scroll_y > self.max_scroll {
            self.scroll_y = self.max_scroll;
        }

        if self.max_scroll > 1.0 {
            let track_h = viewport_h - 14.0;
            let thumb_h = ((viewport_h / total_content_h) * track_h).clamp(24.0, track_h);
            let frac = self.scroll_y / self.max_scroll;
            let thumb_y = HEADER_H_DIP + 7.0 + frac * (track_h - thumb_h);
            self.fill_round(WINDOW_W_DIP - 7.0, thumb_y, 3.0, thumb_h, 1.5, rgba(MUTED, 0.35));
        }

        // 2. Left rail (full height) + subtle top drag bar over content pane.
        self.render_sidebar(model, &mut alloc_id);
        self.render_top_bar(&mut alloc_id);

        // 3. Outer 1 px frame.
        self.stroke_rect(0.5, 0.5, WINDOW_W_DIP - 1.0, WINDOW_H_DIP - 1.0, 1.0, rgb(BORDER));
    }

    fn render_top_bar(&mut self, alloc_id: &mut impl FnMut() -> u32) {
        self.fill_rect(CONTENT_X_DIP, 0.0, CONTENT_W_DIP, HEADER_H_DIP, rgb(BG));
        self.text(
            FontKind::Semibold,
            self.tab.label(),
            CONTENT_X_DIP + CONTENT_PAD_X,
            26.0,
            14.0,
            rgb(PAPER),
            None,
        );

        let id = alloc_id();
        let rect = self.header_close_rect;
        let hovered = self.hovered_id == Some(id);
        let pressed = self.pressed_id == Some(id);
        if hovered || pressed {
            let bg = if pressed { rgb(PRESSED) } else { rgb(HOVER) };
            self.fill_round(rect.x, rect.y, rect.w, rect.h, 5.0, bg);
        }
        let cx = rect.x + rect.w * 0.5;
        let cy = rect.y + rect.h * 0.5;
        let x_color = if hovered { rgb(PAPER) } else { rgb(MUTED) };
        self.draw_close_x(cx, cy, 4.2, 1.4, x_color);
        self.push_hit(id, rect, HitBehavior::Click(SettingsAction::Close), false);
    }

    fn render_sidebar(&mut self, model: &SettingsModel, alloc_id: &mut impl FnMut() -> u32) {
        self.fill_rect(0.0, 0.0, SIDEBAR_W_DIP, WINDOW_H_DIP, rgb(SIDEBAR_BG));
        self.fill_rect(SIDEBAR_W_DIP - 1.0, 0.0, 1.0, WINDOW_H_DIP, rgb(HAIRLINE));

        // Plain wordmark in the top-left of the rail.
        self.text(FontKind::Semibold, "Echo", 18.0, 26.0, 14.0, rgb(PAPER), None);

        let mut y = 52.0;
        for tab in SettingsTab::ALL {
            let id = alloc_id();
            let rect = UiRect::new(10.0, y, SIDEBAR_W_DIP - 21.0, 30.0);
            let active = self.tab == tab;
            let hovered = self.hovered_id == Some(id);
            if active {
                self.fill_round(rect.x, rect.y, rect.w, rect.h, 6.0, rgb(RAISED));
            } else if hovered {
                self.fill_round(rect.x, rect.y, rect.w, rect.h, 6.0, rgb(HOVER));
            }
            let text_color = if active || hovered { rgb(PAPER) } else { rgb(MUTED) };
            let kind = if active { FontKind::Semibold } else { FontKind::Regular };
            self.text(kind, tab.label(), rect.x + 10.0, rect.y + 19.5, 12.5, text_color, None);
            self.push_hit(id, rect, HitBehavior::SelectTab(tab), false);
            y += 33.0;
        }

        // Quiet status + config links pinned to bottom of the rail.
        let status_y = WINDOW_H_DIP - 90.0;
        self.fill_rect(14.0, status_y - 12.0, SIDEBAR_W_DIP - 28.0, 1.0, rgb(HAIRLINE));

        let dot = match model.status_tone {
            StatusTone::Ready => STATUS_OK,
            StatusTone::Starting => STATUS_WARN,
            StatusTone::Failed => STATUS_ERR,
        };
        self.fill_circle(19.0, status_y + 2.0, 2.8, rgb(dot));
        let status_text = if model.status_tone == StatusTone::Ready {
            model.provider_name.clone()
        } else {
            format!("{} · {}", model.provider_name, model.status_label)
        };
        let model_short =
            self.ellipsize_dip(FontKind::Regular, &status_text, 11.0, SIDEBAR_W_DIP - 40.0);
        self.text(FontKind::Regular, &model_short, 28.0, status_y + 5.5, 11.0, rgb(MUTED), None);

        self.draw_link(
            alloc_id(),
            UiRect::new(10.0, WINDOW_H_DIP - 68.0, SIDEBAR_W_DIP - 21.0, 24.0),
            "Open config.toml",
            SettingsAction::OpenConfigFile,
            false,
            None,
        );
        self.draw_link(
            alloc_id(),
            UiRect::new(10.0, WINDOW_H_DIP - 40.0, SIDEBAR_W_DIP - 21.0, 24.0),
            "Reload config",
            SettingsAction::ReloadConfig,
            false,
            None,
        );
    }

    fn render_general(
        &mut self,
        model: &SettingsModel,
        start_y: f32,
        clip: Option<(f32, f32)>,
        alloc_id: &mut impl FnMut() -> u32,
    ) -> f32 {
        let x = CONTENT_X_DIP + CONTENT_PAD_X;
        let w = CONTENT_W_DIP - CONTENT_PAD_X * 2.0;
        let mut y = start_y;

        // Shortcut
        self.text(FontKind::Regular, "Shortcut", x, y + 22.0, 13.0, rgb(PAPER), clip);
        let btn_w = 148.0;
        let hk_label = if self.capturing_hotkey {
            "Press keys…".to_string()
        } else {
            model.config.general.hotkey.clone()
        };
        let hk_action = if self.capturing_hotkey {
            SettingsAction::CancelCaptureHotkey
        } else {
            SettingsAction::BeginCaptureHotkey
        };
        self.draw_button(
            alloc_id(),
            UiRect::new(x + w - btn_w, y + 5.0, btn_w, 26.0),
            &hk_label,
            if self.capturing_hotkey { ButtonStyle::Listening } else { ButtonStyle::Keycap },
            hk_action,
            true,
            clip,
        );
        y += 38.0;
        if let Some(ref err) = model.hotkey_error {
            let short = self.ellipsize_dip(FontKind::Regular, err, 11.0, w);
            self.text(FontKind::Regular, &short, x, y + 8.0, 11.0, rgb(STATUS_ERR), clip);
            y += 18.0;
        }
        y = self.rule(x, y, w, clip);

        // Recording mode
        self.text(FontKind::Regular, "Recording mode", x, y + 22.0, 13.0, rgb(PAPER), clip);
        self.draw_segmented(
            alloc_id,
            UiRect::new(x + w - 188.0, y + 6.0, 188.0, 26.0),
            &[
                ("Toggle", model.config.general.recording_mode == RecordingMode::Toggle, SettingsAction::SetRecordingMode(RecordingMode::Toggle)),
                ("Push-to-talk", model.config.general.recording_mode == RecordingMode::PushToTalk, SettingsAction::SetRecordingMode(RecordingMode::PushToTalk)),
            ],
            clip,
        );
        y += 40.0;
        y = self.rule(x, y, w, clip);

        // Auto-stop on silence
        let auto_on = model.config.general.auto_stop_on_silence;
        y = self.draw_toggle_row(
            alloc_id(),
            x,
            y,
            w,
            "Auto-stop on silence",
            Some("Stop and transcribe after you pause"),
            auto_on,
            SettingsAction::ToggleAutoStop,
            clip,
        );

        let secs = model.config.effective_auto_stop_seconds();
        let delay_label = if (secs - secs.round()).abs() < 0.05 {
            format!("{}s", secs.round() as u32)
        } else {
            format!("{secs:.1}s")
        };
        let delay_ink = if auto_on { rgb(PAPER) } else { rgb(DIM) };
        self.text(FontKind::Regular, "Pause length", x, y + 20.0, 12.5, delay_ink, clip);
        self.draw_segmented(
            alloc_id,
            UiRect::new(x + w - 126.0, y + 4.0, 126.0, 24.0),
            &[
                ("5s", (secs - 5.0).abs() < 0.05, SettingsAction::SetAutoStopSeconds { seconds: 5.0, commit: true }),
                ("6s", (secs - 6.0).abs() < 0.05, SettingsAction::SetAutoStopSeconds { seconds: 6.0, commit: true }),
                ("7s", (secs - 7.0).abs() < 0.05, SettingsAction::SetAutoStopSeconds { seconds: 7.0, commit: true }),
            ],
            clip,
        );
        self.draw_slider(
            alloc_id(),
            UiRect::new(x, y + 34.0, w - 44.0, 22.0),
            SliderKind::AutoStopSeconds,
            secs,
            &delay_label,
            auto_on,
            clip,
        );
        y += 64.0;
        y = self.rule(x, y, w, clip);

        // Sound effects + volume
        let sounds_on = model.config.general.sound_effects;
        y = self.draw_toggle_row(
            alloc_id(),
            x,
            y,
            w,
            "Sound effects",
            None,
            sounds_on,
            SettingsAction::ToggleSoundEffects,
            clip,
        );
        let vol = model.config.general.sound_volume.clamp(0.0, 1.0);
        let vol_label = format!("{}%", (vol * 100.0).round() as u32);
        self.draw_slider(
            alloc_id(),
            UiRect::new(x, y + 2.0, w - 44.0, 22.0),
            SliderKind::SoundVolume,
            vol,
            &vol_label,
            sounds_on,
            clip,
        );
        y += 32.0;
        y = self.rule(x, y, w, clip);

        // System & clipboard
        y = self.draw_toggle_row(
            alloc_id(),
            x,
            y,
            w,
            "Start with Windows",
            None,
            model.config.general.launch_at_startup,
            SettingsAction::ToggleLaunchAtStartup,
            clip,
        );
        y = self.rule(x, y, w, clip);

        self.text(FontKind::Regular, "Paste via", x, y + 22.0, 13.0, rgb(PAPER), clip);
        self.draw_segmented(
            alloc_id,
            UiRect::new(x + w - 168.0, y + 6.0, 168.0, 26.0),
            &[
                ("Clipboard", model.config.general.paste_mode == PasteMode::Clipboard, SettingsAction::SetPasteMode(PasteMode::Clipboard)),
                ("Unicode", model.config.general.paste_mode == PasteMode::Unicode, SettingsAction::SetPasteMode(PasteMode::Unicode)),
            ],
            clip,
        );
        y += 40.0;
        y = self.rule(x, y, w, clip);

        self.draw_toggle_row(
            alloc_id(),
            x,
            y,
            w,
            "Restore clipboard",
            Some("Put back copied text or images after pasting"),
            model.config.general.restore_clipboard,
            SettingsAction::ToggleRestoreClipboard,
            clip,
        )
    }

    fn render_microphone(
        &mut self,
        model: &SettingsModel,
        start_y: f32,
        clip: Option<(f32, f32)>,
        alloc_id: &mut impl FnMut() -> u32,
    ) -> f32 {
        let x = CONTENT_X_DIP + CONTENT_PAD_X;
        let w = CONTENT_W_DIP - CONTENT_PAD_X * 2.0;
        let mut y = start_y;

        // Input device header + Refresh
        self.text(FontKind::Semibold, "Input device", x, y + 14.0, 12.0, rgb(MUTED), clip);
        self.draw_button(
            alloc_id(),
            UiRect::new(x + w - 62.0, y - 1.0, 62.0, 22.0),
            "Refresh",
            ButtonStyle::Plain,
            SettingsAction::RefreshMicDevices,
            true,
            clip,
        );
        y += 26.0;

        let selected_id = model.config.effective_device_id();
        let found_selected = selected_id
            .as_deref()
            .is_some_and(|id| model.devices.iter().any(|d| d.id == id));

        y = self.draw_choice_row(
            alloc_id(),
            x,
            y,
            w,
            "System default",
            selected_id.is_none(),
            SettingsAction::SelectMicDevice(None),
            clip,
        );
        for device in &model.devices {
            y = self.draw_choice_row(
                alloc_id(),
                x,
                y,
                w,
                &device.name,
                selected_id.as_deref() == Some(device.id.as_str()),
                SettingsAction::SelectMicDevice(Some(device.id.clone())),
                clip,
            );
        }
        if selected_id.is_some() && !found_selected {
            self.text(
                FontKind::Regular,
                "Saved microphone is unplugged — using system default",
                x + 22.0,
                y + 14.0,
                11.5,
                rgb(STATUS_WARN),
                clip,
            );
            y += 24.0;
        }
        y += 6.0;
        y = self.rule(x, y, w, clip);

        // Voice quality toggles
        y = self.draw_toggle_row(
            alloc_id(),
            x,
            y,
            w,
            "Noise reduction",
            Some("Cut fan noise, hum, and low rumble"),
            model.config.audio.noise_suppression,
            SettingsAction::ToggleNoiseSuppression,
            clip,
        );
        y = self.rule(x, y, w, clip);
        y = self.draw_toggle_row(
            alloc_id(),
            x,
            y,
            w,
            "Auto volume",
            Some("Level quiet voices and prevent clipping"),
            model.config.audio.auto_gain,
            SettingsAction::ToggleAutoGain,
            clip,
        );
        y = self.rule(x, y, w, clip);

        // Silence floor
        let thresh = model.config.transcription.silence_rms_threshold.clamp(0.0, 0.012);
        let thresh_label = if thresh <= 0.00001 {
            "Off".to_string()
        } else {
            format!("{thresh:.4}")
        };
        self.text(FontKind::Regular, "Silence floor", x, y + 18.0, 13.0, rgb(PAPER), clip);
        self.text(
            FontKind::Regular,
            "Quieter recordings are ignored (default 0.0025)",
            x,
            y + 34.0,
            11.0,
            rgb(MUTED),
            clip,
        );
        self.draw_slider(
            alloc_id(),
            UiRect::new(x, y + 40.0, w - 52.0, 22.0),
            SliderKind::SilenceThreshold,
            thresh,
            &thresh_label,
            true,
            clip,
        );
        y += 70.0;
        y = self.rule(x, y, w, clip);

        // Max length
        self.text(FontKind::Regular, "Max length", x, y + 22.0, 13.0, rgb(PAPER), clip);
        let cur_max = model.config.transcription.max_recording_seconds;
        self.draw_segmented(
            alloc_id,
            UiRect::new(x + w - 188.0, y + 6.0, 188.0, 26.0),
            &[
                ("1m", cur_max == 60, SettingsAction::SetMaxRecordingSeconds(60)),
                ("3m", cur_max == 180, SettingsAction::SetMaxRecordingSeconds(180)),
                ("5m", cur_max == 300, SettingsAction::SetMaxRecordingSeconds(300)),
                ("10m", cur_max == 600, SettingsAction::SetMaxRecordingSeconds(600)),
            ],
            clip,
        );
        y + 42.0
    }

    fn render_engine(
        &mut self,
        model: &SettingsModel,
        start_y: f32,
        clip: Option<(f32, f32)>,
        alloc_id: &mut impl FnMut() -> u32,
    ) -> f32 {
        let x = CONTENT_X_DIP + CONTENT_PAD_X;
        let w = CONTENT_W_DIP - CONTENT_PAD_X * 2.0;
        let mut y = start_y;

        // Provider
        self.text(FontKind::Semibold, "Engine", x, y + 14.0, 12.0, rgb(MUTED), clip);
        y += 22.0;
        let cur = model.config.transcription.provider;
        self.draw_segmented(
            alloc_id,
            UiRect::new(x, y, w, 28.0),
            &[
                ("Auto", cur == ProviderKind::Auto, SettingsAction::SetProvider(ProviderKind::Auto)),
                ("Local", cur == ProviderKind::Local, SettingsAction::SetProvider(ProviderKind::Local)),
                ("HTTP", cur == ProviderKind::Http, SettingsAction::SetProvider(ProviderKind::Http)),
                ("CLI", cur == ProviderKind::Command, SettingsAction::SetProvider(ProviderKind::Command)),
                ("Demo", cur == ProviderKind::Demo, SettingsAction::SetProvider(ProviderKind::Demo)),
            ],
            clip,
        );
        y += 42.0;
        y = self.rule(x, y, w, clip);

        // Installed models
        self.text(FontKind::Semibold, "Installed models", x, y + 16.0, 12.0, rgb(MUTED), clip);
        self.draw_button(
            alloc_id(),
            UiRect::new(x + w - 88.0, y + 1.0, 88.0, 22.0),
            "Add model…",
            ButtonStyle::Secondary,
            SettingsAction::AddModel,
            true,
            clip,
        );
        y += 28.0;

        if model.models.is_empty() {
            self.text(
                FontKind::Regular,
                "None installed — drop one on Add model.cmd",
                x,
                y + 18.0,
                12.0,
                rgb(MUTED),
                clip,
            );
            y += 30.0;
        } else {
            for path in &model.models {
                let name = engine::name_of(path);
                let active = name == model.provider_name;
                y = self.draw_choice_row(
                    alloc_id(),
                    x,
                    y,
                    w,
                    &name,
                    active,
                    SettingsAction::SelectModel(Some(path.clone())),
                    clip,
                );
            }
        }
        y += 4.0;
        y = self.rule(x, y, w, clip);

        y = self.draw_toggle_row(
            alloc_id(),
            x,
            y,
            w,
            "Load model on startup",
            None,
            model.config.transcription.local.auto_start,
            SettingsAction::ToggleLocalAutoStart,
            clip,
        );
        y = self.rule(x, y, w, clip);

        self.text(FontKind::Regular, "Sleep after idle", x, y + 22.0, 13.0, rgb(PAPER), clip);
        let mins = model.config.transcription.local.sleep_after_minutes;
        self.draw_segmented(
            alloc_id,
            UiRect::new(x + w - 188.0, y + 6.0, 188.0, 26.0),
            &[
                ("5m", mins == 5, SettingsAction::SetSleepAfterMinutes(5)),
                ("10m", mins == 10, SettingsAction::SetSleepAfterMinutes(10)),
                ("30m", mins == 30, SettingsAction::SetSleepAfterMinutes(30)),
                ("Never", mins == 0, SettingsAction::SetSleepAfterMinutes(0)),
            ],
            clip,
        );
        y += 42.0;
        y = self.rule(x, y, w, clip);

        // Language
        self.text(FontKind::Semibold, "Language", x, y + 16.0, 12.0, rgb(MUTED), clip);
        y += 26.0;
        let lang = model.config.transcription.language.to_ascii_lowercase();
        let langs = [
            ("Auto-detect", "auto", lang.is_empty() || lang == "auto"),
            ("English", "en", lang == "en"),
            ("Vietnamese", "vi", lang == "vi"),
            ("Chinese", "zh", lang == "zh"),
            ("Japanese", "ja", lang == "ja"),
            ("Korean", "ko", lang == "ko"),
        ];
        let cols = 3;
        let gap = 6.0;
        let cell_w = (w - gap * (cols as f32 - 1.0)) / cols as f32;
        for (i, &(label, code, active)) in langs.iter().enumerate() {
            let r = i / cols;
            let c = i % cols;
            let rx = x + c as f32 * (cell_w + gap);
            let ry = y + r as f32 * 32.0;
            self.draw_button(
                alloc_id(),
                UiRect::new(rx, ry, cell_w, 26.0),
                label,
                if active { ButtonStyle::Selected } else { ButtonStyle::Secondary },
                SettingsAction::SetLanguage(code.to_string()),
                true,
                clip,
            );
        }

        y + 68.0
    }

    fn render_appearance(
        &mut self,
        model: &SettingsModel,
        start_y: f32,
        clip: Option<(f32, f32)>,
        alloc_id: &mut impl FnMut() -> u32,
    ) -> f32 {
        let x = CONTENT_X_DIP + CONTENT_PAD_X;
        let w = CONTENT_W_DIP - CONTENT_PAD_X * 2.0;
        let mut y = start_y;

        self.text(FontKind::Semibold, "Finish", x, y + 14.0, 12.0, rgb(MUTED), clip);
        y += 24.0;

        let gap = 10.0;
        let tile_w = (w - gap * 2.0) / 3.0;
        let tile_h = 98.0;
        let styles = [
            (PillStyle::FieldAluminum, "Field Aluminum"),
            (PillStyle::FieldCarbon, "Field Carbon"),
            (PillStyle::Monolith, "Monolith"),
        ];
        for (i, (style, name)) in styles.iter().enumerate() {
            let id = alloc_id();
            let cx = x + i as f32 * (tile_w + gap);
            let rect = UiRect::new(cx, y, tile_w, tile_h);
            let selected = model.config.pill.style == *style;
            let hovered = self.hovered_id == Some(id);
            let bg = if selected { rgb(SURFACE) } else if hovered { rgb((26, 26, 29)) } else { rgb((23, 23, 25)) };
            let border = if selected { rgb(PAPER) } else if hovered { rgb(BORDER) } else { rgb(HAIRLINE) };
            self.fill_round_clipped(rect.x, rect.y, rect.w, rect.h, 8.0, bg, clip);
            self.stroke_round_clipped(
                rect.x,
                rect.y,
                rect.w,
                rect.h,
                8.0,
                if selected { 1.25 } else { 1.0 },
                border,
                clip,
            );

            self.draw_pill_swatch(*style, cx + tile_w * 0.5, y + 36.0, clip);
            let kind = if selected { FontKind::Semibold } else { FontKind::Regular };
            let tw = self.measure_dip(kind, name, 12.0);
            self.text(
                kind,
                name,
                cx + (tile_w - tw) * 0.5,
                y + 80.0,
                12.0,
                if selected { rgb(PAPER) } else { rgb(MUTED) },
                clip,
            );

            self.push_hit(id, rect, HitBehavior::Click(SettingsAction::SetPillStyle(*style)), true);
        }
        y += tile_h + 18.0;
        y = self.rule(x, y, w, clip);

        y = self.draw_toggle_row(
            alloc_id(),
            x,
            y,
            w,
            "Remember position",
            Some("Keep the pill where you drag it"),
            model.config.pill.remember_position,
            SettingsAction::ToggleRememberPosition,
            clip,
        );
        y = self.rule(x, y, w, clip);

        y += 8.0;
        self.draw_button(
            alloc_id(),
            UiRect::new(x, y, 108.0, 28.0),
            "Preview pill",
            ButtonStyle::Secondary,
            SettingsAction::PreviewPill,
            true,
            clip,
        );
        self.draw_button(
            alloc_id(),
            UiRect::new(x + 116.0, y, 118.0, 28.0),
            "Reset position",
            ButtonStyle::Secondary,
            SettingsAction::ResetPillPosition,
            true,
            clip,
        );

        y + 36.0
    }

    fn render_training(
        &mut self,
        model: &SettingsModel,
        start_y: f32,
        clip: Option<(f32, f32)>,
        alloc_id: &mut impl FnMut() -> u32,
    ) -> f32 {
        let x = CONTENT_X_DIP + CONTENT_PAD_X;
        let w = CONTENT_W_DIP - CONTENT_PAD_X * 2.0;
        let mut y = start_y;

        y = self.draw_toggle_row(
            alloc_id(),
            x,
            y,
            w,
            "Save clips locally",
            Some("Keep recordings for fine-tuning on this PC"),
            model.config.training.enabled,
            SettingsAction::ToggleTrainingEnabled,
            clip,
        );
        y = self.rule(x, y, w, clip);

        let stats = &model.training_stats;
        let dur_str = if stats.total_seconds >= 60.0 {
            format!("{:.1} min", stats.total_seconds / 60.0)
        } else {
            format!("{:.0} s", stats.total_seconds)
        };
        let summary = if stats.storage_full {
            format!(
                "Storage cap reached · {} verified · {} clean · {} review",
                stats.verified, stats.clean, stats.review
            )
        } else {
            format!(
                "{} verified  ·  {} clean  ·  {} review  ·  {}",
                stats.verified, stats.clean, stats.review, dur_str
            )
        };
        self.text(
            FontKind::Mono,
            &summary,
            x,
            y + 22.0,
            11.5,
            if stats.storage_full { rgb(STATUS_WARN) } else { rgb(MUTED) },
            clip,
        );
        y += 38.0;

        self.draw_button(
            alloc_id(),
            UiRect::new(x, y, 134.0, 28.0),
            "Review clips…",
            ButtonStyle::Secondary,
            SettingsAction::OpenTrainingReview,
            true,
            clip,
        );
        self.draw_button(
            alloc_id(),
            UiRect::new(x + 142.0, y, 114.0, 28.0),
            "Open folder",
            ButtonStyle::Secondary,
            SettingsAction::OpenTrainingFolder,
            true,
            clip,
        );
        y += 38.0;

        if let Some(ref last) = stats.last_clip {
            y = self.rule(x, y, w, clip);
            y += 8.0;
            self.draw_button(
                alloc_id(),
                UiRect::new(x, y, 134.0, 28.0),
                if last.user_flagged { "Last clip flagged" } else { "Flag last clip" },
                ButtonStyle::Secondary,
                SettingsAction::FlagLastClip,
                true,
                clip,
            );
            self.draw_button(
                alloc_id(),
                UiRect::new(x + 142.0, y, 114.0, 28.0),
                "Delete last",
                ButtonStyle::Danger,
                SettingsAction::DeleteLastClip,
                true,
                clip,
            );
            y += 36.0;
        }

        y
    }

    fn rule(&mut self, x: f32, y: f32, w: f32, clip: Option<(f32, f32)>) -> f32 {
        self.fill_rect_clipped(x, y + 4.0, w, 1.0, rgb(HAIRLINE), clip);
        y + 12.0
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_toggle_row(
        &mut self,
        id: u32,
        x: f32,
        y: f32,
        w: f32,
        title: &str,
        subtitle: Option<&str>,
        checked: bool,
        action: SettingsAction,
        clip: Option<(f32, f32)>,
    ) -> f32 {
        let row_h = if subtitle.is_some() { 44.0 } else { 36.0 };
        let hit_rect = UiRect::new(x - 6.0, y, w + 12.0, row_h);
        if self.hovered_id == Some(id) {
            self.fill_round_clipped(hit_rect.x, hit_rect.y, hit_rect.w, hit_rect.h, 6.0, rgba(HOVER, 0.7), clip);
        }
        if let Some(sub) = subtitle {
            self.text(FontKind::Regular, title, x, y + 18.0, 13.0, rgb(PAPER), clip);
            self.text(FontKind::Regular, sub, x, y + 34.0, 11.0, rgb(MUTED), clip);
        } else {
            self.text(FontKind::Regular, title, x, y + 22.0, 13.0, rgb(PAPER), clip);
        }

        // Tactile monochrome switch: warm paper on, dark graphite off.
        let sw = 34.0;
        let sh = 18.0;
        let sx = x + w - sw;
        let sy = y + (row_h - sh) * 0.5;
        let track = if checked { rgb(PAPER) } else { rgb(RAISED) };
        self.fill_round_clipped(sx, sy, sw, sh, sh * 0.5, track, clip);
        let thumb_cx = if checked { sx + sw - 9.0 } else { sx + 9.0 };
        let thumb = if checked { rgb(BG) } else { rgb(MUTED) };
        self.fill_circle_clipped(thumb_cx, sy + sh * 0.5, 6.2, thumb, clip);

        self.push_hit(id, hit_rect, HitBehavior::Click(action), true);
        y + row_h
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_choice_row(
        &mut self,
        id: u32,
        x: f32,
        y: f32,
        w: f32,
        label: &str,
        selected: bool,
        action: SettingsAction,
        clip: Option<(f32, f32)>,
    ) -> f32 {
        let row_h = 30.0;
        let rect = UiRect::new(x - 6.0, y, w + 12.0, row_h);
        let hovered = self.hovered_id == Some(id);
        if selected {
            self.fill_round_clipped(rect.x, rect.y, rect.w, rect.h, 6.0, rgb(SURFACE), clip);
        } else if hovered {
            self.fill_round_clipped(rect.x, rect.y, rect.w, rect.h, 6.0, rgba(HOVER, 0.7), clip);
        }

        let cy = y + row_h * 0.5;
        if selected {
            self.draw_check(x + 6.0, cy, rgb(PAPER), clip);
        }
        let kind = if selected { FontKind::Semibold } else { FontKind::Regular };
        let color = if selected || hovered { rgb(PAPER) } else { rgb(MUTED) };
        let shown = self.ellipsize_dip(kind, label, 12.5, (w - 26.0).max(40.0));
        self.text(kind, &shown, x + 22.0, cy + 4.5, 12.5, color, clip);

        self.push_hit(id, rect, HitBehavior::Click(action), true);
        y + row_h + 2.0
    }

    fn draw_segmented(
        &mut self,
        alloc_id: &mut impl FnMut() -> u32,
        rect: UiRect,
        options: &[(&str, bool, SettingsAction)],
        clip: Option<(f32, f32)>,
    ) {
        self.fill_round_clipped(rect.x, rect.y, rect.w, rect.h, 6.0, rgb(SURFACE), clip);

        let count = options.len().max(1) as f32;
        let inner_w = (rect.w - 4.0) / count;
        for (i, (label, active, action)) in options.iter().enumerate() {
            let id = alloc_id();
            let seg = UiRect::new(rect.x + 2.0 + i as f32 * inner_w, rect.y + 2.0, inner_w, rect.h - 4.0);
            let hovered = self.hovered_id == Some(id);
            if *active {
                self.fill_round_clipped(seg.x, seg.y, seg.w, seg.h, 4.5, rgb(RAISED), clip);
            } else if hovered {
                self.fill_round_clipped(seg.x, seg.y, seg.w, seg.h, 4.5, rgb(HOVER), clip);
            }
            let kind = if *active { FontKind::Semibold } else { FontKind::Regular };
            let color = if *active || hovered { rgb(PAPER) } else { rgb(MUTED) };
            let tw = self.measure_dip(kind, label, 11.5);
            let tx = seg.x + (seg.w - tw) * 0.5;
            let ty = seg.y + seg.h * 0.5 + 4.0;
            self.text(kind, label, tx, ty, 11.5, color, clip);
            self.push_hit(id, seg, HitBehavior::Click(action.clone()), true);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_slider(
        &mut self,
        id: u32,
        rect: UiRect,
        kind: SliderKind,
        value: f32,
        readout: &str,
        enabled: bool,
        clip: Option<(f32, f32)>,
    ) {
        let track_x = rect.x + 6.0;
        let track_w = (rect.w - 12.0).max(1.0);
        let cy = rect.y + rect.h * 0.5;
        let frac = kind.fraction_from_value(value);

        self.fill_round_clipped(track_x, cy - 1.5, track_w, 3.0, 1.5, rgb(RAISED), clip);
        let fill_color = if enabled { rgb(PAPER) } else { rgb(DIM) };
        let fill_w = (track_w * frac).max(3.0);
        self.fill_round_clipped(track_x, cy - 1.5, fill_w, 3.0, 1.5, fill_color, clip);

        let thumb_x = track_x + track_w * frac;
        let hovered = self.hovered_id == Some(id) || self.active_slider.is_some_and(|s| s.kind == kind);
        let r = if hovered { 6.2 } else { 5.2 };
        self.fill_circle_clipped(thumb_x, cy, r, if enabled { rgb(PAPER) } else { rgb(MUTED) }, clip);

        // Plain right-aligned monospace value (no box).
        let tw = self.measure_dip(FontKind::Mono, readout, 11.5);
        let right_edge = CONTENT_X_DIP + CONTENT_W_DIP - CONTENT_PAD_X;
        self.text(
            FontKind::Mono,
            readout,
            right_edge - tw,
            cy + 4.0,
            11.5,
            if enabled { rgb(MUTED) } else { rgb(DIM) },
            clip,
        );

        self.push_hit(id, rect, HitBehavior::Slider(kind), true);
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_button(
        &mut self,
        id: u32,
        rect: UiRect,
        label: &str,
        style: ButtonStyle,
        action: SettingsAction,
        scrollable: bool,
        clip: Option<(f32, f32)>,
    ) {
        let hovered = self.hovered_id == Some(id);
        let pressed = self.pressed_id == Some(id);
        let (bg, border, text_color, kind) = match style {
            ButtonStyle::Listening => (
                rgb(SURFACE),
                rgb(SIGNAL),
                rgb(SIGNAL),
                FontKind::Mono,
            ),
            ButtonStyle::Keycap => (
                if hovered { rgb(HOVER) } else { rgb(SURFACE) },
                if hovered { rgb(MUTED) } else { rgb(BORDER) },
                rgb(PAPER),
                FontKind::Mono,
            ),
            ButtonStyle::Selected => (
                rgb(RAISED),
                rgb(BORDER),
                rgb(PAPER),
                FontKind::Semibold,
            ),
            ButtonStyle::Secondary => (
                if pressed { rgb(PRESSED) } else if hovered { rgb(HOVER) } else { rgb(SURFACE) },
                rgb(BORDER),
                if hovered { rgb(PAPER) } else { rgb((210, 210, 206)) },
                FontKind::Regular,
            ),
            ButtonStyle::Danger => (
                if hovered { rgba(STATUS_ERR, 0.16) } else { rgb(SURFACE) },
                if hovered { rgba(STATUS_ERR, 0.5) } else { rgb(BORDER) },
                rgb(STATUS_ERR),
                FontKind::Regular,
            ),
            ButtonStyle::Plain => (
                if hovered { rgb(HOVER) } else { Color::TRANSPARENT },
                Color::TRANSPARENT,
                if hovered { rgb(PAPER) } else { rgb(MUTED) },
                FontKind::Regular,
            ),
        };

        if bg.alpha() > 0.001 {
            self.fill_round_clipped(rect.x, rect.y, rect.w, rect.h, 6.0, bg, clip);
        }
        if border.alpha() > 0.001 {
            self.stroke_round_clipped(rect.x, rect.y, rect.w, rect.h, 6.0, 1.0, border, clip);
        }
        let font_size = if matches!(style, ButtonStyle::Keycap | ButtonStyle::Listening) {
            11.5
        } else {
            12.0
        };
        let shown = self.ellipsize_dip(kind, label, font_size, (rect.w - 12.0).max(20.0));
        let tw = self.measure_dip(kind, &shown, font_size);
        let tx = rect.x + (rect.w - tw) * 0.5;
        let ty = rect.y + rect.h * 0.5 + 4.0;
        self.text(kind, &shown, tx, ty, font_size, text_color, clip);

        self.push_hit(id, rect, HitBehavior::Click(action), scrollable);
    }

    fn draw_link(
        &mut self,
        id: u32,
        rect: UiRect,
        label: &str,
        action: SettingsAction,
        scrollable: bool,
        clip: Option<(f32, f32)>,
    ) {
        let hovered = self.hovered_id == Some(id);
        if hovered {
            self.fill_round_clipped(rect.x, rect.y, rect.w, rect.h, 5.0, rgb(HOVER), clip);
        }
        self.text(
            FontKind::Regular,
            label,
            rect.x + 8.0,
            rect.y + 16.0,
            11.5,
            if hovered { rgb(PAPER) } else { rgb(MUTED) },
            clip,
        );
        self.push_hit(id, rect, HitBehavior::Click(action), scrollable);
    }

    fn draw_pill_swatch(&mut self, style: PillStyle, cx: f32, cy: f32, clip: Option<(f32, f32)>) {
        let body_w = 56.0;
        let body_h = 22.0;
        let bx = cx - body_w * 0.5 - 5.0;
        let by = cy - body_h * 0.5;

        // Real Echo pill: orange stop key poking out the right end.
        self.fill_round_clipped(bx + body_w - 11.0, by, 24.0, body_h, body_h * 0.5, rgb(SIGNAL), clip);

        let (casing, edge, has_oled) = match style {
            PillStyle::FieldAluminum => ((234, 232, 225), rgba((0, 0, 0), 0.22), true),
            PillStyle::FieldCarbon => ((36, 37, 42), rgba(PAPER, 0.16), true),
            PillStyle::Monolith => ((17, 17, 19), rgba(PAPER, 0.15), false),
        };
        self.fill_round_clipped(bx, by, body_w, body_h, body_h * 0.5, rgb(casing), clip);
        self.stroke_round_clipped(bx, by, body_w, body_h, body_h * 0.5, 1.0, edge, clip);

        if has_oled {
            self.fill_round_clipped(bx + 3.5, by + 3.5, body_w - 7.0, body_h - 7.0, 7.5, rgb((11, 12, 15)), clip);
        }
        let heights = [3.5, 7.0, 11.0, 8.0, 11.5, 6.5, 3.5];
        let start_x = bx + body_w * 0.5 - (heights.len() as f32 * 4.2 - 2.0) * 0.5;
        let bar_color = rgb((242, 240, 232));
        for (i, &bh) in heights.iter().enumerate() {
            self.fill_round_clipped(
                start_x + i as f32 * 4.2,
                cy - bh * 0.5,
                2.0,
                bh,
                1.0,
                bar_color,
                clip,
            );
        }
    }

    fn draw_check(&mut self, cx: f32, cy: f32, color: Color, clip: Option<(f32, f32)>) {
        let s = self.scale;
        if let Some((min_y, max_y)) = clip {
            if (cy + 5.0) * s <= min_y || (cy - 5.0) * s >= max_y {
                return;
            }
        }
        let mut pb = PathBuilder::new();
        pb.move_to((cx - 3.8) * s, (cy + 0.2) * s);
        pb.line_to((cx - 1.0) * s, (cy + 3.0) * s);
        pb.line_to((cx + 4.2) * s, (cy - 2.8) * s);
        if let Some(path) = pb.finish() {
            let mut paint = Paint::default();
            paint.set_color(color);
            paint.anti_alias = true;
            let stroke = Stroke {
                width: 1.5 * s,
                line_cap: LineCap::Round,
                line_join: LineJoin::Round,
                ..Stroke::default()
            };
            self.pixmap.stroke_path(&path, &paint, &stroke, Transform::identity(), None);
        }
    }

    fn draw_close_x(&mut self, cx: f32, cy: f32, half: f32, width: f32, color: Color) {
        let s = self.scale;
        let mut pb = PathBuilder::new();
        pb.move_to((cx - half) * s, (cy - half) * s);
        pb.line_to((cx + half) * s, (cy + half) * s);
        pb.move_to((cx + half) * s, (cy - half) * s);
        pb.line_to((cx - half) * s, (cy + half) * s);
        if let Some(path) = pb.finish() {
            let mut paint = Paint::default();
            paint.set_color(color);
            paint.anti_alias = true;
            let stroke = Stroke {
                width: width * s,
                line_cap: LineCap::Round,
                ..Stroke::default()
            };
            self.pixmap.stroke_path(&path, &paint, &stroke, Transform::identity(), None);
        }
    }

    fn push_hit(&mut self, id: u32, rect: UiRect, behavior: HitBehavior, scrollable: bool) {
        self.hit_regions.push(HitRegion {
            id,
            rect,
            behavior,
            scrollable,
        });
    }

    fn measure_dip(&mut self, kind: FontKind, text: &str, size_dip: f32) -> f32 {
        self.fonts.measure(kind, text, size_dip * self.scale) / self.scale
    }

    fn ellipsize_dip(&mut self, kind: FontKind, text: &str, size_dip: f32, max_dip: f32) -> String {
        self.fonts
            .ellipsize(kind, text, size_dip * self.scale, max_dip * self.scale)
    }

    #[allow(clippy::too_many_arguments)]
    fn text(
        &mut self,
        kind: FontKind,
        text: &str,
        x_dip: f32,
        baseline_dip: f32,
        size_dip: f32,
        color: Color,
        clip: Option<(f32, f32)>,
    ) {
        let s = self.scale;
        self.fonts.draw_text(
            &mut self.pixmap,
            kind,
            text,
            x_dip * s,
            baseline_dip * s,
            size_dip * s,
            color,
            clip,
        );
    }

    fn fill_rect(&mut self, x: f32, y: f32, w: f32, h: f32, color: Color) {
        self.fill_rect_clipped(x, y, w, h, color, None);
    }

    fn fill_rect_clipped(
        &mut self,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        color: Color,
        clip: Option<(f32, f32)>,
    ) {
        let s = self.scale;
        let (mut y0, mut y1) = (y * s, (y + h) * s);
        if let Some((min_y, max_y)) = clip {
            y0 = y0.max(min_y);
            y1 = y1.min(max_y);
            if y1 <= y0 {
                return;
            }
        }
        if let Some(rect) = tiny_skia::Rect::from_xywh(x * s, y0, w * s, y1 - y0) {
            let mut paint = Paint::default();
            paint.set_color(color);
            self.pixmap.fill_rect(rect, &paint, Transform::identity(), None);
        }
    }

    fn stroke_rect(&mut self, x: f32, y: f32, w: f32, h: f32, stroke_w: f32, color: Color) {
        let s = self.scale;
        let mut pb = PathBuilder::new();
        if let Some(r) = tiny_skia::Rect::from_xywh(x * s, y * s, w * s, h * s) {
            pb.push_rect(r);
        }
        if let Some(path) = pb.finish() {
            let mut paint = Paint::default();
            paint.set_color(color);
            let stroke = Stroke {
                width: (stroke_w * s).max(1.0),
                ..Stroke::default()
            };
            self.pixmap.stroke_path(&path, &paint, &stroke, Transform::identity(), None);
        }
    }

    fn fill_round(&mut self, x: f32, y: f32, w: f32, h: f32, r: f32, color: Color) {
        self.fill_round_clipped(x, y, w, h, r, color, None);
    }

    #[allow(clippy::too_many_arguments)]
    fn fill_round_clipped(
        &mut self,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        r: f32,
        color: Color,
        clip: Option<(f32, f32)>,
    ) {
        let s = self.scale;
        if let Some((min_y, max_y)) = clip {
            if (y + h) * s <= min_y || y * s >= max_y {
                return;
            }
        }
        if let Some(path) = rounded_rect_path(x * s, y * s, w * s, h * s, r * s) {
            let mut paint = Paint::default();
            paint.set_color(color);
            paint.anti_alias = true;
            self.pixmap
                .fill_path(&path, &paint, FillRule::Winding, Transform::identity(), None);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn stroke_round_clipped(
        &mut self,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        r: f32,
        stroke_w: f32,
        color: Color,
        clip: Option<(f32, f32)>,
    ) {
        let s = self.scale;
        if let Some((min_y, max_y)) = clip {
            if (y + h) * s <= min_y || y * s >= max_y {
                return;
            }
        }
        if let Some(path) = rounded_rect_path(x * s, y * s, w * s, h * s, r * s) {
            let mut paint = Paint::default();
            paint.set_color(color);
            paint.anti_alias = true;
            let stroke = Stroke {
                width: (stroke_w * s).max(1.0),
                ..Stroke::default()
            };
            self.pixmap
                .stroke_path(&path, &paint, &stroke, Transform::identity(), None);
        }
    }

    fn fill_circle(&mut self, cx: f32, cy: f32, r: f32, color: Color) {
        self.fill_circle_clipped(cx, cy, r, color, None);
    }

    fn fill_circle_clipped(
        &mut self,
        cx: f32,
        cy: f32,
        r: f32,
        color: Color,
        clip: Option<(f32, f32)>,
    ) {
        let s = self.scale;
        if let Some((min_y, max_y)) = clip {
            if (cy + r) * s <= min_y || (cy - r) * s >= max_y {
                return;
            }
        }
        if let Some(path) = PathBuilder::from_circle(cx * s, cy * s, r * s) {
            let mut paint = Paint::default();
            paint.set_color(color);
            paint.anti_alias = true;
            self.pixmap
                .fill_path(&path, &paint, FillRule::Winding, Transform::identity(), None);
        }
    }
}

#[derive(Debug, Clone, Copy)]
enum ButtonStyle {
    Listening,
    Keycap,
    Selected,
    Secondary,
    Danger,
    Plain,
}

fn slider_action(kind: SliderKind, value: f32, commit: bool) -> SettingsAction {
    match kind {
        SliderKind::AutoStopSeconds => SettingsAction::SetAutoStopSeconds {
            seconds: value,
            commit,
        },
        SliderKind::SoundVolume => SettingsAction::SetSoundVolume {
            volume: value,
            commit,
        },
        SliderKind::SilenceThreshold => SettingsAction::SetSilenceThreshold {
            threshold: value,
            commit,
        },
    }
}

fn alloc_pixmap(scale: f32) -> Pixmap {
    Pixmap::new((WINDOW_W_DIP * scale).round() as u32, (WINDOW_H_DIP * scale).round() as u32)
        .expect("allocate settings pixmap")
}

fn rgb((r, g, b): Rgb) -> Color {
    Color::from_rgba8(r, g, b, 255)
}

fn rgba((r, g, b): Rgb, a: f32) -> Color {
    Color::from_rgba8(r, g, b, (a.clamp(0.0, 1.0) * 255.0).round() as u8)
}

/// Convert a Win32 virtual key + modifier state into an Echo hotkey spec (e.g. `"Ctrl+Shift+Space"`).
pub fn format_hotkey_capture(
    vk: u32,
    ctrl: bool,
    shift: bool,
    alt: bool,
    win: bool,
) -> Option<String> {
    if !(ctrl || shift || alt || win) {
        return None;
    }
    let key = match vk {
        0x20 => "Space".to_string(),
        0x0D => "Enter".to_string(),
        0x09 => "Tab".to_string(),
        0x08 => "Backspace".to_string(),
        0x2D => "Insert".to_string(),
        0x2E => "Delete".to_string(),
        0x24 => "Home".to_string(),
        0x23 => "End".to_string(),
        0x21 => "PageUp".to_string(),
        0x22 => "PageDown".to_string(),
        0x26 => "Up".to_string(),
        0x28 => "Down".to_string(),
        0x25 => "Left".to_string(),
        0x27 => "Right".to_string(),
        0xC0 => "`".to_string(),
        0x14 => "CapsLock".to_string(),
        0x13 => "Pause".to_string(),
        0x30..=0x39 | 0x41..=0x5A => ((vk as u8) as char).to_string(),
        0x70..=0x87 => format!("F{}", vk - 0x70 + 1),
        _ => return None,
    };
    let mut parts = Vec::with_capacity(5);
    if ctrl {
        parts.push("Ctrl");
    }
    if shift {
        parts.push("Shift");
    }
    if alt {
        parts.push("Alt");
    }
    if win {
        parts.push("Win");
    }
    parts.push(&key);
    Some(parts.join("+"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::training::{LastClip, Quality};

    fn sample_model() -> SettingsModel {
        SettingsModel {
            config: EchoConfig::default(),
            provider_name: "Qwen3-ASR 1.7B".to_string(),
            status_label: "Ready".to_string(),
            status_tone: StatusTone::Ready,
            hotkey_error: None,
            devices: vec![
                AudioDevice {
                    id: "{mic-1}".into(),
                    name: "Microphone (Blue Yeti Stereo)".into(),
                },
                AudioDevice {
                    id: "{mic-2}".into(),
                    name: "Microphone Array (Realtek High Definition Audio)".into(),
                },
            ],
            models: vec![PathBuf::from(r"D:\Echo\models\Qwen3-ASR 1.7B")],
            training_stats: TrainingStats {
                verified: 12,
                clean: 34,
                review: 3,
                total_seconds: 185.0,
                storage_full: false,
                last_clip: Some(LastClip {
                    id: "c1".into(),
                    text: "test".into(),
                    quality: Quality::Clean,
                    user_flagged: false,
                }),
            },
        }
    }

    #[test]
    fn renders_all_tabs_and_routes_tab_clicks_and_toggles() {
        let model = sample_model();
        let mut view = SettingsView::new(1.5);

        for tab in SettingsTab::ALL {
            view.set_tab(tab);
            view.render(&model);
            let data = view.pixmap().data();
            assert!(data.as_chunks::<4>().0.iter().any(|px| px[0] > 40 || px[1] > 40), "{tab:?}");
            assert!(!view.hit_regions.is_empty(), "{tab:?} should register hit targets");
            if let Ok(dir) = std::env::var("ECHO_SETTINGS_PREVIEW_DIR") {
                let _ = std::fs::create_dir_all(&dir);
                let path = std::path::Path::new(&dir).join(format!("tab_{:?}.png", tab));
                view.pixmap().save_png(path).unwrap();
            }
        }

        // Click Auto-Stop toggle on General tab.
        view.set_tab(SettingsTab::General);
        view.render(&model);
        let toggle = view
            .hit_regions
            .iter()
            .find(|r| matches!(r.behavior, HitBehavior::Click(SettingsAction::ToggleAutoStop)))
            .expect("auto-stop toggle must be present")
            .rect;
        let cx = toggle.x + toggle.w * 0.5;
        let cy = toggle.y + toggle.h * 0.5;
        let (_, down_act) = view.on_mouse_down(cx, cy);
        assert!(down_act.is_none());
        let (_, up_act) = view.on_mouse_up(cx, cy);
        assert_eq!(up_act, Some(SettingsAction::ToggleAutoStop));

        // Drag Auto-Stop slider across its range.
        let slider = view
            .hit_regions
            .iter()
            .find(|r| matches!(r.behavior, HitBehavior::Slider(SliderKind::AutoStopSeconds)))
            .expect("auto-stop slider must be present")
            .rect;
        let (_, drag_start) = view.on_mouse_down(slider.x + 6.0, slider.y + slider.h * 0.5);
        assert_eq!(
            drag_start,
            Some(SettingsAction::SetAutoStopSeconds {
                seconds: 3.0,
                commit: false,
            })
        );
        let (_, drag_end) =
            view.on_mouse_up(slider.x + slider.w - 6.0, slider.y + slider.h * 0.5);
        assert_eq!(
            drag_end,
            Some(SettingsAction::SetAutoStopSeconds {
                seconds: 15.0,
                commit: true,
            })
        );

        // Clicking a sidebar tab switches directly without emitting a controller action.
        let mic_tab = view
            .hit_regions
            .iter()
            .find(|r| matches!(r.behavior, HitBehavior::SelectTab(SettingsTab::Microphone)))
            .unwrap()
            .rect;
        view.on_mouse_down(mic_tab.x + 10.0, mic_tab.y + 10.0);
        let (changed, act) = view.on_mouse_up(mic_tab.x + 10.0, mic_tab.y + 10.0);
        assert!(changed && act.is_none());
        assert_eq!(view.tab, SettingsTab::Microphone);
    }

    #[test]
    fn hotkey_capture_formats_valid_combos_and_rejects_bare_keys() {
        assert_eq!(format_hotkey_capture(0x20, true, true, false, false).as_deref(), Some("Ctrl+Shift+Space"));
        assert_eq!(format_hotkey_capture(0x77, false, false, true, false).as_deref(), Some("Alt+F8"));
        assert_eq!(format_hotkey_capture(0x44, true, false, true, false).as_deref(), Some("Ctrl+Alt+D"));
        assert_eq!(format_hotkey_capture(0x20, false, false, false, false), None);
        assert_eq!(format_hotkey_capture(0x11, true, false, false, false), None);
    }
}
