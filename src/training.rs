//! Smart local dataset capture for fine-tuning ASR models (Qwen3-ASR, Whisper, HuggingFace
//! `audiofolder`) on the user's own voice.
//!
//! Every completed dictation is analyzed off the UI thread:
//! - Leading/trailing silence and stop-key clicks are trimmed via [`crate::voice::Voice`], and
//!   long dead-air pauses (> 2 s) are compacted with a smooth crossfade.
//! - Acoustic metrics (SNR, RMS, peak, clipping, speech ratio) and transcript signals (speaking
//!   rate anomalies, repetition-loop rescues, immediate re-dictation corrections) classify each
//!   clip as `clean` or `review` with explicit reasons.
//! - Exact audio duplicates, tiny blips, over-repeated phrases, and storage-cap overflows are
//!   skipped automatically so the dataset stays balanced and ready to train on.

use crate::audio::{encode_pcm16_wav, TARGET_SAMPLE_RATE};
use crate::config::TrainingConfig;
use crate::dictation;
use crate::voice::Voice;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Sender, SyncSender};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const SECOND: usize = TARGET_SAMPLE_RATE as usize;
/// Matches [`crate::voice`] step length (10 ms at 16 kHz).
const STEP: usize = 160;
/// Stop key/button click window at the end of a recording.
const STOP_CLICK: usize = SECOND / 10;
/// Gap required before `STOP_CLICK` to treat the tail as a stop click rather than ongoing speech.
const STOP_CLICK_GAP: usize = SECOND * 12 / 100;
/// Clean room-tone margin kept before and after speech.
const EDGE_PAD: usize = SECOND / 4;
/// Dead-air pauses longer than this are compacted down to ~0.5 s.
const MAX_PAUSE: usize = 2 * SECOND;
/// Linear crossfade length (20 ms) when compacting long dead-air pauses.
const CROSSFADE: usize = SECOND / 50;

/// Re-dictations within this window that closely resemble the previous clip flag it for review.
const CORRECTION_WINDOW: Duration = Duration::from_secs(25);
const CORRECTION_SIMILARITY: f32 = 0.45;

const MIN_SNR_DB: f32 = 8.0;
const MIN_RMS_DBFS: f32 = -42.0;
const MAX_CLIPPED_PCT: f32 = 0.25;
const MIN_UNITS_PER_SEC: f32 = 0.4;
const MAX_UNITS_PER_SEC: f32 = 8.5;
const MIN_NOISE_FRAMES: usize = 15;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Quality {
    Clean,
    Review,
}

pub struct TrainingSample {
    pub samples: Vec<i16>,
    pub text: String,
    pub raw_text: Option<String>,
    pub language: Option<String>,
    pub model: String,
    pub prompt: Option<String>,
    pub faintest: f32,
    pub retried: bool,
    pub model_stuck: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ClipRecord {
    pub id: String,
    pub file_name: String,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw_text: Option<String>,
    pub language: Option<String>,
    pub duration_s: f32,
    pub quality: Quality,
    #[serde(default)]
    pub verified: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reasons: Vec<String>,
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snr_db: Option<f32>,
    pub rms_dbfs: f32,
    pub peak_dbfs: f32,
    pub clipped_pct: f32,
    pub speech_ratio: f32,
    #[serde(default, skip_serializing_if = "is_zero_f32")]
    pub pauses_trimmed_s: f32,
    #[serde(default, skip_serializing_if = "is_false")]
    pub retried: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub superseded_by: Option<String>,
    pub audio_hash: String,
    pub created_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LastClip {
    pub id: String,
    pub text: String,
    pub quality: Quality,
    pub user_flagged: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct TrainingStats {
    pub verified: usize,
    pub clean: usize,
    pub review: usize,
    pub total_seconds: f64,
    pub storage_full: bool,
    #[serde(skip_serializing)]
    pub last_clip: Option<LastClip>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ExportSummary {
    pub file_name: String,
    pub path: String,
    pub count: usize,
    pub total_seconds: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub enum SaveOutcome {
    Saved(Box<ClipRecord>),
    Skipped(&'static str),
    Failed(String),
}

fn is_zero_f32(v: &f32) -> bool {
    *v <= 0.0
}

fn is_false(v: &bool) -> bool {
    !*v
}

fn round1(v: f32) -> f32 {
    (v * 10.0).round() / 10.0
}

fn round2(v: f32) -> f32 {
    (v * 100.0).round() / 100.0
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

pub fn default_folder() -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA").map_or_else(std::env::temp_dir, PathBuf::from);
    base.join("Echo").join("training")
}

pub fn resolve_folder(configured: &str) -> PathBuf {
    let trimmed = configured.trim();
    if trimmed.is_empty() {
        default_folder()
    } else {
        PathBuf::from(trimmed)
    }
}

#[derive(Debug)]
struct CleanedAudio {
    samples: Vec<i16>,
    duration_s: f32,
    speech_duration_s: f32,
    speech_ratio: f32,
    rms_dbfs: f32,
    peak_dbfs: f32,
    snr_db: Option<f32>,
    clipped_pct: f32,
    pauses_trimmed_s: f32,
    confident_speech: bool,
}

fn frame_rms_dbfs(frame: &[i16]) -> f32 {
    if frame.is_empty() {
        return -120.0;
    }
    let sum_sq: f64 = frame
        .iter()
        .map(|&s| {
            let v = f64::from(s) / 32_768.0;
            v * v
        })
        .sum();
    let mean_sq = sum_sq / frame.len() as f64;
    (10.0 * (mean_sq + 1e-12).log10()) as f32
}

fn clean_audio(samples: &[i16], faintest: f32) -> Option<CleanedAudio> {
    if samples.len() < STEP {
        return None;
    }

    let mut voice = Voice::new(faintest);
    voice.hear(samples);

    let before_click = samples.len().saturating_sub(STOP_CLICK);
    let limit = match voice.maybe_spoken(0..before_click) {
        Some(earlier) if earlier.end + STOP_CLICK_GAP <= before_click => before_click,
        _ => samples.len(),
    };

    let runs = voice.speech_runs(0..limit, MAX_PAUSE);
    if runs.is_empty() {
        return None;
    }

    // Measure room noise floor on actual non-speech frames of the untrimmed recording so
    // continuous speech doesn't skew the estimate upward.
    let full_mask = voice.speech_mask(0..samples.len());
    let mut noise_frames: Vec<f32> = full_mask
        .iter()
        .enumerate()
        .filter(|&(_, &spoken)| !spoken)
        .filter_map(|(idx, _)| {
            let start = idx * STEP;
            let end = (start + STEP).min(samples.len());
            (end - start == STEP).then(|| frame_rms_dbfs(&samples[start..end]))
        })
        .collect();
    let noise_dbfs = if noise_frames.len() >= MIN_NOISE_FRAMES {
        noise_frames.sort_by(f32::total_cmp);
        Some(noise_frames[noise_frames.len() / 2])
    } else {
        None
    };

    let mut out = Vec::with_capacity(samples.len());
    let mut pauses_trimmed_samples: usize = 0;
    let mut prev_end: Option<usize> = None;

    for run in runs {
        let start = run.start.saturating_sub(EDGE_PAD);
        let end = (run.end + EDGE_PAD).min(limit);
        if end <= start {
            continue;
        }
        match prev_end {
            None => {
                out.extend_from_slice(&samples[start..end]);
            }
            Some(prev) if start <= prev => {
                if end > prev {
                    out.extend_from_slice(&samples[prev..end]);
                }
            }
            Some(prev) => {
                let gap = start - prev;
                let chunk = &samples[start..end];
                let fade = CROSSFADE.min(out.len()).min(chunk.len());
                let out_base = out.len() - fade;
                for k in 0..fade {
                    let t = (k + 1) as f32 / (fade + 1) as f32;
                    let a = f32::from(out[out_base + k]);
                    let b = f32::from(chunk[k]);
                    out[out_base + k] = (a * (1.0 - t) + b * t).round().clamp(-32_768.0, 32_767.0) as i16;
                }
                out.extend_from_slice(&chunk[fade..]);
                pauses_trimmed_samples += gap + fade;
            }
        }
        prev_end = Some(prev_end.map_or(end, |prev| prev.max(end)));
    }

    if out.is_empty() {
        return None;
    }

    let mut cleaned_voice = Voice::new(faintest);
    cleaned_voice.hear(&out);
    let confident_speech = cleaned_voice.spoken(0..out.len()).is_some();
    let cleaned_mask = cleaned_voice.speech_mask(0..out.len());

    let mut speech_steps = 0usize;
    let mut speech_sum_sq = 0.0f64;
    let mut speech_count = 0usize;
    for (idx, &spoken) in cleaned_mask.iter().enumerate() {
        if spoken {
            speech_steps += 1;
            let start = idx * STEP;
            let end = (start + STEP).min(out.len());
            for &s in &out[start..end] {
                let v = f64::from(s) / 32_768.0;
                speech_sum_sq += v * v;
                speech_count += 1;
            }
        }
    }

    if speech_count == 0 {
        for &s in &out {
            let v = f64::from(s) / 32_768.0;
            speech_sum_sq += v * v;
            speech_count += 1;
        }
    }

    let rms_dbfs = (10.0 * (speech_sum_sq / speech_count.max(1) as f64 + 1e-12).log10()) as f32;

    let mut peak: u32 = 0;
    let mut clipped: usize = 0;
    for &s in &out {
        let abs = u32::from(s.unsigned_abs());
        if abs > peak {
            peak = abs;
        }
        if abs >= 32_760 {
            clipped += 1;
        }
    }
    let peak_dbfs = (20.0 * ((peak as f64 / 32_768.0) + 1e-6).log10()) as f32;
    let clipped_pct = (clipped as f32 * 100.0) / out.len() as f32;

    let duration_s = out.len() as f32 / SECOND as f32;
    let speech_duration_s = (speech_steps * STEP) as f32 / SECOND as f32;
    let speech_ratio = (speech_duration_s / duration_s.max(0.01)).clamp(0.0, 1.0);
    let snr_db = noise_dbfs.map(|noise| rms_dbfs - noise);
    let pauses_trimmed_s = pauses_trimmed_samples as f32 / SECOND as f32;

    Some(CleanedAudio {
        samples: out,
        duration_s,
        speech_duration_s,
        speech_ratio,
        rms_dbfs,
        peak_dbfs,
        snr_db,
        clipped_pct,
        pauses_trimmed_s,
        confident_speech,
    })
}

fn assess_quality(
    cleaned: &CleanedAudio,
    units: usize,
    max_clip_seconds: f32,
    model_stuck: bool,
) -> (Quality, Vec<String>) {
    let mut reasons = Vec::new();
    if max_clip_seconds > 0.0 && cleaned.duration_s > max_clip_seconds {
        reasons.push("too_long".to_string());
    }
    if !cleaned.confident_speech {
        reasons.push("faint_speech".to_string());
    }
    if cleaned.rms_dbfs < MIN_RMS_DBFS {
        reasons.push("too_quiet".to_string());
    }
    if cleaned.duration_s >= 0.8 && cleaned.snr_db.is_some_and(|snr| snr < MIN_SNR_DB) {
        reasons.push("noisy".to_string());
    }
    if cleaned.clipped_pct >= MAX_CLIPPED_PCT {
        reasons.push("clipped".to_string());
    }
    if model_stuck {
        reasons.push("model_stuck".to_string());
    }
    if cleaned.speech_duration_s >= 2.5 {
        let rate = units as f32 / cleaned.speech_duration_s;
        if rate < MIN_UNITS_PER_SEC {
            reasons.push("possible_omission".to_string());
        }
    }
    if units >= 6 && cleaned.speech_duration_s >= 0.8 {
        let rate = units as f32 / cleaned.speech_duration_s;
        if rate > MAX_UNITS_PER_SEC {
            reasons.push("possible_hallucination".to_string());
        }
    }

    let quality = if reasons.is_empty() {
        Quality::Clean
    } else {
        Quality::Review
    };
    (quality, reasons)
}

/// Lowercased, whitespace-collapsed text with punctuation stripped for deduplication and
/// re-dictation similarity checks.
pub fn normalize_phrase(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut need_space = false;
    for ch in text.chars() {
        if ch.is_alphanumeric() {
            if need_space && !out.is_empty() {
                out.push(' ');
            }
            for lower in ch.to_lowercase() {
                out.push(lower);
            }
            need_space = false;
        } else if ch == '\'' || ch == '’' {
            // Keep apostrophes inside contractions ("don't") without splitting words.
            if !out.is_empty() && !need_space {
                out.push('\'');
            }
        } else {
            need_space = true;
        }
    }
    out.trim_end_matches('\'').to_string()
}

/// Character trigram Sørensen-Dice similarity over normalized strings, supporting Latin,
/// Vietnamese diacritics, and CJK uniformly.
pub fn text_similarity(a: &str, b: &str) -> f32 {
    if a.is_empty() || b.is_empty() {
        return 0.0;
    }
    if a == b {
        return 1.0;
    }
    let trigrams = |s: &str| -> HashMap<[char; 3], usize> {
        let mut chars = Vec::with_capacity(s.chars().count() + 2);
        chars.push(' ');
        chars.extend(s.chars());
        chars.push(' ');
        let mut counts = HashMap::new();
        for w in chars.windows(3) {
            *counts.entry([w[0], w[1], w[2]]).or_insert(0) += 1;
        }
        counts
    };
    let ga = trigrams(a);
    let gb = trigrams(b);
    let total_a: usize = ga.values().sum();
    let total_b: usize = gb.values().sum();
    if total_a + total_b == 0 {
        return 0.0;
    }
    let overlap: usize = ga
        .iter()
        .map(|(gram, &count)| count.min(gb.get(gram).copied().unwrap_or(0)))
        .sum();
    (2.0 * overlap as f32) / (total_a + total_b) as f32
}

/// FNV-1a 64-bit hash over PCM16 samples so exact duplicate clips are never saved twice.
fn audio_hash(samples: &[i16]) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &sample in samples {
        for byte in sample.to_le_bytes() {
            hash ^= u64::from(byte);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
    }
    format!("{hash:016x}")
}

/// Convert `SystemTime` to UTC `(id_prefix, iso8601)` without external date crates.
/// Uses Howard Hinnant's civil-from-days algorithm.
fn format_utc(time: SystemTime) -> (String, String) {
    let dur = time.duration_since(UNIX_EPOCH).unwrap_or_default();
    let total_secs = dur.as_secs();
    let millis = dur.subsec_millis();

    let days = (total_secs / 86_400) as i64;
    let secs_of_day = total_secs % 86_400;
    let hour = secs_of_day / 3_600;
    let minute = (secs_of_day % 3_600) / 60;
    let second = secs_of_day % 60;

    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(month <= 2);

    let id_prefix = format!("{year:04}{month:02}{day:02}_{hour:02}{minute:02}{second:02}_{millis:03}");
    let iso = format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z");
    (id_prefix, iso)
}

#[derive(Debug, Clone)]
struct RecentClip {
    id: String,
    normalized: String,
    units: usize,
    saved_at: SystemTime,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileStamp {
    modified: Option<SystemTime>,
    len: u64,
}

pub struct TrainingStore {
    folder: PathBuf,
    manifest_stamp: Option<FileStamp>,
    audio_hashes: HashSet<String>,
    phrase_counts: HashMap<String, usize>,
    storage_bytes: u64,
    stats: TrainingStats,
    recent: Option<RecentClip>,
}

impl TrainingStore {
    pub fn new(folder: PathBuf) -> Self {
        Self {
            folder,
            manifest_stamp: None,
            audio_hashes: HashSet::new(),
            phrase_counts: HashMap::new(),
            storage_bytes: 0,
            stats: TrainingStats::default(),
            recent: None,
        }
    }

    pub fn stats(&self) -> TrainingStats {
        self.stats.clone()
    }

    fn manifest_path(&self) -> PathBuf {
        self.folder.join("metadata.jsonl")
    }

    fn audio_dir(&self) -> PathBuf {
        self.folder.join("audio")
    }

    fn read_stamp(path: &Path) -> Option<FileStamp> {
        let meta = fs::metadata(path).ok()?;
        Some(FileStamp {
            modified: meta.modified().ok(),
            len: meta.len(),
        })
    }

    /// Synchronize in-memory index if `metadata.jsonl` was created or edited externally.
    pub fn load_or_refresh(&mut self) {
        let manifest = self.manifest_path();
        let current = Self::read_stamp(&manifest);
        if current == self.manifest_stamp && current.is_some() {
            return;
        }
        if current.is_none() && self.manifest_stamp.is_none() {
            return;
        }

        self.manifest_stamp = current;
        self.audio_hashes.clear();
        self.phrase_counts.clear();
        self.stats.verified = 0;
        self.stats.clean = 0;
        self.stats.review = 0;
        self.stats.total_seconds = 0.0;
        self.stats.storage_full = false;
        self.storage_bytes = Self::scan_audio_bytes(&self.audio_dir());

        let Ok(file) = File::open(&manifest) else {
            self.stats.last_clip = None;
            self.recent = None;
            return;
        };

        let mut last_seen: Option<LastClip> = None;
        for line in BufReader::new(file).lines().map_while(Result::ok) {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let Ok(rec) = serde_json::from_str::<ClipRecord>(trimmed) else {
                continue;
            };
            self.audio_hashes.insert(rec.audio_hash.clone());
            let norm = normalize_phrase(&rec.text);
            if !norm.is_empty() {
                *self.phrase_counts.entry(norm).or_insert(0) += 1;
            }
            if rec.verified {
                self.stats.verified += 1;
            } else {
                match rec.quality {
                    Quality::Clean => self.stats.clean += 1,
                    Quality::Review => self.stats.review += 1,
                }
            }
            self.stats.total_seconds += f64::from(rec.duration_s);
            let user_flagged = rec.reasons.iter().any(|r| r == "user_flagged");
            last_seen = Some(LastClip {
                id: rec.id,
                text: rec.text,
                quality: rec.quality,
                user_flagged,
            });
        }
        self.stats.last_clip = last_seen;
    }

    fn scan_audio_bytes(audio_dir: &Path) -> u64 {
        fs::read_dir(audio_dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|entry| entry.metadata().ok().filter(|m| m.is_file()).map(|m| m.len()))
            .sum()
    }

    pub fn save(&mut self, config: &TrainingConfig, sample: TrainingSample, now: SystemTime) -> SaveOutcome {
        if !config.enabled {
            return SaveOutcome::Skipped("disabled");
        }
        let text = sample.text.trim().to_string();
        if text.is_empty() {
            return SaveOutcome::Skipped("empty");
        }
        let units = dictation::word_count(&text);
        if units == 0 {
            return SaveOutcome::Skipped("no_words");
        }

        let Some(cleaned) = clean_audio(&sample.samples, sample.faintest) else {
            return SaveOutcome::Skipped("no_speech");
        };
        if cleaned.duration_s < config.min_duration_s.max(0.1) {
            return SaveOutcome::Skipped("too_short");
        }

        self.load_or_refresh();

        let hash = audio_hash(&cleaned.samples);
        if self.audio_hashes.contains(&hash) {
            return SaveOutcome::Skipped("duplicate_audio");
        }

        let normalized = normalize_phrase(&text);
        if config.max_duplicate_phrases > 0 && !normalized.is_empty() {
            let count = self.phrase_counts.get(&normalized).copied().unwrap_or(0);
            if count >= config.max_duplicate_phrases as usize {
                return SaveOutcome::Skipped("duplicate_phrase");
            }
        }

        let wav = encode_pcm16_wav(&cleaned.samples, TARGET_SAMPLE_RATE);
        if config.max_storage_mb > 0 {
            let cap = config.max_storage_mb.saturating_mul(1024 * 1024);
            if self.storage_bytes.saturating_add(wav.len() as u64) > cap {
                // Re-scan disk before rejecting in case the user freed space externally.
                self.storage_bytes = Self::scan_audio_bytes(&self.audio_dir());
                if self.storage_bytes.saturating_add(wav.len() as u64) > cap {
                    self.stats.storage_full = true;
                    return SaveOutcome::Skipped("storage_full");
                }
            }
        }
        self.stats.storage_full = false;

        let audio_dir = self.audio_dir();
        if let Err(err) = fs::create_dir_all(&audio_dir) {
            return SaveOutcome::Failed(format!("Create training folder failed: {err}"));
        }

        let (id_prefix, created_at) = format_utc(now);
        let id = self.unique_id(&audio_dir, &id_prefix);
        let wav_path = audio_dir.join(format!("{id}.wav"));
        if let Err(err) = fs::write(&wav_path, &wav) {
            return SaveOutcome::Failed(format!("Write WAV failed: {err}"));
        }

        let (quality, reasons) = assess_quality(
            &cleaned,
            units,
            config.max_clip_seconds,
            sample.model_stuck,
        );

        let record = ClipRecord {
            id: id.clone(),
            file_name: format!("audio/{id}.wav"),
            text: text.clone(),
            raw_text: sample.raw_text.filter(|raw| raw != &text),
            language: sample.language,
            duration_s: round2(cleaned.duration_s),
            quality,
            verified: false,
            reasons,
            model: sample.model,
            prompt: sample.prompt.filter(|p| !p.trim().is_empty()),
            snr_db: cleaned.snr_db.map(round1),
            rms_dbfs: round1(cleaned.rms_dbfs),
            peak_dbfs: round1(cleaned.peak_dbfs),
            clipped_pct: round2(cleaned.clipped_pct),
            speech_ratio: round2(cleaned.speech_ratio),
            pauses_trimmed_s: round2(cleaned.pauses_trimmed_s),
            retried: sample.retried,
            superseded_by: None,
            audio_hash: hash.clone(),
            created_at,
        };

        // Check if this clip looks like a quick re-dictation fixing the previous clip.
        let supersedes = self.recent.as_ref().and_then(|prev| {
            let within = now.duration_since(prev.saved_at).ok()? <= CORRECTION_WINDOW;
            let enough_words = prev.units >= 2 && units >= 2;
            let similar = prev.normalized != normalized
                && text_similarity(&prev.normalized, &normalized) >= CORRECTION_SIMILARITY;
            (within && enough_words && similar).then(|| prev.id.clone())
        });

        let write_result = if let Some(prev_id) = supersedes {
            self.supersede_and_append(&prev_id, &record)
        } else {
            self.append_record(&record)
        };

        if let Err(err) = write_result {
            let _ = fs::remove_file(&wav_path);
            return SaveOutcome::Failed(err);
        }

        self.storage_bytes = self.storage_bytes.saturating_add(wav.len() as u64);
        self.audio_hashes.insert(hash);
        if !normalized.is_empty() {
            *self.phrase_counts.entry(normalized.clone()).or_insert(0) += 1;
        }
        match record.quality {
            Quality::Clean => self.stats.clean += 1,
            Quality::Review => self.stats.review += 1,
        }
        self.stats.total_seconds += f64::from(record.duration_s);
        self.stats.last_clip = Some(LastClip {
            id: record.id.clone(),
            text: record.text.clone(),
            quality: record.quality,
            user_flagged: false,
        });
        self.recent = Some(RecentClip {
            id: record.id.clone(),
            normalized,
            units,
            saved_at: now,
        });
        self.manifest_stamp = Self::read_stamp(&self.manifest_path());

        SaveOutcome::Saved(Box::new(record))
    }

    /// Flag the most recently saved clip for human review (`user_flagged`).
    pub fn flag_last_for_review(&mut self) -> bool {
        self.load_or_refresh();
        let Some(last) = self.stats.last_clip.clone() else {
            return false;
        };
        if last.user_flagged {
            return false;
        }
        let mut changed = false;
        let mut was_verified = false;
        let mut became_review = false;
        let result = self.rewrite_manifest(|mut rec| {
            if rec.id == last.id {
                if rec.verified {
                    rec.verified = false;
                    was_verified = true;
                }
                if rec.quality == Quality::Clean || was_verified {
                    rec.quality = Quality::Review;
                    became_review = true;
                }
                if !rec.reasons.iter().any(|r| r == "user_flagged") {
                    rec.reasons.push("user_flagged".to_string());
                }
                changed = true;
            }
            Some(rec)
        });
        if result.is_ok() && changed {
            if was_verified {
                self.stats.verified = self.stats.verified.saturating_sub(1);
                self.stats.review += 1;
            } else if became_review {
                self.stats.clean = self.stats.clean.saturating_sub(1);
                self.stats.review += 1;
            }
            if let Some(ref mut clip) = self.stats.last_clip {
                clip.quality = Quality::Review;
                clip.user_flagged = true;
            }
            self.manifest_stamp = Self::read_stamp(&self.manifest_path());
            return true;
        }
        false
    }

    /// Remove the most recently saved clip's WAV and manifest entry (e.g. for privacy).
    pub fn delete_last(&mut self) -> bool {
        self.load_or_refresh();
        let Some(last) = self.stats.last_clip.clone() else {
            return false;
        };
        if self.delete_clip(&last.id).is_ok() {
            // Clear last_clip so an accidental second click never deletes an older recording.
            self.stats.last_clip = None;
            return true;
        }
        false
    }

    /// Read all saved clips directly from `metadata.jsonl` (synchronizing stats first).
    pub fn list_clips(&mut self) -> Vec<ClipRecord> {
        self.load_or_refresh();
        let Ok(file) = File::open(self.manifest_path()) else {
            return Vec::new();
        };
        BufReader::new(file)
            .lines()
            .map_while(Result::ok)
            .filter_map(|line| {
                let trimmed = line.trim();
                (!trimmed.is_empty()).then(|| serde_json::from_str::<ClipRecord>(trimmed).ok())?
            })
            .collect()
    }

    /// Update a clip's transcript, language, and human-verified status atomically.
    pub fn update_clip(
        &mut self,
        id: &str,
        text: String,
        language: Option<String>,
        verified: bool,
    ) -> Result<ClipRecord, String> {
        let text = text.trim().to_string();
        if text.is_empty() {
            return Err("Transcript cannot be empty".to_string());
        }
        let language = language
            .map(|l| l.trim().to_string())
            .filter(|l| !l.is_empty());

        self.load_or_refresh();
        let mut updated_rec: Option<ClipRecord> = None;
        let mut prev_rec: Option<ClipRecord> = None;

        self.rewrite_manifest(|mut rec| {
            if rec.id == id {
                prev_rec = Some(rec.clone());
                rec.text = text.clone();
                rec.language = language.clone();
                rec.verified = verified;
                if verified {
                    rec.reasons.retain(|r| {
                        !matches!(
                            r.as_str(),
                            "user_flagged"
                                | "possible_correction"
                                | "model_stuck"
                                | "possible_omission"
                                | "possible_hallucination"
                        )
                    });
                    rec.quality = Quality::Clean;
                } else if !rec.reasons.is_empty() {
                    rec.quality = Quality::Review;
                }
                updated_rec = Some(rec.clone());
            }
            Some(rec)
        })?;

        let (Some(prev), Some(next)) = (prev_rec, updated_rec) else {
            return Err(format!("Clip not found: {id}"));
        };

        // Keep phrase counts and stats in sync without forcing a full reload.
        let old_norm = normalize_phrase(&prev.text);
        let new_norm = normalize_phrase(&next.text);
        if old_norm != new_norm {
            if let Some(count) = self.phrase_counts.get_mut(&old_norm) {
                *count = count.saturating_sub(1);
                if *count == 0 {
                    self.phrase_counts.remove(&old_norm);
                }
            }
            if !new_norm.is_empty() {
                *self.phrase_counts.entry(new_norm).or_insert(0) += 1;
            }
        }

        if prev.verified {
            self.stats.verified = self.stats.verified.saturating_sub(1);
        } else {
            match prev.quality {
                Quality::Clean => self.stats.clean = self.stats.clean.saturating_sub(1),
                Quality::Review => self.stats.review = self.stats.review.saturating_sub(1),
            }
        }
        if next.verified {
            self.stats.verified += 1;
        } else {
            match next.quality {
                Quality::Clean => self.stats.clean += 1,
                Quality::Review => self.stats.review += 1,
            }
        }
        if let Some(ref mut last) = self.stats.last_clip {
            if last.id == next.id {
                last.text = next.text.clone();
                last.quality = next.quality;
                last.user_flagged = next.reasons.iter().any(|r| r == "user_flagged");
            }
        }
        self.manifest_stamp = Self::read_stamp(&self.manifest_path());
        Ok(next)
    }

    /// Delete any clip by ID: removes its WAV file and its `metadata.jsonl` entry.
    pub fn delete_clip(&mut self, id: &str) -> Result<(), String> {
        self.load_or_refresh();
        let mut removed: Option<ClipRecord> = None;
        self.rewrite_manifest(|rec| {
            if rec.id == id {
                removed = Some(rec);
                None
            } else {
                Some(rec)
            }
        })?;
        let Some(rec) = removed else {
            return Err(format!("Clip not found: {id}"));
        };
        let wav_path = self.folder.join(rec.file_name.replace('/', "\\"));
        let wav_len = fs::metadata(&wav_path).map(|m| m.len()).unwrap_or(0);
        let _ = fs::remove_file(&wav_path);
        self.storage_bytes = self.storage_bytes.saturating_sub(wav_len);
        self.audio_hashes.remove(&rec.audio_hash);
        let norm = normalize_phrase(&rec.text);
        if let Some(count) = self.phrase_counts.get_mut(&norm) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                self.phrase_counts.remove(&norm);
            }
        }
        if rec.verified {
            self.stats.verified = self.stats.verified.saturating_sub(1);
        } else {
            match rec.quality {
                Quality::Clean => self.stats.clean = self.stats.clean.saturating_sub(1),
                Quality::Review => self.stats.review = self.stats.review.saturating_sub(1),
            }
        }
        self.stats.total_seconds = (self.stats.total_seconds - f64::from(rec.duration_s)).max(0.0);
        self.stats.storage_full = false;
        if self.stats.last_clip.as_ref().is_some_and(|c| c.id == rec.id) {
            self.stats.last_clip = None;
        }
        if self.recent.as_ref().is_some_and(|r| r.id == rec.id) {
            self.recent = None;
        }
        self.manifest_stamp = Self::read_stamp(&self.manifest_path());
        Ok(())
    }

    /// Resolve a safe WAV path inside `audio/` for playback in the local reviewer.
    pub fn resolve_audio_path(&self, id: &str) -> Option<PathBuf> {
        if !is_safe_clip_id(id) {
            return None;
        }
        let candidate = self.audio_dir().join(format!("{id}.wav"));
        candidate.is_file().then_some(candidate)
    }

    /// Export a clean training JSONL ready for Qwen3-ASR / Hugging Face training scripts.
    pub fn export_dataset(
        &mut self,
        include_unverified_clean: bool,
        max_duration_s: Option<f32>,
    ) -> Result<ExportSummary, String> {
        #[derive(Serialize)]
        struct ExportRow<'a> {
            id: &'a str,
            file_name: &'a str,
            text: &'a str,
            language: Option<&'a str>,
            #[serde(skip_serializing_if = "Option::is_none")]
            qwen_target: Option<String>,
            duration_s: f32,
            verified: bool,
        }

        let clips = self.list_clips();
        let selected: Vec<&ClipRecord> = clips
            .iter()
            .filter(|rec| {
                let eligible = rec.verified || (include_unverified_clean && rec.quality == Quality::Clean);
                let fits_len = max_duration_s.is_none_or(|max| rec.duration_s <= max);
                eligible && fits_len && self.resolve_audio_path(&rec.id).is_some()
            })
            .collect();

        fs::create_dir_all(&self.folder)
            .map_err(|e| format!("Create training folder failed: {e}"))?;

        let file_name = if include_unverified_clean {
            "train_ready.jsonl"
        } else {
            "train_verified.jsonl"
        };
        let dst = self.folder.join(file_name);
        let tmp = self.folder.join(format!("{file_name}.tmp"));
        let mut total_seconds = 0.0f64;
        {
            let mut file = File::create(&tmp).map_err(|e| format!("Create export failed: {e}"))?;
            for rec in &selected {
                total_seconds += f64::from(rec.duration_s);
                let qwen_target = rec
                    .language
                    .as_deref()
                    .map(|lang| format!("language {lang}<asr_text>{}", rec.text));
                let row = ExportRow {
                    id: &rec.id,
                    file_name: &rec.file_name,
                    text: &rec.text,
                    language: rec.language.as_deref(),
                    qwen_target,
                    duration_s: rec.duration_s,
                    verified: rec.verified,
                };
                let line =
                    serde_json::to_string(&row).map_err(|e| format!("Serialize export failed: {e}"))?;
                writeln!(file, "{line}").map_err(|e| format!("Write export failed: {e}"))?;
            }
            file.flush().map_err(|e| format!("Flush export failed: {e}"))?;
        }
        fs::rename(&tmp, &dst).map_err(|e| {
            let _ = fs::remove_file(&tmp);
            format!("Save {file_name} failed: {e}")
        })?;

        Ok(ExportSummary {
            file_name: file_name.to_string(),
            path: dst.to_string_lossy().into_owned(),
            count: selected.len(),
            total_seconds: (total_seconds * 100.0).round() / 100.0,
        })
    }

    fn unique_id(&self, audio_dir: &Path, prefix: &str) -> String {
        if !audio_dir.join(format!("{prefix}.wav")).exists() {
            return prefix.to_string();
        }
        for n in 2u32.. {
            let candidate = format!("{prefix}_{n}");
            if !audio_dir.join(format!("{candidate}.wav")).exists() {
                return candidate;
            }
        }
        prefix.to_string()
    }

    fn append_record(&self, record: &ClipRecord) -> Result<(), String> {
        let line = serde_json::to_string(record).map_err(|e| format!("Serialize clip failed: {e}"))?;
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.manifest_path())
            .map_err(|e| format!("Open metadata.jsonl failed: {e}"))?;
        writeln!(file, "{line}").map_err(|e| format!("Write metadata.jsonl failed: {e}"))?;
        file.flush().map_err(|e| format!("Flush metadata.jsonl failed: {e}"))
    }

    fn supersede_and_append(&mut self, prev_id: &str, new_record: &ClipRecord) -> Result<(), String> {
        let mut became_review = false;
        let new_id = new_record.id.clone();
        self.rewrite_manifest_with_extra(
            |mut rec| {
                if rec.id == prev_id {
                    if rec.quality == Quality::Clean {
                        rec.quality = Quality::Review;
                        became_review = true;
                    }
                    if !rec.reasons.iter().any(|r| r == "possible_correction") {
                        rec.reasons.push("possible_correction".to_string());
                    }
                    rec.superseded_by = Some(new_id.clone());
                }
                Some(rec)
            },
            Some(new_record),
        )?;
        if became_review {
            self.stats.clean = self.stats.clean.saturating_sub(1);
            self.stats.review += 1;
        }
        Ok(())
    }

    fn rewrite_manifest(&self, mutate: impl FnMut(ClipRecord) -> Option<ClipRecord>) -> Result<(), String> {
        self.rewrite_manifest_with_extra(mutate, None)
    }

    /// Re-reads `metadata.jsonl` from disk before rewriting so external user edits are preserved.
    fn rewrite_manifest_with_extra(
        &self,
        mut mutate: impl FnMut(ClipRecord) -> Option<ClipRecord>,
        append: Option<&ClipRecord>,
    ) -> Result<(), String> {
        let manifest = self.manifest_path();
        let mut lines = Vec::new();
        if let Ok(file) = File::open(&manifest) {
            for raw in BufReader::new(file).lines().map_while(Result::ok) {
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    continue;
                }
                match serde_json::from_str::<ClipRecord>(trimmed) {
                    Ok(rec) => {
                        if let Some(updated) = mutate(rec) {
                            let serialized = serde_json::to_string(&updated)
                                .map_err(|e| format!("Serialize clip failed: {e}"))?;
                            lines.push(serialized);
                        }
                    }
                    Err(_) => {
                        // Preserve unrecognized lines untouched.
                        lines.push(raw);
                    }
                }
            }
        }
        if let Some(extra) = append {
            let serialized = serde_json::to_string(extra)
                .map_err(|e| format!("Serialize clip failed: {e}"))?;
            lines.push(serialized);
        }

        let tmp = self.folder.join("metadata.jsonl.tmp");
        {
            let mut file = File::create(&tmp).map_err(|e| format!("Create temp manifest failed: {e}"))?;
            for line in &lines {
                writeln!(file, "{line}").map_err(|e| format!("Write temp manifest failed: {e}"))?;
            }
            file.flush().map_err(|e| format!("Flush temp manifest failed: {e}"))?;
        }

        let mut last_err = None;
        for attempt in 0..3 {
            match fs::rename(&tmp, &manifest) {
                Ok(()) => return Ok(()),
                Err(err) => {
                    last_err = Some(err);
                    if attempt < 2 {
                        thread::sleep(Duration::from_millis(20));
                    }
                }
            }
        }
        let _ = fs::remove_file(&tmp);
        Err(format!(
            "Replace metadata.jsonl failed: {}",
            last_err.map(|e| e.to_string()).unwrap_or_default()
        ))
    }
}

pub fn is_safe_clip_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

enum WorkerCmd {
    Save(TrainingConfig, TrainingSample),
    FlagLast,
    DeleteLast,
    Reconfigure(TrainingConfig),
    ListClips(SyncSender<(PathBuf, TrainingStats, Vec<ClipRecord>)>),
    UpdateClip {
        id: String,
        text: String,
        language: Option<String>,
        verified: bool,
        reply: SyncSender<Result<(ClipRecord, TrainingStats), String>>,
    },
    DeleteClip {
        id: String,
        reply: SyncSender<Result<TrainingStats, String>>,
    },
    ResolveAudio {
        id: String,
        reply: SyncSender<Option<PathBuf>>,
    },
    ExportDataset {
        include_unverified_clean: bool,
        max_duration_s: Option<f32>,
        reply: SyncSender<Result<ExportSummary, String>>,
    },
    Shutdown,
}

/// Cloneable client handle used by the local review server to talk to the same serialized worker.
#[derive(Clone)]
pub struct TrainingClient {
    tx: Sender<WorkerCmd>,
}

impl TrainingClient {
    pub fn list_clips(&self) -> Result<(PathBuf, TrainingStats, Vec<ClipRecord>), String> {
        let (reply, rx) = mpsc::sync_channel(1);
        self.tx
            .send(WorkerCmd::ListClips(reply))
            .map_err(|_| "Training worker stopped".to_string())?;
        rx.recv().map_err(|_| "Training worker stopped".to_string())
    }

    pub fn update_clip(
        &self,
        id: String,
        text: String,
        language: Option<String>,
        verified: bool,
    ) -> Result<(ClipRecord, TrainingStats), String> {
        let (reply, rx) = mpsc::sync_channel(1);
        self.tx
            .send(WorkerCmd::UpdateClip {
                id,
                text,
                language,
                verified,
                reply,
            })
            .map_err(|_| "Training worker stopped".to_string())?;
        rx.recv().map_err(|_| "Training worker stopped".to_string())?
    }

    pub fn delete_clip(&self, id: String) -> Result<TrainingStats, String> {
        let (reply, rx) = mpsc::sync_channel(1);
        self.tx
            .send(WorkerCmd::DeleteClip { id, reply })
            .map_err(|_| "Training worker stopped".to_string())?;
        rx.recv().map_err(|_| "Training worker stopped".to_string())?
    }

    pub fn resolve_audio(&self, id: String) -> Option<PathBuf> {
        let (reply, rx) = mpsc::sync_channel(1);
        self.tx.send(WorkerCmd::ResolveAudio { id, reply }).ok()?;
        rx.recv().ok().flatten()
    }

    pub fn export_dataset(
        &self,
        include_unverified_clean: bool,
        max_duration_s: Option<f32>,
    ) -> Result<ExportSummary, String> {
        let (reply, rx) = mpsc::sync_channel(1);
        self.tx
            .send(WorkerCmd::ExportDataset {
                include_unverified_clean,
                max_duration_s,
                reply,
            })
            .map_err(|_| "Training worker stopped".to_string())?;
        rx.recv().map_err(|_| "Training worker stopped".to_string())?
    }
}

/// Non-blocking handle owned by the UI controller. All disk writes run sequentially on one
/// background thread so pasting is never delayed and concurrent dictations never race.
pub struct TrainingRecorder {
    tx: Option<Sender<WorkerCmd>>,
    worker: Option<JoinHandle<()>>,
    stats: Arc<Mutex<TrainingStats>>,
    folder: PathBuf,
}

impl TrainingRecorder {
    pub fn new(config: TrainingConfig) -> Self {
        let folder = resolve_folder(&config.folder);
        let stats = Arc::new(Mutex::new(TrainingStats::default()));
        let (tx, rx) = mpsc::channel();
        let worker_stats = Arc::clone(&stats);
        let worker_folder = folder.clone();
        let worker = thread::spawn(move || {
            let mut store = TrainingStore::new(worker_folder);
            store.load_or_refresh();
            *lock(&worker_stats) = store.stats();

            while let Ok(cmd) = rx.recv() {
                match cmd {
                    WorkerCmd::Save(cfg, sample) => {
                        let _ = store.save(&cfg, sample, SystemTime::now());
                    }
                    WorkerCmd::FlagLast => {
                        store.flag_last_for_review();
                    }
                    WorkerCmd::DeleteLast => {
                        store.delete_last();
                    }
                    WorkerCmd::Reconfigure(cfg) => {
                        let next_folder = resolve_folder(&cfg.folder);
                        if next_folder != store.folder {
                            store = TrainingStore::new(next_folder);
                        }
                        store.load_or_refresh();
                    }
                    WorkerCmd::ListClips(reply) => {
                        let clips = store.list_clips();
                        let st = store.stats();
                        *lock(&worker_stats) = st.clone();
                        let _ = reply.send((store.folder.clone(), st, clips));
                        continue;
                    }
                    WorkerCmd::UpdateClip {
                        id,
                        text,
                        language,
                        verified,
                        reply,
                    } => {
                        let res = store.update_clip(&id, text, language, verified).map(|rec| {
                            let st = store.stats();
                            *lock(&worker_stats) = st.clone();
                            (rec, st)
                        });
                        let _ = reply.send(res);
                        continue;
                    }
                    WorkerCmd::DeleteClip { id, reply } => {
                        let res = store.delete_clip(&id).map(|()| {
                            let st = store.stats();
                            *lock(&worker_stats) = st.clone();
                            st
                        });
                        let _ = reply.send(res);
                        continue;
                    }
                    WorkerCmd::ResolveAudio { id, reply } => {
                        let _ = reply.send(store.resolve_audio_path(&id));
                        continue;
                    }
                    WorkerCmd::ExportDataset {
                        include_unverified_clean,
                        max_duration_s,
                        reply,
                    } => {
                        let _ = reply.send(store.export_dataset(include_unverified_clean, max_duration_s));
                        continue;
                    }
                    WorkerCmd::Shutdown => break,
                }
                *lock(&worker_stats) = store.stats();
            }
        });

        Self {
            tx: Some(tx),
            worker: Some(worker),
            stats,
            folder,
        }
    }

    pub fn client(&self) -> Option<TrainingClient> {
        self.tx.as_ref().map(|tx| TrainingClient { tx: tx.clone() })
    }

    pub fn folder(&self) -> &Path {
        &self.folder
    }

    pub fn stats(&self) -> TrainingStats {
        self.stats
            .try_lock()
            .map(|guard| guard.clone())
            .unwrap_or_default()
    }

    pub fn record(&self, config: TrainingConfig, sample: TrainingSample) {
        if let Some(tx) = &self.tx {
            let _ = tx.send(WorkerCmd::Save(config, sample));
        }
    }

    pub fn flag_last_for_review(&self) {
        if let Some(tx) = &self.tx {
            let _ = tx.send(WorkerCmd::FlagLast);
        }
    }

    pub fn delete_last(&self) {
        if let Some(tx) = &self.tx {
            let _ = tx.send(WorkerCmd::DeleteLast);
        }
    }

    pub fn reconfigure(&mut self, config: TrainingConfig) {
        self.folder = resolve_folder(&config.folder);
        if let Some(tx) = &self.tx {
            let _ = tx.send(WorkerCmd::Reconfigure(config));
        }
    }

    /// Drain any queued save so the last dictation before quitting is never truncated.
    pub fn shutdown(&mut self) {
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(WorkerCmd::Shutdown);
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

impl Drop for TrainingRecorder {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::voice::tests::{play, Part, Part::*};
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_SEQ: AtomicU64 = AtomicU64::new(0);

    fn temp_dir(name: &str) -> PathBuf {
        let n = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("echo_training_{name}_{}_{n}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    fn make_sample(parts: &[Part], text: &str) -> TrainingSample {
        TrainingSample {
            samples: play(parts),
            text: text.to_string(),
            raw_text: None,
            language: Some("English".to_string()),
            model: "Qwen3-ASR-1.7B-Vietnamese-English-v3".to_string(),
            prompt: None,
            faintest: -58.0,
            retried: false,
            model_stuck: false,
        }
    }

    fn cfg(dir: &Path) -> TrainingConfig {
        TrainingConfig {
            folder: dir.to_string_lossy().into_owned(),
            ..Default::default()
        }
    }

    fn t(secs: u64) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(1_798_333_512 + secs)
    }

    #[test]
    fn utc_formatting_handles_epoch_leap_days_and_recent_dates() {
        assert_eq!(format_utc(UNIX_EPOCH), ("19700101_000000_000".into(), "1970-01-01T00:00:00Z".into()));
        // 2000-02-29T12:34:56.789Z = 951827696 s
        let leap_2000 = UNIX_EPOCH + Duration::from_millis(951_827_696_789);
        assert_eq!(format_utc(leap_2000), ("20000229_123456_789".into(), "2000-02-29T12:34:56Z".into()));
        // 2024-02-29T23:59:59Z = 1709251199 s
        let leap_2024 = UNIX_EPOCH + Duration::from_secs(1_709_251_199);
        assert_eq!(format_utc(leap_2024), ("20240229_235959_000".into(), "2024-02-29T23:59:59Z".into()));
    }

    #[test]
    fn trims_silence_strips_stop_click_and_compacts_long_pauses() {
        // Leading 1.5s silence, 1.5s talk, 5s dead-air pause, 1.5s talk, 1s silence + stop click.
        let raw = play(&[Hush(1_500), Talk(1_500), Hush(5_000), Talk(1_500), Hush(1_000), Click, Hush(40)]);
        let cleaned = clean_audio(&raw, -58.0).expect("speech present");
        // Original is ~10.5s; after trimming ends and compacting the 5s pause -> ~4.0s.
        assert!((3.5..=4.6).contains(&cleaned.duration_s), "duration_s={}", cleaned.duration_s);
        assert!(cleaned.pauses_trimmed_s >= 4.0, "pauses_trimmed_s={}", cleaned.pauses_trimmed_s);
        assert!(cleaned.confident_speech);
        assert!(cleaned.snr_db.unwrap() > 15.0, "snr={:?}", cleaned.snr_db);
    }

    #[test]
    fn preserves_speech_when_stopped_mid_word() {
        let raw = play(&[Hush(400), Talk(1_500)]);
        let cleaned = clean_audio(&raw, -58.0).expect("speech present");
        // Should keep the trailing speech all the way to the end instead of cutting 100ms.
        assert!(cleaned.duration_s >= 1.65, "duration_s={}", cleaned.duration_s);
    }

    #[test]
    fn saves_clean_clip_and_writes_hf_audiofolder_jsonl() {
        let dir = temp_dir("clean");
        let mut store = TrainingStore::new(dir.clone());
        let mut sample = make_sample(&[Hush(600), Talk(2_000), Hush(600)], "I want to fix the button.");
        sample.raw_text = Some("I I want to to fix the button.".into());
        sample.prompt = Some("Echo, Qwen3-ASR".into());

        let SaveOutcome::Saved(rec) = store.save(&cfg(&dir), sample, t(0)) else {
            panic!("expected saved clip");
        };
        assert_eq!(rec.quality, Quality::Clean);
        assert!(rec.reasons.is_empty(), "{:?}", rec.reasons);
        assert_eq!(rec.raw_text.as_deref(), Some("I I want to to fix the button."));
        assert_eq!(rec.language.as_deref(), Some("English"));
        assert!(rec.file_name.starts_with("audio/") && rec.file_name.ends_with(".wav"));
        assert!(dir.join(rec.file_name.replace('/', "\\")).is_file());

        let manifest = fs::read_to_string(dir.join("metadata.jsonl")).unwrap();
        let parsed: ClipRecord = serde_json::from_str(manifest.trim()).unwrap();
        assert_eq!(parsed, *rec);
        assert_eq!(store.stats().clean, 1);
        assert_eq!(store.stats().review, 0);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn skips_silence_short_blips_exact_duplicates_and_overrepeated_phrases() {
        let dir = temp_dir("skip");
        let mut store = TrainingStore::new(dir.clone());
        let mut config = cfg(&dir);
        config.max_duplicate_phrases = 2;

        // Pure silence -> skipped
        assert_eq!(
            store.save(&config, make_sample(&[Hush(2_000)], "hello"), t(0)),
            SaveOutcome::Skipped("no_speech")
        );
        // Punctuation only -> skipped
        assert_eq!(
            store.save(&config, make_sample(&[Talk(1_500)], "..."), t(1)),
            SaveOutcome::Skipped("no_words")
        );
        // Too short -> skipped
        config.min_duration_s = 1.0;
        assert_eq!(
            store.save(&config, make_sample(&[Talk(200)], "hi"), t(2)),
            SaveOutcome::Skipped("too_short")
        );
        config.min_duration_s = 0.5;

        // First copy saved
        let audio = play(&[Hush(300), Talk(1_200), Hush(300)]);
        let s1 = TrainingSample { samples: audio.clone(), ..make_sample(&[], "Sounds good.") };
        assert!(matches!(store.save(&config, s1, t(10)), SaveOutcome::Saved(_)));

        // Exact same audio -> duplicate_audio
        let s_dup_audio = TrainingSample { samples: audio, ..make_sample(&[], "Different text.") };
        assert_eq!(store.save(&config, s_dup_audio, t(11)), SaveOutcome::Skipped("duplicate_audio"));

        // Second distinct audio with same normalized phrase -> allowed (cap = 2)
        let s2 = make_sample(&[Hush(300), Talk(1_400), Hush(300)], "sounds good!");
        assert!(matches!(store.save(&config, s2, t(50)), SaveOutcome::Saved(_)));

        // Third distinct audio with same normalized phrase -> skipped (diversity cap!)
        let s3 = make_sample(&[Hush(300), Talk(1_600), Hush(300)], "  Sounds   good  ");
        assert_eq!(store.save(&config, s3, t(90)), SaveOutcome::Skipped("duplicate_phrase"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn flags_acoustic_and_transcript_anomalies_for_review() {
        let dir = temp_dir("anomalies");
        let mut store = TrainingStore::new(dir.clone());
        let config = cfg(&dir);

        // 1. Model stuck in repetition loop
        let mut stuck = make_sample(&[Hush(300), Talk(1_500), Hush(300)], "okay let's do it");
        stuck.model_stuck = true;
        let SaveOutcome::Saved(r1) = store.save(&config, stuck, t(0)) else { panic!() };
        assert_eq!(r1.quality, Quality::Review);
        assert!(r1.reasons.contains(&"model_stuck".to_string()));

        // 2. Clipped microphone audio
        let mut clipped_samples = play(&[Hush(400), Talk(1_200), Hush(400)]);
        for sample in &mut clipped_samples[400 * 16..1_000 * 16] {
            *sample = if *sample >= 0 { i16::MAX } else { i16::MIN };
        }
        let clipped = TrainingSample {
            samples: clipped_samples,
            ..make_sample(&[], "this microphone is way too loud")
        };
        let SaveOutcome::Saved(r2) = store.save(&config, clipped, t(40)) else { panic!() };
        assert_eq!(r2.quality, Quality::Review);
        assert!(r2.reasons.contains(&"clipped".to_string()), "{:?}", r2.reasons);

        // 3. Possible hallucination (20 words in 1.2s of speech)
        let hallucinated = make_sample(
            &[Hush(300), Talk(1_200), Hush(300)],
            "one two three four five six seven eight nine ten eleven twelve thirteen fourteen fifteen sixteen seventeen eighteen",
        );
        let SaveOutcome::Saved(r3) = store.save(&config, hallucinated, t(80)) else { panic!() };
        assert_eq!(r3.quality, Quality::Review);
        assert!(r3.reasons.contains(&"possible_hallucination".to_string()), "{:?}", r3.reasons);

        // 4. Possible omission (4 seconds of active speech, only 1 word)
        let omitted = make_sample(&[Hush(300), Talk(4_500), Hush(300)], "hello");
        let SaveOutcome::Saved(r4) = store.save(&config, omitted, t(120)) else { panic!() };
        assert_eq!(r4.quality, Quality::Review);
        assert!(r4.reasons.contains(&"possible_omission".to_string()), "{:?}", r4.reasons);

        // 5. Too long (> max_clip_seconds)
        let mut short_cap = config.clone();
        short_cap.max_clip_seconds = 3.0;
        let long = make_sample(
            &[Hush(300), Talk(3_600), Hush(300)],
            "this recording is slightly longer than the three second training cap",
        );
        let SaveOutcome::Saved(r5) = store.save(&short_cap, long, t(160)) else { panic!() };
        assert_eq!(r5.quality, Quality::Review);
        assert!(r5.reasons.contains(&"too_long".to_string()), "{:?}", r5.reasons);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn detects_quick_redictation_corrections_and_flags_previous_clip() {
        let dir = temp_dir("correction");
        let mut store = TrainingStore::new(dir.clone());
        let config = cfg(&dir);

        let s1 = make_sample(&[Hush(300), Talk(1_600), Hush(300)], "open the dock file now");
        let SaveOutcome::Saved(r1) = store.save(&config, s1, t(0)) else { panic!() };
        assert_eq!(r1.quality, Quality::Clean);

        // 8 seconds later, user re-dictates almost the same sentence with one word fixed.
        let s2 = make_sample(&[Hush(300), Talk(1_700), Hush(300)], "open the docker file now");
        let SaveOutcome::Saved(r2) = store.save(&config, s2, t(8)) else { panic!() };
        assert_eq!(r2.quality, Quality::Clean);
        assert_eq!(store.stats().clean, 1);
        assert_eq!(store.stats().review, 1);

        // Unrelated sentence 5 seconds later must NOT flag r2.
        let s3 = make_sample(&[Hush(300), Talk(1_800), Hush(300)], "hôm nay thời tiết rất đẹp");
        let SaveOutcome::Saved(r3) = store.save(&config, s3, t(13)) else { panic!() };
        assert_eq!(r3.quality, Quality::Clean);
        assert_eq!(store.stats().clean, 2);
        assert_eq!(store.stats().review, 1);

        let lines: Vec<ClipRecord> = fs::read_to_string(dir.join("metadata.jsonl"))
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[0].quality, Quality::Review);
        assert!(lines[0].reasons.contains(&"possible_correction".to_string()));
        assert_eq!(lines[0].superseded_by.as_deref(), Some(r2.id.as_str()));
        assert_eq!(lines[1].quality, Quality::Clean);
        assert_eq!(lines[2].quality, Quality::Clean);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn supports_flagging_deleting_external_edits_and_storage_cap() {
        let dir = temp_dir("manage");
        let mut store = TrainingStore::new(dir.clone());
        let config = cfg(&dir);

        let SaveOutcome::Saved(r1) =
            store.save(&config, make_sample(&[Hush(300), Talk(1_500), Hush(300)], "first sentence here"), t(0))
        else {
            panic!();
        };
        let SaveOutcome::Saved(r2) =
            store.save(&config, make_sample(&[Hush(300), Talk(1_600), Hush(300)], "second sentence here"), t(40))
        else {
            panic!();
        };

        // Flag last clip (r2) for review.
        assert!(store.flag_last_for_review());
        assert!(!store.flag_last_for_review(), "flagging twice is a no-op");
        assert_eq!((store.stats().clean, store.stats().review), (1, 1));

        // Simulate user manually editing r1's text in metadata.jsonl.
        let manifest = dir.join("metadata.jsonl");
        let edited = fs::read_to_string(&manifest)
            .unwrap()
            .replace("first sentence here", "first corrected sentence");
        fs::write(&manifest, edited).unwrap();

        // Deleting last clip (r2) removes its WAV and preserves the external edit to r1!
        assert!(store.delete_last());
        assert!(!store.delete_last(), "second delete does not eat earlier clips");
        assert!(!dir.join(r2.file_name.replace('/', "\\")).exists());
        assert!(dir.join(r1.file_name.replace('/', "\\")).exists());
        let remaining = fs::read_to_string(&manifest).unwrap();
        assert!(remaining.contains("first corrected sentence"), "{remaining}");
        assert!(!remaining.contains(&r2.id), "{remaining}");

        // Storage cap blocks overflow cleanly without deleting existing data.
        let mut tiny_cap = config.clone();
        tiny_cap.max_storage_mb = 1;
        // Write a 1 MiB placeholder WAV in audio/ to genuinely reach the 1 MiB cap on disk.
        let filler = dir.join("audio").join("_cap_filler.wav");
        fs::write(&filler, vec![0u8; 1024 * 1024]).unwrap();
        store.storage_bytes = 1024 * 1024;
        assert_eq!(
            store.save(&tiny_cap, make_sample(&[Hush(300), Talk(1_400), Hush(300)], "third sentence"), t(90)),
            SaveOutcome::Skipped("storage_full")
        );
        assert!(store.stats().storage_full);

        // Once the user frees space externally, saving resumes without needing a restart.
        fs::remove_file(&filler).unwrap();
        assert!(matches!(
            store.save(&tiny_cap, make_sample(&[Hush(300), Talk(1_400), Hush(300)], "third sentence"), t(91)),
            SaveOutcome::Saved(_)
        ));
        assert!(!store.stats().storage_full);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn vietnamese_and_mixed_similarity_works_properly() {
        let a = normalize_phrase("Hôm nay mình fix bug trong Docker.");
        let b = normalize_phrase("Hôm nay mình fix bug trong Podman.");
        let c = normalize_phrase("Ngày mai chúng ta họp lúc chín giờ.");
        assert!(text_similarity(&a, &b) > 0.65, "sim={}", text_similarity(&a, &b));
        assert!(text_similarity(&a, &c) < 0.2, "sim={}", text_similarity(&a, &c));
    }

    #[test]
    fn background_recorder_drains_saves_and_updates_stats_cleanly() {
        let dir = temp_dir("worker");
        let config = cfg(&dir);
        let mut recorder = TrainingRecorder::new(config.clone());
        // Starting up must not touch disk when no clips have been saved yet.
        assert!(!dir.exists());

        recorder.record(
            config.clone(),
            make_sample(&[Hush(300), Talk(1_500), Hush(300)], "background save test one"),
        );
        recorder.flag_last_for_review();
        recorder.shutdown();

        let stats = recorder.stats();
        assert_eq!((stats.clean, stats.review), (0, 1));
        assert!(stats.last_clip.as_ref().is_some_and(|c| c.user_flagged));

        // Reloading in a fresh recorder picks up existing stats from disk.
        let mut reloaded = TrainingRecorder::new(config);
        reloaded.delete_last();
        reloaded.shutdown();
        let after_delete = reloaded.stats();
        assert_eq!((after_delete.clean, after_delete.review), (0, 0));
        assert!(after_delete.last_clip.is_none());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn verifies_edits_and_exports_qwen_ready_training_jsonl() {
        let dir = temp_dir("verify_export");
        let mut store = TrainingStore::new(dir.clone());
        let config = cfg(&dir);

        let mut stuck = make_sample(&[Hush(300), Talk(1_500), Hush(300)], "open the dock file");
        stuck.model_stuck = true;
        let SaveOutcome::Saved(r1) = store.save(&config, stuck, t(0)) else { panic!() };
        let SaveOutcome::Saved(r2) = store.save(
            &config,
            make_sample(&[Hush(300), Talk(1_600), Hush(300)], "hôm nay trời đẹp quá"),
            t(40),
        ) else {
            panic!()
        };
        assert_eq!((store.stats().verified, store.stats().clean, store.stats().review), (0, 1, 1));

        // Verify r1 with corrected transcript and explicit language.
        let updated = store
            .update_clip(&r1.id, "open the docker file".into(), Some("English".into()), true)
            .unwrap();
        assert!(updated.verified);
        assert_eq!(updated.quality, Quality::Clean);
        assert!(updated.reasons.is_empty());
        assert_eq!((store.stats().verified, store.stats().clean, store.stats().review), (1, 1, 0));

        // Export verified-only -> only r1, with Qwen3-ASR target string.
        let verified_export = store.export_dataset(false, Some(30.0)).unwrap();
        assert_eq!(verified_export.count, 1);
        assert_eq!(verified_export.file_name, "train_verified.jsonl");
        let content = fs::read_to_string(&verified_export.path).unwrap();
        assert!(content.contains("language English<asr_text>open the docker file"), "{content}");
        assert!(!content.contains(&r2.id));

        // Export verified + unverified clean -> both r1 and r2.
        let ready_export = store.export_dataset(true, Some(30.0)).unwrap();
        assert_eq!(ready_export.count, 2);
        assert_eq!(ready_export.file_name, "train_ready.jsonl");

        // Rejects path traversal in audio lookup.
        assert!(store.resolve_audio_path("../metadata.jsonl").is_none());
        assert!(store.resolve_audio_path(&r1.id).is_some());

        let _ = fs::remove_dir_all(&dir);
    }
}
