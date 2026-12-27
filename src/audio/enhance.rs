//! Real-time microphone enhancement for 16 kHz mono speech capture:
//! 1. 80 Hz 2nd-order Butterworth high-pass filter (removes DC offset, 50/60 Hz hum, rumble, pops).
//! 2. Adaptive STFT Decision-Directed Wiener spectral denoiser (attenuates steady fan/AC hiss
//!    without musical noise or clipping initial speech).
//! 3. Speech-aware automatic gain control (levels quiet or loud voices toward -18 dBFS without
//!    pumping background silence) and a C¹-smooth soft-knee peak limiter.

use crate::audio::TARGET_SAMPLE_RATE;
use std::f32::consts::PI;

const FFT_SIZE: usize = 256;
const HOP_SIZE: usize = FFT_SIZE / 2;
const BINS: usize = FFT_SIZE / 2 + 1;

/// Which stages of real-time microphone conditioning are enabled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EnhanceOptions {
    pub noise_suppression: bool,
    pub auto_gain: bool,
}

impl Default for EnhanceOptions {
    fn default() -> Self {
        Self {
            noise_suppression: true,
            auto_gain: true,
        }
    }
}

impl EnhanceOptions {
    pub fn is_active(self) -> bool {
        self.noise_suppression || self.auto_gain
    }
}

/// Real-time 16 kHz mono speech conditioner. Zero heap allocations in steady state.
pub struct MicEnhancer {
    options: EnhanceOptions,
    high_pass: HighPass80Hz,
    denoiser: Option<SpectralDenoiser>,
    agc: Option<SpeechAgc>,
    scratch: Vec<f32>,
}

impl MicEnhancer {
    pub fn new(options: EnhanceOptions) -> Self {
        Self {
            options,
            high_pass: HighPass80Hz::new(TARGET_SAMPLE_RATE as f64, 80.0),
            denoiser: options.noise_suppression.then(SpectralDenoiser::new),
            agc: options.auto_gain.then(SpeechAgc::new),
            scratch: Vec::with_capacity(512),
        }
    }

    /// Condition `input` samples into `out` (clearing `out` first).
    ///
    /// When `noise_suppression` is enabled, STFT overlap-add introduces an 8 ms (128-sample)
    /// framing delay; call [`Self::flush`] at the end of a recording to drain the remaining tail.
    pub fn process(&mut self, input: &[f32], out: &mut Vec<f32>) {
        out.clear();
        if !self.options.is_active() {
            out.extend(input.iter().map(|&s| sanitize(s)));
            return;
        }

        self.scratch.clear();
        self.scratch.reserve(input.len());
        for &s in input {
            self.scratch.push(self.high_pass.step(sanitize(s)));
        }

        if let Some(ref mut denoiser) = self.denoiser {
            denoiser.process(&self.scratch, out);
        } else {
            out.extend_from_slice(&self.scratch);
        }

        if let Some(ref mut agc) = self.agc {
            agc.process_in_place(out);
        }
    }

    /// Drain any buffered overlap-add samples at the end of a recording so final syllables
    /// are preserved with unity gain and exact sample count.
    pub fn flush(&mut self, out: &mut Vec<f32>) {
        out.clear();
        if let Some(ref mut denoiser) = self.denoiser {
            denoiser.flush(out);
            if let Some(ref mut agc) = self.agc {
                agc.process_in_place(out);
            }
        }
    }
}

#[inline]
fn sanitize(sample: f32) -> f32 {
    if sample.is_finite() {
        sample.clamp(-1.0, 1.0)
    } else {
        0.0
    }
}

/// 2nd-order Butterworth high-pass biquad (Direct Form II Transposed in f64 state for stability).
struct HighPass80Hz {
    b0: f64,
    b1: f64,
    b2: f64,
    a1: f64,
    a2: f64,
    z1: f64,
    z2: f64,
}

impl HighPass80Hz {
    fn new(sample_rate: f64, cutoff_hz: f64) -> Self {
        let w0 = 2.0 * std::f64::consts::PI * cutoff_hz / sample_rate;
        let cos_w0 = w0.cos();
        let sin_w0 = w0.sin();
        let alpha = sin_w0 / std::f64::consts::SQRT_2;
        let a0 = 1.0 + alpha;
        Self {
            b0: (1.0 + cos_w0) * 0.5 / a0,
            b1: -(1.0 + cos_w0) / a0,
            b2: (1.0 + cos_w0) * 0.5 / a0,
            a1: (-2.0 * cos_w0) / a0,
            a2: (1.0 - alpha) / a0,
            z1: 0.0,
            z2: 0.0,
        }
    }

    #[inline]
    fn step(&mut self, input: f32) -> f32 {
        let x = f64::from(input);
        let y = self.b0 * x + self.z1;
        self.z1 = self.b1 * x - self.a1 * y + self.z2;
        self.z2 = self.b2 * x - self.a2 * y;
        y as f32
    }
}

/// 50%-overlap sqrt-Hann STFT spectral noise suppressor using Minimum Statistics + MCRA noise
/// tracking and an Ephraim-Malah decision-directed Wiener filter with a safe attenuation floor.
struct SpectralDenoiser {
    window: [f32; FFT_SIZE],
    in_prev: [f32; HOP_SIZE],
    out_prev: [f32; HOP_SIZE],
    pending: [f32; HOP_SIZE],
    pending_len: usize,
    primed: bool,

    // Per-bin noise tracking and Wiener state
    smoothed: [f32; BINS],
    min_cur: [f32; BINS],
    min_prev: [f32; BINS],
    noise_psd: [f32; BINS],
    speech_prob: [f32; BINS],
    prev_clean_power: [f32; BINS],
    noise_frames: u32,
    sub_frames: u32,
    seeded: bool,

    // Reusable FFT scratch
    re: [f32; FFT_SIZE],
    im: [f32; FFT_SIZE],
    gains: [f32; BINS],
    smoothed_gains: [f32; BINS],
}

impl SpectralDenoiser {
    /// Frames per minimum-tracking sub-window (150 * 8 ms = 1.2 s; 2.4 s dual-window span).
    const SUB_WINDOW: u32 = 150;
    /// Frames louder than this broadband RMS (~-34 dBFS) are not trusted to seed or raise the
    /// noise floor, preventing suppression if the user talks softly or starts on sample 0.
    const NOISE_CEILING_RMS: f32 = 0.020;
    /// Decision-directed smoothing weight (suppresses musical noise while keeping fast onsets).
    const ALPHA_DD: f32 = 0.96;
    /// Mild Wiener oversubtraction factor.
    const OVERSUB: f32 = 1.25;
    /// Attenuation floor (-13.2 dB): cuts steady fan/AC hiss cleanly while keeping consonants intact.
    const GAIN_FLOOR: f32 = 0.22;

    fn new() -> Self {
        let mut window = [0.0f32; FFT_SIZE];
        for (n, slot) in window.iter_mut().enumerate() {
            *slot = (PI * (n as f32 + 0.5) / FFT_SIZE as f32).sin();
        }
        Self {
            window,
            in_prev: [0.0; HOP_SIZE],
            out_prev: [0.0; HOP_SIZE],
            pending: [0.0; HOP_SIZE],
            pending_len: 0,
            primed: false,
            smoothed: [0.0; BINS],
            min_cur: [f32::INFINITY; BINS],
            min_prev: [f32::INFINITY; BINS],
            noise_psd: [1e-12; BINS],
            speech_prob: [0.0; BINS],
            prev_clean_power: [0.0; BINS],
            noise_frames: 0,
            sub_frames: 0,
            seeded: false,
            re: [0.0; FFT_SIZE],
            im: [0.0; FFT_SIZE],
            gains: [1.0; BINS],
            smoothed_gains: [1.0; BINS],
        }
    }

    fn process(&mut self, input: &[f32], out: &mut Vec<f32>) {
        out.clear();
        let mut idx = 0;
        while idx < input.len() {
            let take = (HOP_SIZE - self.pending_len).min(input.len() - idx);
            self.pending[self.pending_len..self.pending_len + take]
                .copy_from_slice(&input[idx..idx + take]);
            self.pending_len += take;
            idx += take;

            if self.pending_len == HOP_SIZE {
                let hop = self.pending;
                self.pending_len = 0;
                self.process_hop(&hop, out, HOP_SIZE, true);
            }
        }
    }

    fn flush(&mut self, out: &mut Vec<f32>) {
        out.clear();
        let rem = self.pending_len;
        if rem == 0 && !self.primed {
            return;
        }
        if rem > 0 {
            self.pending[rem..HOP_SIZE].fill(0.0);
            let hop = self.pending;
            self.pending_len = 0;
            self.process_hop(&hop, out, HOP_SIZE, false);
        }
        let zeros = [0.0f32; HOP_SIZE];
        let emit = if rem > 0 { rem } else { HOP_SIZE };
        self.process_hop(&zeros, out, emit, false);
        self.primed = false;
        self.in_prev = [0.0; HOP_SIZE];
        self.out_prev = [0.0; HOP_SIZE];
    }

    fn process_hop(&mut self, hop: &[f32; HOP_SIZE], out: &mut Vec<f32>, emit_len: usize, adapt_noise: bool) {
        let mut energy = 0.0f32;
        for i in 0..HOP_SIZE {
            let a = self.in_prev[i];
            let b = hop[i];
            energy += b * b;
            self.re[i] = a * self.window[i];
            self.re[HOP_SIZE + i] = b * self.window[HOP_SIZE + i];
        }
        self.im.fill(0.0);
        let hop_rms = (energy / HOP_SIZE as f32).sqrt();

        fft_in_place(&mut self.re, &mut self.im, false);

        if adapt_noise {
            self.compute_wiener_gains(hop_rms);
        } else {
            // During end-of-recording flush, keep the last frame's gains so tails fade cleanly
            // without corrupting noise estimates with zero padding.
            self.smoothed_gains.copy_from_slice(&self.gains);
        }

        // Apply symmetric real gains to maintain exact Hermitian symmetry -> purely real IFFT.
        self.re[0] *= self.smoothed_gains[0];
        self.im[0] *= self.smoothed_gains[0];
        self.re[HOP_SIZE] *= self.smoothed_gains[HOP_SIZE];
        self.im[HOP_SIZE] *= self.smoothed_gains[HOP_SIZE];
        for k in 1..HOP_SIZE {
            let g = self.smoothed_gains[k];
            self.re[k] *= g;
            self.im[k] *= g;
            self.re[FFT_SIZE - k] *= g;
            self.im[FFT_SIZE - k] *= g;
        }

        fft_in_place(&mut self.re, &mut self.im, true);

        if self.primed {
            out.reserve(emit_len);
            for i in 0..emit_len {
                let sample = self.out_prev[i] + self.re[i] * self.window[i];
                out.push(sample);
            }
        }
        for i in 0..HOP_SIZE {
            self.out_prev[i] = self.re[HOP_SIZE + i] * self.window[HOP_SIZE + i];
        }
        self.in_prev = *hop;
        self.primed = true;
    }

    fn compute_wiener_gains(&mut self, hop_rms: f32) {
        let mut power = [0.0f32; BINS];
        for k in 0..BINS {
            power[k] = self.re[k] * self.re[k] + self.im[k] * self.im[k];
        }

        // Update smoothed power and dual-window minimum tracker.
        if !self.primed {
            self.smoothed = power;
            self.min_cur = power;
            self.min_prev = power;
        } else {
            for k in 0..BINS {
                self.smoothed[k] = 0.80 * self.smoothed[k] + 0.20 * power[k];
                if self.smoothed[k] < self.min_cur[k] {
                    self.min_cur[k] = self.smoothed[k];
                }
            }
        }
        self.sub_frames += 1;
        if self.sub_frames >= Self::SUB_WINDOW {
            self.sub_frames = 0;
            self.min_prev = self.min_cur;
            self.min_cur = self.smoothed;
        }

        // Update noise PSD estimate only on quiet / non-speech frames so speech is never absorbed.
        // During the first ~10 quiet frames (80 ms), compute an unbiased running mean of raw bin
        // powers so no single-frame chi-squared dip can permanently poison a frequency bin.
        const CALIBRATION_FRAMES: u32 = 10;
        let is_quiet_frame = hop_rms < Self::NOISE_CEILING_RMS;
        if is_quiet_frame {
            self.noise_frames = self.noise_frames.saturating_add(1);
            if self.noise_frames <= CALIBRATION_FRAMES {
                let n = self.noise_frames as f32;
                for k in 0..BINS {
                    let prev = if self.noise_frames == 1 { 0.0 } else { self.noise_psd[k] };
                    self.noise_psd[k] = (prev + (power[k] - prev) / n).max(1e-12);
                }
                if self.noise_frames == CALIBRATION_FRAMES {
                    self.smoothed = self.noise_psd;
                    self.min_cur = self.noise_psd;
                    self.min_prev = self.noise_psd;
                    self.sub_frames = 0;
                }
                self.seeded = true;
            }
        }

        if self.seeded && self.noise_frames > CALIBRATION_FRAMES {
            for k in 0..BINS {
                let s = self.smoothed[k];
                let p_min = self.min_cur[k].min(self.min_prev[k]).max(1e-12);

                // Always allow noise estimate to drop when the room becomes quieter.
                if s < self.noise_psd[k] {
                    self.noise_psd[k] = (0.90 * self.noise_psd[k] + 0.10 * s).max(1e-12);
                    self.speech_prob[k] *= 0.70;
                    continue;
                }

                // Never raise noise PSD on loud frames (active speech).
                if !is_quiet_frame {
                    self.speech_prob[k] = 1.0;
                    continue;
                }

                // Using smoothed power `s` (same mean as raw power, ~9x lower variance) gives
                // an unbiased noise floor on stationary noise while freezing cleanly on speech.
                let ratio = s / p_min;
                if ratio > 3.5 || s > self.noise_psd[k] * 3.0 {
                    self.speech_prob[k] = 1.0;
                } else {
                    self.speech_prob[k] *= 0.70;
                    let alpha_d = 0.90 + 0.10 * self.speech_prob[k];
                    self.noise_psd[k] =
                        (alpha_d * self.noise_psd[k] + (1.0 - alpha_d) * s).max(1e-12);
                }
            }
        }

        // Ephraim-Malah decision-directed Wiener gain.
        for k in 0..BINS {
            let p = power[k];
            if !self.seeded {
                self.gains[k] = 1.0;
                self.prev_clean_power[k] = p;
                continue;
            }
            let noise = self.noise_psd[k].max(1e-12);
            let gamma = (p / noise).min(1e6);
            let prior_prev = (self.prev_clean_power[k] / noise).min(1e6);
            let xi = (Self::ALPHA_DD * prior_prev
                + (1.0 - Self::ALPHA_DD) * (gamma - 1.0).max(0.0))
            .clamp(0.0, 1e6);
            let g = (xi / (xi + Self::OVERSUB)).clamp(Self::GAIN_FLOOR, 1.0);
            self.gains[k] = g;
            self.prev_clean_power[k] = g * g * p;
        }

        // Light 3-bin frequency smoothing suppresses isolated musical-noise pings.
        self.smoothed_gains[0] = self.gains[0];
        self.smoothed_gains[BINS - 1] = self.gains[BINS - 1];
        for k in 1..BINS - 1 {
            self.smoothed_gains[k] =
                (0.15 * self.gains[k - 1] + 0.70 * self.gains[k] + 0.15 * self.gains[k + 1])
                    .clamp(Self::GAIN_FLOOR, 1.0);
        }
    }
}

/// Speech-aware automatic volume leveler with soft-knee peak limiting.
///
/// Uses a dual-window minimum-RMS noise tracker so steady background fans/AC at any normal room
/// level are never misclassified as quiet speech and pumped up. Downward protection is always on.
struct SpeechAgc {
    current_gain: f32,
    target_gain: f32,
    noise_rms: f32,
    min_cur: f32,
    min_prev: f32,
    sub_blocks: u32,
    seeded: bool,
    speech_streak: u8,
}

impl SpeechAgc {
    /// Target active speech RMS (~ -18 dBFS), ideal for ASR and listening playback.
    const TARGET_RMS: f32 = 0.125;
    /// Gain limits: -12 dB to +15.6 dB.
    const MIN_GAIN: f32 = 0.25;
    const MAX_GAIN: f32 = 6.0;
    /// Never boost frames quieter than -48 dBFS (pure silence / self-noise).
    const SPEECH_MIN_RMS: f32 = 0.004;
    /// Ceiling for tracked room noise RMS (~ -40 dBFS); anything continuously louder is treated
    /// as speech or a very loud signal rather than background silence.
    const MAX_NOISE_RMS: f32 = 0.010;
    /// Sub-window length for minimum RMS tracking (100 * 8 ms = 0.8 s).
    const SUB_WINDOW: u32 = 100;

    fn new() -> Self {
        Self {
            current_gain: 1.0,
            target_gain: 1.0,
            noise_rms: 0.002,
            min_cur: f32::INFINITY,
            min_prev: f32::INFINITY,
            sub_blocks: 0,
            seeded: false,
            speech_streak: 0,
        }
    }

    fn process_in_place(&mut self, samples: &mut [f32]) {
        for block in samples.chunks_mut(HOP_SIZE) {
            if block.is_empty() {
                continue;
            }
            let (mut sum_sq, mut peak) = (0.0f32, 0.0f32);
            for &s in block.iter() {
                sum_sq += s * s;
                let a = s.abs();
                if a > peak {
                    peak = a;
                }
            }
            let frame_rms = (sum_sq / block.len() as f32).sqrt();
            let dt = block.len() as f32 / TARGET_SAMPLE_RATE as f32;

            // Dual-window minimum RMS adapts cleanly to quiet rooms and steady fans alike.
            if !self.seeded {
                self.seeded = true;
                self.min_cur = frame_rms;
                self.min_prev = frame_rms;
                self.noise_rms = frame_rms.min(Self::MAX_NOISE_RMS);
            } else {
                if frame_rms < self.min_cur {
                    self.min_cur = frame_rms;
                }
                self.sub_blocks += 1;
                if self.sub_blocks >= Self::SUB_WINDOW {
                    self.sub_blocks = 0;
                    self.min_prev = self.min_cur;
                    self.min_cur = frame_rms;
                }
                let tracked_floor = self.min_cur.min(self.min_prev).min(Self::MAX_NOISE_RMS);
                let rate = if tracked_floor < self.noise_rms { 0.04 } else { 0.40 };
                let c = 1.0 - (-dt / rate).exp();
                self.noise_rms += (tracked_floor - self.noise_rms) * c;
            }

            let out_rms = frame_rms * self.target_gain;
            let out_peak = peak * self.target_gain;
            let is_loud = out_rms > Self::TARGET_RMS * 1.15 || out_peak > 0.85;
            let is_speech = frame_rms > Self::SPEECH_MIN_RMS
                && frame_rms > self.noise_rms * 2.2;

            if is_loud {
                let desired = (Self::TARGET_RMS / frame_rms.max(1e-6))
                    .min(0.82 / peak.max(1e-6))
                    .clamp(Self::MIN_GAIN, Self::MAX_GAIN);
                if desired < self.target_gain {
                    let attack = 1.0 - (-dt / 0.025).exp();
                    self.target_gain += (desired - self.target_gain) * attack;
                }
            } else if is_speech {
                self.speech_streak = self.speech_streak.saturating_add(1);
                if self.speech_streak >= 3 && out_rms < Self::TARGET_RMS {
                    let desired = (Self::TARGET_RMS / frame_rms).clamp(Self::MIN_GAIN, Self::MAX_GAIN);
                    let release = 1.0 - (-dt / 0.12).exp();
                    self.target_gain += (desired - self.target_gain) * release;
                }
            } else {
                self.speech_streak = 0;
            }

            let start_gain = self.current_gain;
            let end_gain = self.target_gain;
            let inv_len = 1.0 / block.len() as f32;
            for (i, sample) in block.iter_mut().enumerate() {
                let t = (i + 1) as f32 * inv_len;
                let g = start_gain + (end_gain - start_gain) * t;
                *sample = soft_limit(*sample * g);
            }
            self.current_gain = end_gain;
        }
    }
}

/// C¹-smooth soft-knee limiter: linear below -1.9 dBFS, asymptotic ceiling at -0.35 dBFS.
#[inline]
fn soft_limit(x: f32) -> f32 {
    const KNEE: f32 = 0.80;
    const CEILING: f32 = 0.96;
    const HEADROOM: f32 = CEILING - KNEE;
    let abs = x.abs();
    if abs <= KNEE {
        x
    } else {
        let excess = (abs - KNEE) / HEADROOM;
        x.signum() * (KNEE + HEADROOM * excess.tanh())
    }
}

/// In-place iterative radix-2 Cooley-Tukey FFT/IFFT for power-of-two lengths (`FFT_SIZE`).
fn fft_in_place(re: &mut [f32; FFT_SIZE], im: &mut [f32; FFT_SIZE], inverse: bool) {
    let n = FFT_SIZE;
    // Bit-reversal permutation.
    let mut j = 0usize;
    for i in 1..n {
        let mut bit = n >> 1;
        while j & bit != 0 {
            j ^= bit;
            bit >>= 1;
        }
        j ^= bit;
        if i < j {
            re.swap(i, j);
            im.swap(i, j);
        }
    }

    let sign = if inverse { 1.0f32 } else { -1.0f32 };
    let mut len = 2usize;
    while len <= n {
        let half = len / 2;
        let angle = sign * 2.0 * PI / len as f32;
        let wlen_re = angle.cos();
        let wlen_im = angle.sin();
        let mut i = 0;
        while i < n {
            let (mut w_re, mut w_im) = (1.0f32, 0.0f32);
            for k in 0..half {
                let u_re = re[i + k];
                let u_im = im[i + k];
                let v_re = re[i + k + half] * w_re - im[i + k + half] * w_im;
                let v_im = re[i + k + half] * w_im + im[i + k + half] * w_re;
                re[i + k] = u_re + v_re;
                im[i + k] = u_im + v_im;
                re[i + k + half] = u_re - v_re;
                im[i + k + half] = u_im - v_im;
                let next_re = w_re * wlen_re - w_im * wlen_im;
                let next_im = w_re * wlen_im + w_im * wlen_re;
                w_re = next_re;
                w_im = next_im;
            }
            i += len;
        }
        len <<= 1;
    }

    if inverse {
        let inv_n = 1.0 / n as f32;
        for i in 0..n {
            re[i] *= inv_n;
            im[i] *= inv_n;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::voice::Voice;

    fn rms(samples: &[f32]) -> f32 {
        if samples.is_empty() {
            return 0.0;
        }
        (samples.iter().map(|s| s * s).sum::<f32>() / samples.len() as f32).sqrt()
    }

    fn sine(freq_hz: f32, amp: f32, len: usize) -> Vec<f32> {
        (0..len)
            .map(|i| amp * (2.0 * PI * freq_hz * i as f32 / TARGET_SAMPLE_RATE as f32).sin())
            .collect()
    }

    fn white_noise(amp: f32, len: usize, mut seed: u32) -> Vec<f32> {
        (0..len)
            .map(|_| {
                seed ^= seed << 13;
                seed ^= seed >> 17;
                seed ^= seed << 5;
                (seed as f32 / u32::MAX as f32 - 0.5) * 2.0 * amp * 3.0f32.sqrt()
            })
            .collect()
    }

    fn run_enhancer(options: EnhanceOptions, input: &[f32]) -> Vec<f32> {
        let mut enhancer = MicEnhancer::new(options);
        let mut out = Vec::with_capacity(input.len());
        let mut chunk_out = Vec::new();
        for chunk in input.chunks(160) {
            enhancer.process(chunk, &mut chunk_out);
            out.extend_from_slice(&chunk_out);
        }
        enhancer.flush(&mut chunk_out);
        out.extend_from_slice(&chunk_out);
        out
    }

    #[test]
    fn bypass_preserves_samples_exactly_and_sanitizes_non_finite() {
        let off = EnhanceOptions {
            noise_suppression: false,
            auto_gain: false,
        };
        let input = [0.0, 0.25, -0.5, 1.5, f32::NAN, f32::NEG_INFINITY];
        let out = run_enhancer(off, &input);
        assert_eq!(out, [0.0, 0.25, -0.5, 1.0, 0.0, 0.0]);
    }

    #[test]
    fn fft_roundtrip_is_accurate() {
        let mut re = [0.0f32; FFT_SIZE];
        let mut im = [0.0f32; FFT_SIZE];
        for (i, slot) in re.iter_mut().enumerate() {
            *slot = (i as f32 * 0.17).sin() + 0.4 * (i as f32 * 0.73).cos();
        }
        let expected = re;
        fft_in_place(&mut re, &mut im, false);
        fft_in_place(&mut re, &mut im, true);
        for i in 0..FFT_SIZE {
            assert!((re[i] - expected[i]).abs() < 1e-4, "re[{i}]: {} vs {}", re[i], expected[i]);
            assert!(im[i].abs() < 1e-4, "im[{i}]: {}", im[i]);
        }
    }

    #[test]
    fn stft_overlap_add_reconstructs_exact_length_and_unity_when_unseeded() {
        // Signal above NOISE_CEILING_RMS stays unseeded (unity gain), verifying exact COLA.
        for len in [0usize, 1, 50, 128, 150, 513] {
            let input = sine(440.0, 0.2, len);
            let mut denoiser = SpectralDenoiser::new();
            let mut out = Vec::new();
            let mut tmp = Vec::new();
            for chunk in input.chunks(97) {
                denoiser.process(chunk, &mut tmp);
                out.extend_from_slice(&tmp);
            }
            denoiser.flush(&mut tmp);
            out.extend_from_slice(&tmp);
            assert_eq!(out.len(), len, "exact sample count for len={len}");
            for (i, (&got, &want)) in out.iter().zip(&input).enumerate() {
                assert!((got - want).abs() < 1e-4, "len={len} at {i}: {got} vs {want}");
            }
        }
    }

    #[test]
    fn high_pass_removes_dc_and_low_hum_while_preserving_speech_band() {
        let mut hpf = HighPass80Hz::new(TARGET_SAMPLE_RATE as f64, 80.0);
        let dc_out: Vec<f32> = (0..4_000).map(|_| hpf.step(0.5)).collect();
        assert!(rms(&dc_out[2_000..]) < 1e-3, "DC not removed: {}", rms(&dc_out[2_000..]));

        let mut hpf_hum = HighPass80Hz::new(TARGET_SAMPLE_RATE as f64, 80.0);
        let hum = sine(40.0, 0.2, 8_000);
        let hum_out: Vec<f32> = hum.iter().map(|&s| hpf_hum.step(s)).collect();
        let hum_atten_db = 20.0 * (rms(&hum_out[4_000..]) / rms(&hum[4_000..])).log10();
        assert!(hum_atten_db < -10.0, "40 Hz hum attenuation only {hum_atten_db:.1} dB");

        let mut hpf_voice = HighPass80Hz::new(TARGET_SAMPLE_RATE as f64, 80.0);
        let voice = sine(500.0, 0.2, 8_000);
        let voice_out: Vec<f32> = voice.iter().map(|&s| hpf_voice.step(s)).collect();
        let voice_atten_db = 20.0 * (rms(&voice_out[4_000..]) / rms(&voice[4_000..])).log10();
        assert!(voice_atten_db > -0.3, "500 Hz speech lost {voice_atten_db:.2} dB");
    }

    #[test]
    fn spectral_denoiser_cuts_steady_fan_noise_and_keeps_speech_clear() {
        let opts = EnhanceOptions {
            noise_suppression: true,
            auto_gain: false,
        };
        // 1 s of steady fan noise (-40 dBFS), then 1 s of speech + fan noise, then 1 s of fan.
        let fan = white_noise(0.01, 48_000, 0x1234_5678);
        let mut mixed = fan.clone();
        let speech_tone = sine(420.0, 0.14, 16_000);
        for i in 0..16_000 {
            mixed[16_000 + i] += speech_tone[i];
        }

        let clean = run_enhancer(opts, &mixed);
        assert_eq!(clean.len(), mixed.len());

        // Steady fan segment (after initial ~200 ms convergence) should drop by >= 9 dB.
        let noise_before = rms(&mixed[8_000..16_000]);
        let noise_after = rms(&clean[8_000..16_000]);
        let noise_drop_db = 20.0 * (noise_after / noise_before).log10();
        assert!(noise_drop_db <= -9.0, "expected >= 9 dB fan reduction, got {noise_drop_db:.1} dB");

        // Speech energy should remain essentially intact (within 1.5 dB).
        let speech_before = rms(&mixed[18_000..30_000]);
        let speech_after = rms(&clean[18_000..30_000]);
        let speech_delta_db = 20.0 * (speech_after / speech_before).log10();
        assert!(speech_delta_db > -1.5, "speech attenuated by {speech_delta_db:.2} dB");

        // Post-speech fan segment should drop cleanly again.
        let tail_drop_db = 20.0 * (rms(&clean[38_000..46_000]) / rms(&mixed[38_000..46_000])).log10();
        assert!(tail_drop_db <= -9.0, "post-speech fan only dropped {tail_drop_db:.1} dB");
    }

    #[test]
    fn immediate_speech_at_start_is_never_suppressed() {
        let opts = EnhanceOptions {
            noise_suppression: true,
            auto_gain: false,
        };
        let speech = sine(350.0, 0.12, 8_000);
        let out = run_enhancer(opts, &speech);
        let delta_db = 20.0 * (rms(&out[320..]) / rms(&speech[320..])).log10();
        assert!(delta_db > -0.5, "immediate speech lost {delta_db:.2} dB");
    }

    #[test]
    fn agc_levels_quiet_and_loud_voices_without_pumping_noise_or_clipping() {
        let opts = EnhanceOptions {
            noise_suppression: false,
            auto_gain: true,
        };

        // Quiet speech (-32 dBFS) should be lifted toward -18 dBFS (~0.125 RMS).
        let quiet = sine(380.0, 0.035, 16_000);
        let lifted = run_enhancer(opts, &quiet);
        let lifted_rms = rms(&lifted[8_000..]);
        assert!(lifted_rms > 0.08 && lifted_rms < 0.16, "lifted RMS = {lifted_rms:.4}");

        // Very loud / clipping speech should be tamed below soft ceiling (0.96) without clipping.
        let loud = sine(380.0, 0.95, 16_000);
        let tamed = run_enhancer(opts, &loud);
        let max_peak = tamed.iter().map(|s| s.abs()).fold(0.0f32, f32::max);
        assert!(max_peak <= 0.961, "peak exceeded soft limiter ceiling: {max_peak}");
        let steady_rms = rms(&tamed[8_000..]);
        assert!(steady_rms < 0.20, "loud voice not leveled down: {steady_rms:.4}");

        // Pure room noise / silence must NOT be pumped upward by AGC.
        let fan = white_noise(0.008, 32_000, 0xCAFE_BABE);
        let fan_out = run_enhancer(opts, &fan);
        let ratio = rms(&fan_out[16_000..]) / rms(&fan[16_000..]);
        assert!(ratio < 1.15, "AGC pumped background noise by {ratio:.2}x");
    }

    #[test]
    fn full_pipeline_preserves_speech_and_silence_detection_for_voice() {
        let mut signal = white_noise(0.006, 16_000 * 8, 0x7777_1111);
        // 1.5 s quiet speech with realistic voice formants (350 + 1100 + 2200 Hz) starting at
        // t = 0.5 s, followed by 6 s of steady fan silence.
        let f1 = sine(350.0, 0.030, 24_000);
        let f2 = sine(1_100.0, 0.025, 24_000);
        let f3 = sine(2_200.0, 0.015, 24_000);
        for i in 0..24_000 {
            signal[8_000 + i] += f1[i] + f2[i] + f3[i];
        }
        let enhanced = run_enhancer(EnhanceOptions::default(), &signal);
        let pcm16: Vec<i16> = enhanced
            .iter()
            .map(|&s| (s.clamp(-1.0, 1.0) * 32_767.0).round() as i16)
            .collect();

        let mut voice = Voice::new(-58.0);
        voice.hear(&pcm16);
        let quiet = voice.quiet_since(0).expect("speech must be detected");
        let quiet_ms = quiet * 1000 / TARGET_SAMPLE_RATE as usize;
        assert!(quiet_ms.abs_diff(6_000) <= 250, "expected ~6000 ms quiet, got {quiet_ms} ms");
    }
}
