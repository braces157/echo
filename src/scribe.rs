//! Listens in on a dictation and gets its text from the engine, on a thread of its own.

use crate::audio::{append_tail_silence, encode_pcm16_wav, TARGET_SAMPLE_RATE};
use crate::dictation::{Dictation, Job, Next};
use crate::provider::{engine, ProviderError, TranscriptionProvider, TranscriptionRequest};
use crate::stumbles;
use crate::voice::Voice;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::Arc;

/// What the microphone sends over. If the sender goes away without an end, the recording has
/// been thrown away.
pub enum Sound {
    More(Vec<i16>),
    /// Stop was pressed. The very last sound is still on its way.
    Stop,
    End,
}

pub struct Outcome {
    pub result: Result<String, ProviderError>,
    /// What the model actually wrote, when English stumble tidying changed it.
    pub raw_text: Option<String>,
    /// Canonical language name (e.g. "English", "Vietnamese") if configured or detected.
    pub language: Option<String>,
    /// Whether the model got stuck repeating itself and had to be rescued.
    pub model_stuck: bool,
    /// The whole recording, for another try.
    pub samples: Vec<i16>,
}

pub struct Scribe {
    pub provider: Arc<dyn TranscriptionProvider>,
    pub request_id: u64,
    pub language: Option<String>,
    pub prompt: Option<String>,
    /// Quieter than this many decibels below full scale is never speech.
    pub faintest: f32,
    pub cancelled: Arc<AtomicBool>,
}

impl Scribe {
    /// Follow a recording to its end. `None` if it was thrown away.
    pub fn follow(&self, sound: &Receiver<Sound>) -> Option<Outcome> {
        let ahead = self.provider.works_ahead();
        let mut dictation = Dictation::new(ahead, Voice::new(self.faintest));
        let mut waiting = VecDeque::new();
        let (mut stopping, mut over) = (false, false);
        self.provider.prepare();
        if self.cancelled.load(Ordering::Acquire) {
            return None;
        }
        while !over {
            if self.cancelled.load(Ordering::Acquire) {
                return None;
            }
            // Being asked something can take the engine a while, so take in all that has
            // happened since before deciding what to do next.
            let mut arrived = if waiting.is_empty() {
                sound.recv().map_err(|_| TryRecvError::Disconnected)
            } else {
                sound.try_recv()
            };
            loop {
                match arrived {
                    Ok(Sound::More(samples)) => waiting.push_back(samples),
                    Ok(Sound::Stop) => stopping = true,
                    Ok(Sound::End) => {
                        over = true;
                        break;
                    }
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => return None,
                }
                arrived = sound.try_recv();
            }
            if stopping || over {
                // Asking for all of it at once is quicker now. And whoever has finished talking
                // doesn't have to wait for the silence that is still on its way.
                waiting.drain(..).for_each(|samples: Vec<i16>| dictation.record(&samples));
                over |= dictation.is_quiet();
                continue;
            }
            while let Some(samples) = waiting.pop_front() {
                dictation.record(&samples);
                if self.cancelled.load(Ordering::Acquire) {
                    return None;
                }
                if let Some(job) = dictation.catch_up() {
                    match self.ask(&dictation, &job) {
                        Ok(text) => dictation.answer(job, &text),
                        Err(_) => dictation.hold_back(),
                    }
                    break;
                }
            }
        }
        if self.cancelled.load(Ordering::Acquire) {
            return None;
        }
        Some(self.finish(dictation))
    }

    /// Get the text of a recording that was made earlier.
    pub fn read(&self, samples: &[i16]) -> Outcome {
        let mut dictation = Dictation::new(self.provider.works_ahead(), Voice::new(self.faintest));
        dictation.record(samples);
        self.finish(dictation)
    }

    fn finish(&self, mut dictation: Dictation) -> Outcome {
        let mut raw_text = None;
        let result = loop {
            if !self.provider.is_demo() && !dictation.anything_said() {
                break Ok(String::new());
            }
            match dictation.finish() {
                Next::Done(text) => {
                    if self.should_tidy_english() {
                        let tidied = stumbles::tidy(&text);
                        if tidied.trim() != text.trim() {
                            raw_text = Some(text.trim().to_string());
                        }
                        break Ok(tidied);
                    }
                    break Ok(text);
                }
                Next::Ask(job) => match self.ask(&dictation, &job) {
                    Ok(text) => dictation.answer(job, &text),
                    Err(problem) => break Err(problem),
                },
            }
        };
        let language = self
            .language
            .as_deref()
            .and_then(engine::language_name)
            .map(str::to_string)
            .or_else(|| self.provider.detected_language(self.request_id))
            .or_else(|| self.language.clone());
        Outcome {
            result,
            raw_text,
            language,
            model_stuck: self.provider.was_stuck(self.request_id),
            samples: dictation.into_samples(),
        }
    }

    fn should_tidy_english(&self) -> bool {
        match self.language.as_deref().and_then(engine::language_name) {
            Some("English") => true,
            Some(_) => false,
            None => self.provider.detected_language(self.request_id).as_deref() == Some("English"),
        }
    }

    fn ask(&self, dictation: &Dictation, job: &Job) -> Result<String, ProviderError> {
        let mut sound = dictation.sound(job);
        if !job.is_cut_off() {
            append_tail_silence(&mut sound);
        }
        let request = TranscriptionRequest {
            request_id: self.request_id,
            wav_bytes: encode_pcm16_wav(&sound, TARGET_SAMPLE_RATE),
            duration_ms: job.unknown() as u64 * 1000 / u64::from(TARGET_SAMPLE_RATE),
            language: self.language.clone(),
            prompt: self.prompt.clone(),
            known: job.known.clone(),
        };
        self.provider.transcribe(&request, &self.cancelled)
    }
}

/// A line from the microphone to a scribe.
pub fn line() -> (mpsc::Sender<Sound>, Receiver<Sound>) {
    mpsc::channel()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::ProviderStatus;
    use crate::voice::tests::{play, Part, Part::*};
    use std::sync::atomic::Ordering;
    use std::sync::Mutex;
    use std::thread;
    use std::time::{Duration, Instant};

    /// Says how much it heard, after thinking about it.
    struct Counting {
        thinks: Duration,
        ahead: bool,
        fails: AtomicBool,
        asked: Mutex<Vec<u64>>,
    }

    impl Counting {
        fn new(thinks: u64, ahead: bool) -> Arc<Self> {
            Arc::new(Self {
                thinks: Duration::from_millis(thinks),
                ahead,
                fails: AtomicBool::new(false),
                asked: Mutex::default(),
            })
        }
    }

    impl TranscriptionProvider for Counting {
        fn display_name(&self) -> String {
            String::new()
        }
        fn works_ahead(&self) -> bool {
            self.ahead
        }
        fn status(&self) -> ProviderStatus {
            ProviderStatus::Ready
        }
        fn transcribe(
            &self,
            request: &TranscriptionRequest,
            _: &Arc<AtomicBool>,
        ) -> Result<String, ProviderError> {
            thread::sleep(self.thinks);
            self.asked.lock().unwrap().push(request.duration_ms);
            if self.fails.load(Ordering::Relaxed) {
                return Err(ProviderError::new("No", "No", true));
            }
            Ok(format!("{:.1}s", request.duration_ms as f64 / 1000.0))
        }
    }

    fn scribe(provider: &Arc<Counting>) -> Scribe {
        Scribe {
            provider: Arc::clone(provider) as Arc<dyn TranscriptionProvider>,
            request_id: 1,
            language: None,
            prompt: None,
            faintest: -58.0,
            cancelled: Arc::default(),
        }
    }

    /// How long the last sound is on its way. Far longer than in reality, to tell who waits for it.
    const LATE: Duration = Duration::from_millis(400);

    /// Dictate in real time and measure how long the text takes after the end.
    fn dictate(provider: &Arc<Counting>, parts: &[Part]) -> (Outcome, Duration) {
        let (microphone, sound) = line();
        let scribe = scribe(provider);
        let listening = thread::spawn(move || {
            let outcome = scribe.follow(&sound).unwrap();
            (outcome, Instant::now())
        });
        let start = Instant::now();
        for (n, chunk) in play(parts).chunks(160).enumerate() {
            let due = Duration::from_millis(10 * n as u64);
            thread::sleep(due.saturating_sub(start.elapsed()));
            microphone.send(Sound::More(chunk.to_vec())).unwrap();
        }
        let stopped = Instant::now();
        microphone.send(Sound::Stop).unwrap();
        thread::sleep(LATE);
        // By then nobody may be listening any more.
        let _ = microphone.send(Sound::More(play(&[Hush(30)])));
        let _ = microphone.send(Sound::End);
        let (outcome, ready) = listening.join().unwrap();
        (outcome, ready - stopped)
    }

    #[test]
    fn nobody_waits_for_a_text_that_was_worked_out_ahead() {
        let engine = Counting::new(300, true);
        let (outcome, waited) = dictate(&engine, &[Talk(850), Hush(1_150)]);
        // The words and a moment to be sure that they were the last.
        assert_eq!(outcome.result.unwrap(), "1.0s");
        // Not even for the last bit of silence.
        assert_eq!(outcome.samples.len(), 2_000 * 16);
        assert!(waited < engine.thinks.min(LATE), "waited {waited:?}");
        assert_eq!(engine.asked.lock().unwrap().len(), 1);
    }

    #[test]
    fn stopping_in_the_middle_of_a_word_keeps_all_of_it() {
        let engine = Counting::new(10, true);
        let (outcome, waited) = dictate(&engine, &[Talk(850)]);
        assert_eq!(outcome.samples.len(), 880 * 16);
        assert_eq!(outcome.result.unwrap(), "0.9s");
        assert!(waited >= LATE);
        assert_eq!(engine.asked.lock().unwrap().len(), 1);
    }

    #[test]
    fn words_said_while_the_engine_is_busy_are_in_the_text() {
        let engine = Counting::new(300, true);
        let parts = [Talk(600), Hush(300), Talk(900), Hush(100)];
        let (outcome, _) = dictate(&engine, &parts);
        // The guess covers the first words only, so the end asks for all of it.
        assert_eq!(outcome.result.unwrap(), "1.9s");
        assert_eq!(engine.asked.lock().unwrap().len(), 2);
    }

    #[test]
    fn other_engines_are_asked_once() {
        let engine = Counting::new(10, false);
        let (outcome, _) = dictate(&engine, &[Talk(500), Hush(400), Talk(300), Hush(400)]);
        assert_eq!(outcome.result.unwrap(), "1.6s");
        assert_eq!(*engine.asked.lock().unwrap(), [1_600]);
    }

    #[test]
    fn a_failure_keeps_the_recording_for_another_try() {
        let engine = Counting::new(5, true);
        engine.fails.store(true, Ordering::Relaxed);
        let parts = [Talk(500), Hush(400), Talk(300), Hush(400)];
        let (outcome, _) = dictate(&engine, &parts);
        assert_eq!(outcome.result.unwrap_err().short_message, "No");
        // It is not asked again and again: once ahead, and once at the end.
        assert_eq!(engine.asked.lock().unwrap().len(), 2);

        engine.fails.store(false, Ordering::Relaxed);
        assert_eq!(scribe(&engine).read(&outcome.samples).result.unwrap(), "1.5s");
    }

    #[test]
    fn stumbles_are_tidied_up_in_english_only() {
        struct Stumbling(Option<&'static str>);
        impl TranscriptionProvider for Stumbling {
            fn display_name(&self) -> String {
                String::new()
            }
            fn status(&self) -> ProviderStatus {
                ProviderStatus::Ready
            }
            fn transcribe(&self, _: &TranscriptionRequest, _: &Arc<AtomicBool>) -> Result<String, ProviderError> {
                Ok("to to".into())
            }
            fn detected_language(&self, _: u64) -> Option<String> {
                self.0.map(str::to_string)
            }
        }
        let read = |language: Option<&str>, detected: Option<&'static str>| {
            let mut scribe = scribe(&Counting::new(0, false));
            scribe.provider = Arc::new(Stumbling(detected));
            scribe.language = language.map(Into::into);
            scribe.read(&play(&[Talk(500)]))
        };
        let en = read(Some("en"), None);
        assert_eq!(en.result.unwrap(), "to");
        assert_eq!(en.raw_text.as_deref(), Some("to to"));
        assert_eq!(en.language.as_deref(), Some("English"));

        let vi = read(Some("vi"), Some("English"));
        assert_eq!(vi.result.unwrap(), "to to");
        assert_eq!(vi.raw_text, None);
        assert_eq!(vi.language.as_deref(), Some("Vietnamese"));

        let auto_unknown = read(None, None);
        assert_eq!(auto_unknown.result.unwrap(), "to to");
        assert_eq!(auto_unknown.raw_text, None);
        assert_eq!(auto_unknown.language, None);

        let auto_en = read(None, Some("English"));
        assert_eq!(auto_en.result.unwrap(), "to");
        assert_eq!(auto_en.raw_text.as_deref(), Some("to to"));
        assert_eq!(auto_en.language.as_deref(), Some("English"));

        let auto_vi = read(None, Some("Vietnamese"));
        assert_eq!(auto_vi.result.unwrap(), "to to");
        assert_eq!(auto_vi.raw_text, None);
        assert_eq!(auto_vi.language.as_deref(), Some("Vietnamese"));
    }

    #[test]
    fn final_decode_appends_half_second_trailing_silence_without_mutating_saved_audio() {
        struct CaptureWav(Mutex<Vec<Vec<u8>>>);
        impl TranscriptionProvider for CaptureWav {
            fn display_name(&self) -> String {
                String::new()
            }
            fn status(&self) -> ProviderStatus {
                ProviderStatus::Ready
            }
            fn transcribe(&self, request: &TranscriptionRequest, _: &Arc<AtomicBool>) -> Result<String, ProviderError> {
                self.0.lock().unwrap().push(request.wav_bytes.clone());
                Ok("ok".into())
            }
        }
        let provider = Arc::new(CaptureWav(Mutex::default()));
        let mut scribe = scribe(&Counting::new(0, false));
        scribe.provider = Arc::clone(&provider) as Arc<dyn TranscriptionProvider>;
        let speech = play(&[Talk(500)]);
        let outcome = scribe.read(&speech);
        assert_eq!(outcome.samples.len(), speech.len(), "saved training audio stays unpadded");
        let wavs = provider.0.lock().unwrap();
        assert_eq!(wavs.len(), 1);
        let pcm = &wavs[0][44..];
        let expected_samples = speech.len() + crate::audio::TAIL_SILENCE_SAMPLES;
        assert_eq!(pcm.len(), expected_samples * 2);
        assert!(pcm[speech.len() * 2..].iter().all(|&b| b == 0), "trailing 0.5 s pad is pure zero silence");
    }

    #[test]
    fn silence_and_thrown_away_recordings_ask_nothing() {
        let engine = Counting::new(5, true);
        let (outcome, _) = dictate(&engine, &[Hush(700)]);
        assert_eq!(outcome.result.unwrap(), "");

        let (microphone, sound) = line();
        microphone.send(Sound::More(play(&[Hush(500)]))).unwrap();
        drop(microphone);
        assert!(scribe(&engine).follow(&sound).is_none());
        assert!(engine.asked.lock().unwrap().is_empty());
    }
}
