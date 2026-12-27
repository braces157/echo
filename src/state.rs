use std::time::Instant;

pub const BAR_COUNT: usize = 11;

/// Size of the only text the pill ever shows (error labels).
pub const LABEL_SIZE_DIP: f32 = 11.0;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PillPhase {
    Hidden,
    Starting,
    Listening,
    Processing,
    Success,
    Error { message: String, can_retry: bool },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HitZone {
    None,
    CancelButton,
    StopButton,
    RetryButton,
    Body,
}

#[derive(Debug, Clone)]
pub struct PillSnapshot {
    pub phase: PillPhase,
    pub body_width: f32,
    pub target_width: f32,
    pub opacity: f32,
    pub slide_y: f32,
    pub bars: [f32; BAR_COUNT],
    pub reel_angle: f32,
    pub phase_elapsed: f32,
    pub check_progress: f32,
    /// How far each key sticks out past the body, in DIPs.
    pub cancel_key: f32,
    pub action_key: f32,
    /// 0 at rest, 1 under the pointer.
    pub cancel_glow: f32,
    pub action_glow: f32,
    /// What the right-hand key does, remembered while it slides away.
    pub action_face: HitZone,
}

/// A spring-loaded key at one end of the pill.
#[derive(Debug, Clone, Copy, Default)]
struct Key {
    out: f32,
    speed: f32,
    glow: f32,
}

impl Key {
    /// `touch` is `None` while the key is folded away, otherwise (hovered, held).
    fn step(&mut self, touch: Option<(bool, bool)>, reach: f32, dt: f32) {
        const SUBSTEP: f32 = 0.004;

        let (target, glow, held) = match touch {
            None => (0.0, 0.0, false),
            Some((_, true)) => (reach - PillStateMachine::KEY_PRESS_DIP, 1.0, true),
            Some((true, false)) => (reach + PillStateMachine::KEY_LEAN_DIP, 1.0, false),
            Some((false, false)) => (reach, 0.0, false),
        };
        // Stiff under a finger; loose enough to overshoot a touch when it moves by itself.
        let (stiffness, damping) = if held { (3_000.0, 88.0) } else { (1_100.0, 42.0) };

        let steps = (dt / SUBSTEP).ceil().max(1.0);
        let h = dt / steps;
        for _ in 0..steps as u32 {
            self.speed += (stiffness * (target - self.out) - damping * self.speed) * h;
            self.out += self.speed * h;
            if self.out < 0.0 {
                // Bottomed out inside the body.
                self.out = 0.0;
                self.speed = 0.0;
            }
        }
        self.glow += (glow - self.glow) * (1.0 - (-26.0 * dt).exp());

        let settled = (target - self.out).abs() < 0.03
            && self.speed.abs() < 1.0
            && (glow - self.glow).abs() < 0.01;
        if settled {
            self.out = target;
            self.speed = 0.0;
            self.glow = glow;
        }
    }
}

/// Seconds a notice stays up: long enough to read, and no longer.
fn time_to_read(message: &str) -> f32 {
    1.0 + 0.05 * message.chars().count() as f32
}

/// The left-hand key throws the recording away for as long as there is one, which includes
/// one that failed and could still be retried.
fn cancel_zone(phase: &PillPhase) -> Option<HitZone> {
    matches!(
        phase,
        PillPhase::Starting
            | PillPhase::Listening
            | PillPhase::Processing
            | PillPhase::Error { can_retry: true, .. }
    )
    .then_some(HitZone::CancelButton)
}

/// The right-hand key is always the next thing to do. It only comes out once the
/// microphone is live, so seeing it means Echo can hear you.
fn action_zone(phase: &PillPhase) -> Option<HitZone> {
    match phase {
        PillPhase::Listening => Some(HitZone::StopButton),
        PillPhase::Error { can_retry: true, .. } => Some(HitZone::RetryButton),
        _ => None,
    }
}

pub struct PillStateMachine {
    pub phase: PillPhase,
    pub request_id: u64,
    pub body_width: f32,
    pub target_width: f32,
    pub opacity: f32,
    pub slide_y: f32,
    pub bars: [f32; BAR_COUNT],
    pub level: f32,
    pub reel_angle: f32,
    pub anim_time: f32,
    pub phase_started_at: Instant,
    pub hovered: HitZone,
    pub pressed: HitZone,
    pub check_progress: f32,
    pub dismissing: bool,
    pub last_tick: Instant,
    cancel_key: Key,
    action_key: Key,
    action_face: HitZone,
}

impl PillStateMachine {
    pub const PILL_HEIGHT_DIP: f32 = 26.0;
    /// Body widths. The keys stick out past these on either side.
    pub const RECORDER_WIDTH_DIP: f32 = 64.0;
    pub const SUCCESS_WIDTH_DIP: f32 = 48.0;
    pub const MAX_BODY_WIDTH_DIP: f32 = 176.0;
    /// How far a key sticks out when it is ready to be pressed.
    pub const CANCEL_KEY_DIP: f32 = 16.0;
    pub const ACTION_KEY_DIP: f32 = 19.0;
    /// Travel when pressed, and how far a key leans out to meet the pointer.
    pub const KEY_PRESS_DIP: f32 = 3.2;
    pub const KEY_LEAN_DIP: f32 = 0.8;
    /// Bezel between the body's edge and the display set into it.
    pub const DISPLAY_INSET_DIP: f32 = 4.2;
    /// Transparent margin around the pill that holds the drop shadow.
    pub const SHADOW_PAD_DIP: f32 = 16.0;
    /// Window space kept free on both sides for a key at the peak of its bounce.
    const KEY_ROOM_DIP: f32 = 22.0;
    /// Body width and offset the pill grows from when it first appears.
    const ENTRY_WIDTH_DIP: f32 = 56.0;
    const ENTRY_SLIDE_DIP: f32 = 6.0;
    /// Visible from the very first frame, so the shortcut always feels instant.
    const ENTRY_OPACITY: f32 = 0.3;

    pub fn new() -> Self {
        let now = Instant::now();
        Self {
            phase: PillPhase::Hidden,
            request_id: 0,
            body_width: Self::ENTRY_WIDTH_DIP,
            target_width: Self::RECORDER_WIDTH_DIP,
            opacity: 0.0,
            slide_y: Self::ENTRY_SLIDE_DIP,
            bars: [0.0; BAR_COUNT],
            level: 0.0,
            reel_angle: 0.0,
            anim_time: 0.0,
            phase_started_at: now,
            hovered: HitZone::None,
            pressed: HitZone::None,
            check_progress: 0.0,
            dismissing: false,
            last_tick: now,
            cancel_key: Key::default(),
            action_key: Key::default(),
            action_face: HitZone::StopButton,
        }
    }

    #[cfg(test)]
    pub fn is_visible(&self) -> bool {
        self.phase != PillPhase::Hidden || self.opacity > 0.01
    }

    pub fn is_active_session(&self) -> bool {
        matches!(
            self.phase,
            PillPhase::Starting | PillPhase::Listening | PillPhase::Processing
        )
    }

    pub fn begin_starting(&mut self, request_id: u64) {
        let now = Instant::now();
        self.request_id = request_id;
        self.phase = PillPhase::Starting;
        self.target_width = Self::RECORDER_WIDTH_DIP;
        if self.opacity < 0.05 {
            self.body_width = Self::ENTRY_WIDTH_DIP;
            self.slide_y = Self::ENTRY_SLIDE_DIP;
            self.opacity = Self::ENTRY_OPACITY;
            self.cancel_key = Key::default();
            self.action_key = Key::default();
        }
        self.dismissing = false;
        self.check_progress = 0.0;
        self.hovered = HitZone::None;
        self.pressed = HitZone::None;
        self.phase_started_at = now;
        self.last_tick = now;
    }

    pub fn enter_listening(&mut self) {
        let now = Instant::now();
        self.phase = PillPhase::Listening;
        self.target_width = Self::RECORDER_WIDTH_DIP;
        self.dismissing = false;
        self.phase_started_at = now;
    }

    pub fn enter_processing(&mut self) {
        let now = Instant::now();
        self.phase = PillPhase::Processing;
        self.target_width = Self::RECORDER_WIDTH_DIP;
        self.dismissing = false;
        self.hovered = HitZone::None;
        self.pressed = HitZone::None;
        self.phase_started_at = now;
    }

    pub fn enter_success(&mut self) {
        let now = Instant::now();
        self.phase = PillPhase::Success;
        self.target_width = Self::SUCCESS_WIDTH_DIP;
        self.check_progress = 0.0;
        self.dismissing = false;
        self.hovered = HitZone::None;
        self.pressed = HitZone::None;
        self.phase_started_at = now;
    }

    pub fn enter_error(&mut self, message: impl Into<String>, can_retry: bool) {
        let now = Instant::now();
        let message = message.into();
        // Bezel plus breathing room at both ends of the label.
        let chrome = (Self::DISPLAY_INSET_DIP + 8.0) * 2.0;
        self.target_width = (estimate_label_width(&message) + chrome)
            .ceil()
            .clamp(Self::RECORDER_WIDTH_DIP, Self::MAX_BODY_WIDTH_DIP);
        self.phase = PillPhase::Error { message, can_retry };
        self.dismissing = false;
        self.hovered = HitZone::None;
        self.pressed = HitZone::None;
        self.phase_started_at = now;
    }

    pub fn begin_dismiss(&mut self) {
        self.dismissing = true;
        self.hovered = HitZone::None;
        self.pressed = HitZone::None;
    }

    pub fn force_hidden(&mut self) {
        self.phase = PillPhase::Hidden;
        self.opacity = 0.0;
        self.slide_y = Self::ENTRY_SLIDE_DIP;
        self.dismissing = false;
        self.hovered = HitZone::None;
        self.pressed = HitZone::None;
        self.bars = [0.0; BAR_COUNT];
        self.level = 0.0;
        self.cancel_key = Key::default();
        self.action_key = Key::default();
    }

    /// (hovered, held). Like any OS button, a held key pops back out if the pointer
    /// slides off it.
    fn touch(&self, zone: HitZone) -> (bool, bool) {
        let over = self.hovered == zone;
        (over, over && self.pressed == zone)
    }

    /// Advance animations by `dt` seconds using live audio levels.
    /// Returns `true` if the pill just finished hiding so the window can be hidden and timer stopped.
    pub fn tick(&mut self, now: Instant, target_bars: &[f32; BAR_COUNT], live_level: f32) -> bool {
        let dt = now
            .saturating_duration_since(self.last_tick)
            .as_secs_f32()
            .clamp(0.001, 0.05);
        self.last_tick = now;
        self.anim_time += dt;

        let phase_elapsed = now.saturating_duration_since(self.phase_started_at).as_secs_f32();

        // Auto-dismiss rules for terminal states
        match &self.phase {
            PillPhase::Success if !self.dismissing && phase_elapsed >= 0.58 => {
                self.dismissing = true;
            }
            PillPhase::Error { can_retry, message }
                if !self.dismissing
                    && self.hovered == HitZone::None
                    && phase_elapsed >= if *can_retry { 4.5 } else { time_to_read(message) } =>
            {
                self.dismissing = true;
            }
            _ => {}
        }

        // Smooth width spring/exponential ease
        let width_rate = 1.0 - (-18.0 * dt).exp();
        self.body_width += (self.target_width - self.body_width) * width_rate;
        // Settle exactly so the renderer can lock edges to the pixel grid.
        if (self.target_width - self.body_width).abs() < 0.25 {
            self.body_width = self.target_width;
        }

        // Keys fold away under the body whenever they have nothing to do.
        let shown = !self.dismissing;
        let cancel = cancel_zone(&self.phase).filter(|_| shown);
        let action = action_zone(&self.phase).filter(|_| shown);
        if let Some(face) = action {
            self.action_face = face;
        }
        let (cancel, action) = (cancel.map(|z| self.touch(z)), action.map(|z| self.touch(z)));
        self.cancel_key.step(cancel, Self::CANCEL_KEY_DIP, dt);
        self.action_key.step(action, Self::ACTION_KEY_DIP, dt);

        // Opacity & slide entrance/exit
        if self.dismissing || self.phase == PillPhase::Hidden {
            let fade_rate = 1.0 - (-22.0 * dt).exp();
            self.opacity += (0.0 - self.opacity) * fade_rate;
            self.slide_y += (5.0 - self.slide_y) * fade_rate;
            if self.opacity < 0.015 {
                self.force_hidden();
                return true;
            }
        } else {
            let enter_rate = 1.0 - (-20.0 * dt).exp();
            self.opacity += (1.0 - self.opacity) * enter_rate;
            self.slide_y += (0.0 - self.slide_y) * enter_rate;
            if self.opacity > 0.995 {
                self.opacity = 1.0;
            }
            if self.slide_y.abs() < 0.05 {
                self.slide_y = 0.0;
            }
        }

        // Audio bar smoothing (35ms attack, 140ms release)
        let attack = 1.0 - (-dt / 0.035).exp();
        let release = 1.0 - (-dt / 0.140).exp();

        match &self.phase {
            PillPhase::Listening => {
                for (bar, target) in self.bars.iter_mut().zip(target_bars) {
                    let target = target.clamp(0.0, 1.0);
                    let coeff = if target > *bar { attack } else { release };
                    *bar += (target - *bar) * coeff;
                }
                let coeff = if live_level > self.level { attack } else { release };
                self.level += (live_level.clamp(0.0, 1.0) - self.level) * coeff;
                // Motorized TP-7 micro-reel rotates steadily and speeds up slightly with voice energy
                self.reel_angle += dt * (2.2 + self.level * 2.8);
            }
            PillPhase::Processing => {
                for b in &mut self.bars {
                    *b *= 1.0 - release;
                }
                self.level *= 1.0 - release;
                self.reel_angle += dt * 1.1;
            }
            PillPhase::Starting => {
                for i in 0..BAR_COUNT {
                    let idle_wave = 0.08 + 0.06 * ((self.anim_time * 4.5 + i as f32 * 0.45).sin() * 0.5 + 0.5);
                    self.bars[i] += (idle_wave - self.bars[i]) * release;
                }
                self.level += (0.25 - self.level) * release;
            }
            PillPhase::Success => {
                self.check_progress = (self.check_progress + dt * 4.2).min(1.0);
                for b in &mut self.bars {
                    *b *= 1.0 - release;
                }
                self.level *= 1.0 - release;
            }
            _ => {
                for b in &mut self.bars {
                    *b *= 1.0 - release;
                }
                self.level *= 1.0 - release;
            }
        }

        false
    }

    pub fn snapshot(&self, now: Instant) -> PillSnapshot {
        let phase_elapsed = now
            .saturating_duration_since(self.phase_started_at)
            .as_secs_f32();

        PillSnapshot {
            phase: self.phase.clone(),
            body_width: self.body_width,
            target_width: self.target_width,
            opacity: self.opacity,
            slide_y: self.slide_y,
            bars: self.bars,
            reel_angle: self.reel_angle,
            phase_elapsed,
            check_progress: self.check_progress,
            cancel_key: self.cancel_key.out,
            action_key: self.action_key.out,
            cancel_glow: self.cancel_key.glow,
            action_glow: self.action_key.glow,
            action_face: self.action_face,
        }
    }

    pub fn window_logical_size() -> (f32, f32) {
        (
            Self::MAX_BODY_WIDTH_DIP + (Self::KEY_ROOM_DIP + Self::SHADOW_PAD_DIP) * 2.0,
            Self::PILL_HEIGHT_DIP + Self::SHADOW_PAD_DIP * 2.0,
        )
    }

    /// The body capsule (x, y, w, h) in window-local DIPs. It stays centred while the keys
    /// slide in and out from under its ends, so nothing shifts beneath the pointer.
    pub fn body_rect_in_window(body_width: f32, slide_y: f32) -> (f32, f32, f32, f32) {
        let (win_w, _) = Self::window_logical_size();
        let x = (win_w - body_width) * 0.5;
        let y = Self::SHADOW_PAD_DIP + slide_y;
        (x, y, body_width, Self::PILL_HEIGHT_DIP)
    }

    /// Hit-test a window-local DIP coordinate against the current interactive pill layout.
    ///
    /// Keys are tested where they rest, not where a press has pushed them: otherwise
    /// pressing one near its tip would slide it out from under the pointer and lose the click.
    pub fn hit_test(snapshot: &PillSnapshot, lx: f32, ly: f32) -> HitZone {
        if snapshot.opacity < 0.1 || snapshot.phase == PillPhase::Hidden {
            return HitZone::None;
        }
        let (px, py, pw, ph) = Self::body_rect_in_window(snapshot.body_width, snapshot.slide_y);
        let r = ph * 0.5;
        // Signed distance to a capsule of the pill's height spanning left..right.
        let distance = |left: f32, right: f32| {
            let dx = lx - lx.clamp(left + r, right - r);
            dx.hypot(ly - (py + r)) - r
        };

        let cancel = cancel_zone(&snapshot.phase);
        let action = action_zone(&snapshot.phase);
        let reach = |key: Option<HitZone>, dip: f32| key.map_or(0.0, |_| dip + Self::KEY_LEAN_DIP);
        let left = px - reach(cancel, Self::CANCEL_KEY_DIP);
        let right = px + pw + reach(action, Self::ACTION_KEY_DIP);
        if distance(left, right) > 0.0 {
            return HitZone::None;
        }

        // Everything past the display belongs to the key at that end, bezel included.
        let past_display = distance(px, px + pw) > -Self::DISPLAY_INSET_DIP;
        if past_display && lx < px + r {
            cancel.unwrap_or(HitZone::Body)
        } else if past_display && lx > px + pw - r {
            action.unwrap_or(HitZone::Body)
        } else {
            HitZone::Body
        }
    }
}

/// Approximate Segoe UI Semibold advance at `LABEL_SIZE_DIP`, so the state machine
/// can size the capsule without loading a font. The renderer ellipsizes any excess.
fn estimate_label_width(text: &str) -> f32 {
    let ems: f32 = text
        .chars()
        .map(|c| match c {
            'i' | 'j' | 'l' | 'I' | '.' | ',' | ':' | ';' | '\'' | '!' | '|' | ' ' => 0.28,
            'f' | 't' | 'r' | '(' | ')' | '-' => 0.38,
            'm' | 'w' => 0.83,
            'M' | 'W' => 0.95,
            c if c.is_uppercase() => 0.66,
            _ => 0.57,
        })
        .sum();
    ems * LABEL_SIZE_DIP
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn transitions_and_auto_dismisses_success() {
        let mut sm = PillStateMachine::new();
        assert!(!sm.is_visible());

        sm.begin_starting(1);
        sm.enter_listening();
        assert_eq!(sm.phase, PillPhase::Listening);

        let now = Instant::now();
        let bars = [0.6; BAR_COUNT];
        sm.tick(now + Duration::from_millis(16), &bars, 0.7);
        assert!(sm.opacity > 0.1);
        assert!(sm.level > 0.1);

        sm.enter_success();
        let mut t = now + Duration::from_millis(32);
        let mut hid = false;
        for _ in 0..80 {
            t += Duration::from_millis(16);
            if sm.tick(t, &[0.0; BAR_COUNT], 0.0) {
                hid = true;
                break;
            }
        }
        assert!(hid, "Success state should auto-dismiss back to Hidden");
        assert_eq!(sm.phase, PillPhase::Hidden);
    }

    /// Run every animation to rest. Returns the snapshot plus the body's left and right
    /// ends and vertical centre.
    fn settled(sm: &mut PillStateMachine) -> (PillSnapshot, f32, f32, f32) {
        let mut now = sm.last_tick;
        for _ in 0..30 {
            now += Duration::from_millis(16);
            sm.tick(now, &[0.0; BAR_COUNT], 0.0);
        }
        let snap = sm.snapshot(now);
        let (px, py, pw, ph) = PillStateMachine::body_rect_in_window(snap.body_width, snap.slide_y);
        (snap, px, px + pw, py + ph * 0.5)
    }

    fn listening() -> PillStateMachine {
        let mut sm = PillStateMachine::new();
        sm.begin_starting(1);
        sm.enter_listening();
        sm
    }

    #[test]
    fn hit_tests_listening_buttons() {
        let (snap, left, right, cy) = settled(&mut listening());
        let hit = |x: f32, y: f32| PillStateMachine::hit_test(&snap, x, y);

        assert_eq!(hit(left - 8.0, cy), HitZone::CancelButton);
        assert_eq!(hit(right + 9.0, cy), HitZone::StopButton);
        // The orange wraps round the body's shoulder, and the bezel gives way to it.
        assert_eq!(hit(right - 2.0, cy - 11.0), HitZone::StopButton);
        assert_eq!(hit(right - 2.0, cy), HitZone::StopButton);
        // The display itself drags the pill, right up to its top and bottom edges.
        assert_eq!(hit((left + right) * 0.5, cy), HitZone::Body);
        assert_eq!(hit((left + right) * 0.5, cy - 12.0), HitZone::Body);
        assert_eq!(hit(right + 24.0, cy), HitZone::None);
        assert_eq!(hit(1.0, 1.0), HitZone::None);
    }

    #[test]
    fn a_key_pressed_at_its_tip_stays_under_the_pointer() {
        let mut sm = listening();
        let (_, left, right, cy) = settled(&mut sm);
        for (zone, tip) in [
            (HitZone::StopButton, right + PillStateMachine::ACTION_KEY_DIP - 0.5),
            (HitZone::CancelButton, left - PillStateMachine::CANCEL_KEY_DIP + 0.5),
        ] {
            sm.hovered = zone;
            sm.pressed = zone;
            let (snap, ..) = settled(&mut sm);
            assert!(snap.action_key < 16.0 || snap.cancel_key < 13.0, "the key moved in");
            assert_eq!(PillStateMachine::hit_test(&snap, tip, cy), zone);
        }
    }

    #[test]
    fn hit_tests_processing_cancel_and_error_retry() {
        let mut sm = listening();
        sm.enter_processing();
        let (snap, left, right, cy) = settled(&mut sm);
        assert_eq!(PillStateMachine::hit_test(&snap, left - 8.0, cy), HitZone::CancelButton);
        assert_eq!(PillStateMachine::hit_test(&snap, right + 9.0, cy), HitZone::None);

        sm.enter_error("Server offline", true);
        let (snap, left, right, cy) = settled(&mut sm);
        assert_eq!(PillStateMachine::hit_test(&snap, right + 9.0, cy), HitZone::RetryButton);
        assert_eq!(PillStateMachine::hit_test(&snap, left - 8.0, cy), HitZone::CancelButton);
    }

    #[test]
    fn keys_come_out_only_when_they_can_be_used() {
        let mut sm = PillStateMachine::new();
        let out = |sm: &mut PillStateMachine| {
            let (snap, ..) = settled(sm);
            (snap.cancel_key > 0.0, snap.action_key > 0.0)
        };

        sm.begin_starting(1);
        assert_eq!(out(&mut sm), (true, false), "no stop key until the mic is live");
        sm.enter_listening();
        assert_eq!(out(&mut sm), (true, true));
        sm.enter_processing();
        assert_eq!(out(&mut sm), (true, false));
        sm.enter_error("Server offline", true);
        assert_eq!(out(&mut sm), (true, true), "the recording can still be retried or dropped");
        sm.enter_error("Didn't catch that", false);
        assert_eq!(out(&mut sm), (false, false));
    }

    #[test]
    fn a_clicked_key_slides_straight_in() {
        // Releasing the mouse must not pop the key back out before it folds away.
        let mut sm = listening();
        settled(&mut sm);
        sm.hovered = HitZone::StopButton;
        sm.pressed = HitZone::StopButton;
        let (snap, ..) = settled(&mut sm);

        let mut last = snap.action_key;
        let mut now = sm.last_tick;
        sm.enter_processing();
        for _ in 0..40 {
            now += Duration::from_millis(8);
            sm.tick(now, &[0.0; BAR_COUNT], 0.0);
            let out = sm.snapshot(now).action_key;
            assert!(out <= last, "{out} after {last}");
            last = out;
        }
        assert_eq!(last, 0.0);
    }

    #[test]
    fn the_window_has_room_for_every_key_at_full_bounce() {
        let mut sm = listening();
        let (_, left, right, _) = settled(&mut sm);
        let (win_w, win_h) = PillStateMachine::window_logical_size();
        let margin = (win_w - PillStateMachine::MAX_BODY_WIDTH_DIP) * 0.5;
        assert_eq!(left + right, win_w, "the body is centred");

        let mut sm = listening();
        let mut now = sm.last_tick;
        for _ in 0..60 {
            now += Duration::from_millis(8);
            sm.hovered = HitZone::StopButton;
            sm.tick(now, &[0.0; BAR_COUNT], 0.0);
            let reach = sm.snapshot(now).action_key;
            assert!(reach + PillStateMachine::SHADOW_PAD_DIP <= margin, "{reach}");
        }

        // Window placement and drag-to-save both assume this bottom margin.
        let (_, y, _, h) = PillStateMachine::body_rect_in_window(100.0, 0.0);
        assert_eq!(win_h - (y + h), PillStateMachine::SHADOW_PAD_DIP);
    }

    #[test]
    fn errors_stay_compact() {
        let mut sm = PillStateMachine::new();

        sm.enter_error("Server offline", true);
        assert!((86.0..=108.0).contains(&sm.target_width), "{}", sm.target_width);

        // The longest things Echo says still fit without being cut off.
        for message in ["Copied, press Ctrl+V", "Server didn't answer", "Ctrl+Shift+Space is taken"] {
            sm.enter_error(message, false);
            assert!(sm.target_width < PillStateMachine::MAX_BODY_WIDTH_DIP, "{message}");
        }

        sm.enter_error("x".repeat(200), true);
        assert_eq!(sm.target_width, PillStateMachine::MAX_BODY_WIDTH_DIP);
    }
}
