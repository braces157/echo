mod click;
mod enhance;
mod microphone;

pub use click::{Click, Clicks};
pub use enhance::EnhanceOptions;
pub use microphone::{list_devices, AudioDevice};

use crate::scribe::Sound;
use crate::state::BAR_COUNT;
use crate::voice::Voice;
use enhance::MicEnhancer;
use microphone::{Com, Microphone};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::sync::Arc;
use std::thread;

/// What speech models want to hear.
pub const TARGET_SAMPLE_RATE: u32 = 16_000;
/// Trailing silence appended right before decoding (0.5 s = 8,000 samples at 16 kHz) to prevent
/// final-word/consonant cutoffs and improve sentence-end punctuation on Qwen3-ASR v6.
pub const TAIL_SILENCE_MS: u64 = 500;
pub const TAIL_SILENCE_SAMPLES: usize = (TARGET_SAMPLE_RATE as usize * TAIL_SILENCE_MS as usize) / 1000;

/// Append `TAIL_SILENCE_MS` of clean zero silence to `samples` right before WAV encoding.
pub fn append_tail_silence(samples: &mut Vec<i16>) {
    samples.resize(samples.len() + TAIL_SILENCE_SAMPLES, 0);
}

/// Sentinel value stored in [`AudioMeter::quiet_after_speech_ms`] before any speech is heard.
const NO_SPEECH: u32 = u32::MAX;

/// What the pill shows of a recording: how loud it is right now, how long it has been quiet
/// since the user last spoke, and whether it has come to an end on its own.
pub struct AudioMeter {
    bars: [AtomicU32; BAR_COUNT],
    level: AtomicU32,
    ticks: AtomicU32,
    quiet_after_speech_ms: AtomicU32,
    full: AtomicBool,
    failed: AtomicBool,
}

impl AudioMeter {
    fn new() -> Self {
        Self {
            bars: std::array::from_fn(|_| AtomicU32::new(0)),
            level: AtomicU32::new(0),
            ticks: AtomicU32::new(0),
            quiet_after_speech_ms: AtomicU32::new(NO_SPEECH),
            full: AtomicBool::new(false),
            failed: AtomicBool::new(false),
        }
    }

    pub fn read_bars(&self) -> ([f32; BAR_COUNT], f32) {
        let mut out = [0.0f32; BAR_COUNT];
        for (i, slot) in self.bars.iter().enumerate() {
            out[i] = f32::from_bits(slot.load(Ordering::Relaxed));
        }
        let level = f32::from_bits(self.level.load(Ordering::Relaxed));
        (out, level)
    }

    /// Milliseconds of continuous silence since speech was last heard, or `None` if the user
    /// has not started speaking yet.
    pub fn quiet_after_speech_ms(&self) -> Option<u32> {
        let ms = self.quiet_after_speech_ms.load(Ordering::Relaxed);
        (ms != NO_SPEECH).then_some(ms)
    }

    fn set_quiet_after_speech_ms(&self, ms: Option<u32>) {
        self.quiet_after_speech_ms
            .store(ms.unwrap_or(NO_SPEECH), Ordering::Relaxed);
    }

    /// The microphone went away mid-recording.
    pub fn failed(&self) -> bool {
        self.failed.load(Ordering::Relaxed)
    }

    /// Nothing more will be recorded: the time limit was reached or the microphone is gone.
    pub fn ended(&self) -> bool {
        self.full.load(Ordering::Relaxed) || self.failed()
    }

    fn hear(&self, sound: &[f32]) {
        let loudness = |part: &[f32]| (part.iter().map(|s| s * s).sum::<f32>() / part.len().max(1) as f32).sqrt();
        // Conversational speech should look lively without clipping.
        let shaped = |rms: f32| ((20.0 * rms.max(1e-6).log10() + 52.0) / 42.0).clamp(0.0, 1.0).powf(0.85);

        let level = shaped(loudness(sound));
        self.level.store(level.to_bits(), Ordering::Relaxed);
        let tick = self.ticks.fetch_add(1, Ordering::Relaxed) as f32;
        let part = (sound.len() / 5).max(1);
        let center = (BAR_COUNT as f32 - 1.0) * 0.5;
        for (i, bar) in self.bars.iter().enumerate() {
            let away = ((i as f32 - center) / center).abs();
            // Tall in the middle and lower towards the ends, with every fifth of the sound and a
            // slow wave through it making the bars differ.
            let bell = 1.0 - 0.58 * away * away;
            let own = sound.chunks(part).nth(i * 5 / BAR_COUNT).map_or(level, |part| shaped(loudness(part)));
            let wave = 0.84 + 0.16 * (tick * 0.35 + i as f32 * 0.9).sin();
            let height = ((level * 0.65 + own * 0.35) * bell * wave).clamp(0.0, 1.0);
            bar.store(height.to_bits(), Ordering::Relaxed);
        }
    }
}

/// Settings for a single capture session.
#[derive(Debug, Clone)]
pub struct CaptureConfig {
    pub max_seconds: u32,
    pub device_id: Option<String>,
    pub enhance: EnhanceOptions,
    /// Minimum speech loudness in dBFS (from `EchoConfig::faintest_speech()`).
    pub faintest_db: f32,
}

/// Tracks continuous silence after speech has begun, using a bounded sliding window for the
/// adaptive room noise floor so CPU stays constant even on 5-minute dictations.
struct SilenceTracker {
    voice: Voice,
    total_samples: usize,
    last_speech_sample: Option<usize>,
    since_check: usize,
}

impl SilenceTracker {
    /// Evaluate silence every 100 ms (ample precision for multi-second auto-stop).
    const CHECK_INTERVAL: usize = TARGET_SAMPLE_RATE as usize / 10;
    /// Trailing window used for adaptive room-floor estimation (30 s).
    const NOISE_WINDOW: usize = TARGET_SAMPLE_RATE as usize * 30;

    fn new(faintest_db: f32) -> Self {
        Self {
            voice: Voice::new(faintest_db),
            total_samples: 0,
            last_speech_sample: None,
            since_check: 0,
        }
    }

    fn hear(&mut self, samples: &[i16]) -> Option<u32> {
        self.voice.hear(samples);
        self.total_samples += samples.len();
        self.since_check += samples.len();
        if self.since_check >= Self::CHECK_INTERVAL {
            self.since_check = 0;
            let from = self.total_samples.saturating_sub(Self::NOISE_WINDOW);
            if let Some(quiet) = self.voice.quiet_since(from) {
                self.last_speech_sample = Some(self.total_samples.saturating_sub(quiet));
            }
        }
        self.quiet_after_speech_ms()
    }

    fn quiet_after_speech_ms(&self) -> Option<u32> {
        self.last_speech_sample.map(|last| {
            let quiet_samples = self.total_samples.saturating_sub(last) as u64;
            let ms = quiet_samples * 1000 / u64::from(TARGET_SAMPLE_RATE);
            ms.min(u64::from(NO_SPEECH - 1)) as u32
        })
    }
}

/// A recording in progress. It lives on its own thread, so not even opening the microphone can
/// stall the pill. Dropping it throws the recording away.
pub struct Recording {
    meter: Arc<AudioMeter>,
    /// Takes `(stop_timestamp, tail_duration)` in 100 ns QPC ticks.
    stop: Sender<(u64, u64)>,
    sound: Sender<Sound>,
}

/// Extra capture after push-to-talk key release so the final syllable and WASAPI buffer flush cleanly.
const PTT_RELEASE_TAIL: u64 = microphone::SECOND * 12 / 100;
/// Extra capture after toggle Stop when the speaker has not yet paused (silent stops finish immediately).
const TOGGLE_STOP_TAIL: u64 = microphone::SECOND / 10;

impl Recording {
    /// `on_ready` runs on the recording's thread once the microphone is live or has failed to
    /// open. Everything it hears goes to `sound`.
    pub fn start(
        config: CaptureConfig,
        sound: Sender<Sound>,
        on_ready: impl FnOnce(Result<(), String>) + Send + 'static,
    ) -> Self {
        let meter = Arc::new(AudioMeter::new());
        let (stop, stopped) = mpsc::channel();
        let shown = Arc::clone(&meter);
        let recorded = sound.clone();
        thread::spawn(move || {
            let _com = Com::start();
            match Microphone::open(config.device_id.as_deref()) {
                Ok(microphone) => {
                    on_ready(Ok(()));
                    record(microphone, config, &shown, &stopped, &recorded);
                }
                Err(error) => on_ready(Err(microphone::problem(error.code()).to_string())),
            }
        });
        Self { meter, stop, sound }
    }

    pub fn meter(&self) -> &AudioMeter {
        &self.meter
    }

    /// Stop capturing after draining the trailing mic buffer cleanly.
    pub fn finish(self, push_to_talk: bool) {
        let _ = self.sound.send(Sound::Stop);
        let tail = if push_to_talk { PTT_RELEASE_TAIL } else { TOGGLE_STOP_TAIL };
        let _ = self.stop.send((microphone::now(), tail));
    }
}

/// Pass on what the microphone hears until it is told to stop, or let go of.
fn record(
    mut microphone: Microphone,
    config: CaptureConfig,
    meter: &AudioMeter,
    stopped: &Receiver<(u64, u64)>,
    sound: &Sender<Sound>,
) {
    /// Upper bound beyond the requested tail drain so a stalled audio device never hangs shutdown.
    const TOO_LATE_EXTRA: u64 = microphone::SECOND * 13 / 100;
    const MOST_REPLACEMENTS: u32 = 3;

    let mut room = config.max_seconds.max(5) as usize * TARGET_SAMPLE_RATE as usize;
    let mut enhancer = MicEnhancer::new(config.enhance);
    let mut processed = Vec::with_capacity(512);
    let mut silence = SilenceTracker::new(config.faintest_db);
    let mut replacements = 0;
    let mut heard_until = 0;
    let mut stop: Option<(u64, u64)> = None;
    while !meter.failed() {
        match stopped.try_recv() {
            Ok(at) => stop = Some(at),
            Err(TryRecvError::Disconnected) if stop.is_none() => return,
            Err(_) => {}
        }
        if stop.is_some_and(|(at, tail)| {
            heard_until >= at + tail || microphone::now() >= at + tail + TOO_LATE_EXTRA
        }) {
            break;
        }
        let heard = microphone.listen(|samples, until| {
            heard_until = until;
            enhancer.process(samples, &mut processed);
            if processed.is_empty() {
                return;
            }
            meter.hear(&processed);
            let slice = &processed[..processed.len().min(room)];
            room -= slice.len();
            if !slice.is_empty() {
                let pcm = to_pcm16(slice);
                meter.set_quiet_after_speech_ms(silence.hear(&pcm));
                let _ = sound.send(Sound::More(pcm));
            }
        });
        if room == 0 {
            meter.full.store(true, Ordering::Relaxed);
        }
        if heard.is_err() {
            // Unplugged, most likely. Carry on with whichever microphone Windows uses now.
            replacements += 1;
            match Microphone::open(config.device_id.as_deref()) {
                Ok(next) if replacements <= MOST_REPLACEMENTS => {
                    microphone = next;
                    enhancer = MicEnhancer::new(config.enhance);
                }
                _ => meter.failed.store(true, Ordering::Relaxed),
            }
        }
    }
    // With the microphone gone, the pill still has to notice and stop the recording.
    if stop.is_some() || stopped.recv().is_ok() {
        enhancer.flush(&mut processed);
        let slice = &processed[..processed.len().min(room)];
        if !slice.is_empty() {
            let _ = sound.send(Sound::More(to_pcm16(slice)));
        }
        let _ = sound.send(Sound::End);
    }
    // Closing a microphone can take 200 ms, but by now nobody is waiting for it.
}

/// Mono samples as a WAV file.
pub fn encode_pcm16_wav(samples: &[i16], sample_rate: u32) -> Vec<u8> {
    const HEADER: u32 = 44;

    let data_bytes = samples.len() as u32 * 2;
    let mut wav = Vec::with_capacity((HEADER + data_bytes) as usize);
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&(HEADER - 8 + data_bytes).to_le_bytes());
    wav.extend_from_slice(b"WAVEfmt ");
    wav.extend_from_slice(&16u32.to_le_bytes());
    wav.extend_from_slice(&1u16.to_le_bytes()); // PCM
    wav.extend_from_slice(&1u16.to_le_bytes()); // Mono
    wav.extend_from_slice(&sample_rate.to_le_bytes());
    wav.extend_from_slice(&(sample_rate * 2).to_le_bytes());
    wav.extend_from_slice(&2u16.to_le_bytes());
    wav.extend_from_slice(&16u16.to_le_bytes()); // Bits per sample
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&data_bytes.to_le_bytes());
    wav.extend(samples.iter().flat_map(|sample| sample.to_le_bytes()));
    wav
}

/// Samples between -1 and 1 as whole numbers, sanitizing any non-finite driver samples.
fn to_pcm16(sound: &[f32]) -> Vec<i16> {
    sound
        .iter()
        .map(|&sample| {
            let safe = if sample.is_finite() { sample.clamp(-1.0, 1.0) } else { 0.0 };
            (safe * 32_767.0).round() as i16
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_wav_files() {
        let wav = encode_pcm16_wav(&[0, 1, -1, 32_767, -32_768], TARGET_SAMPLE_RATE);
        let number = |at: usize| u32::from_le_bytes(wav[at..at + 4].try_into().unwrap());
        let short = |at: usize| u16::from_le_bytes([wav[at], wav[at + 1]]);
        assert_eq!((&wav[..4], &wav[8..16], &wav[36..40]), (&b"RIFF"[..], &b"WAVEfmt "[..], &b"data"[..]));
        assert_eq!((number(4) as usize, number(40)), (wav.len() - 8, 10));
        assert_eq!((short(20), short(22), number(24), number(28)), (1, 1, 16_000, 32_000));
        assert_eq!((short(32), short(34), wav.len()), (2, 16, 54));
        assert_eq!(&wav[44..], [0, 0, 1, 0, 255, 255, 255, 127, 0, 128]);
        assert_eq!(to_pcm16(&[0.0, 1.0, -1.0, 2.0, 0.5, f32::NAN, f32::INFINITY]), [0, 32_767, -32_767, 32_767, 16_384, 0, 0]);
    }

    #[test]
    fn appends_half_second_trailing_silence() {
        let mut samples = vec![123i16, -456];
        append_tail_silence(&mut samples);
        assert_eq!(samples.len(), 2 + 8_000);
        assert_eq!(&samples[..2], &[123, -456]);
        assert!(samples[2..].iter().all(|&s| s == 0));
    }

    #[test]
    fn the_bars_follow_the_sound() {
        let meter = AudioMeter::new();
        let tone = |loud: f32| (0..160).map(|i| (i as f32 * 0.4).sin() * loud).collect::<Vec<_>>();
        meter.hear(&tone(0.0005));
        assert_eq!(meter.read_bars(), ([0.0; BAR_COUNT], 0.0));
        meter.hear(&tone(0.1));
        let (quiet, level) = meter.read_bars();
        meter.hear(&tone(0.5));
        let (loud, louder) = meter.read_bars();
        assert!(level > 0.4 && louder > level, "{level} {louder}");
        assert!(loud[BAR_COUNT / 2] > loud[0] && loud[BAR_COUNT / 2] > quiet[BAR_COUNT / 2]);
        assert!(loud.iter().all(|bar| (0.0..=1.0).contains(bar)));
    }

    #[test]
    fn silence_tracker_waits_for_speech_then_counts_trailing_silence() {
        use crate::voice::tests::{play, Part::*};

        // Quiet room, clicks, or steady fan noise before speaking never trigger auto-stop.
        for background in [&[Hush(4_000), Click, Hush(4_000)][..], &[Fan(4_000), Click, Fan(4_000)]] {
            let mut tracker = SilenceTracker::new(-58.0);
            for chunk in play(background).chunks(160) {
                assert_eq!(tracker.hear(chunk), None, "false speech in {background:?}");
            }
        }

        let mut tracker = SilenceTracker::new(-58.0);
        // Speak for 1.5 s, then pause for 6 s -> reaches ~6000 ms.
        for chunk in play(&[Hush(2_000), Talk(1_500), Hush(6_000)]).chunks(160) {
            tracker.hear(chunk);
        }
        let quiet = tracker.quiet_after_speech_ms().expect("speech was heard");
        assert!(quiet.abs_diff(6_000) <= 150, "expected ~6000 ms, got {quiet} ms");

        // Resuming speech resets the countdown cleanly.
        for chunk in play(&[Talk(600), Hush(1_000)]).chunks(160) {
            tracker.hear(chunk);
        }
        let reset = tracker.quiet_after_speech_ms().unwrap();
        assert!(reset.abs_diff(1_000) <= 150, "expected ~1000 ms after resuming, got {reset} ms");
    }
}
