//! Works out what is being said while it is still being said.
//!
//! Every pause is a chance to catch up: the engine is asked for the text so far, and unless
//! something more is said, that text is ready before Stop is even pressed.
//!
//! The engine gets to hear all of it from the beginning every time. Cut off from what came before,
//! a model has to get used to the voice and find into the sentence all over again, and gets more
//! words wrong. It doesn't have to write all of it again, though. What is said next can change the
//! last few words, but hardly those before them, so the next answer goes on from there.
//!
//! At some point a long dictation leaves its beginning behind. That way the wait at the end stays
//! the same whether it took five seconds or five minutes.
//!
//! This only decides what to ask and when. [`crate::scribe`] does the asking.

use crate::audio::TARGET_SAMPLE_RATE;
use crate::voice::Voice;
use std::collections::VecDeque;
use std::ops::Range;

const SECOND: usize = TARGET_SAMPLE_RATE as usize;

/// Quiet for this long may be the end. Most of the time it isn't, and the engine has worked for
/// nothing, but when it is, nobody has to wait.
const PAUSE: usize = SECOND * 3 / 20;
/// Somebody who talks on without a pause is followed at this distance. It leaves less to do at
/// the end, because most of it is written by then.
const BEHIND: usize = 4 * SECOND;
/// So many words at the end of an answer can still change with what is said next. The engine has
/// written them before, so having them checked once more takes hardly any time.
const OPEN: usize = 8;
/// Silence left around what was said. More of it only takes time, and models make up words for it.
const MARGIN: usize = SECOND * 3 / 10;
/// The key or button that stops the recording can be heard right before it ends.
const STOP_CLICK: usize = SECOND / 10;
/// Before the engine has to hear more than this, half of it is left behind. Matches four full
/// 8-second audio windows (32 s), covering Qwen3-ASR v6's 15–30 s long prompts cleanly.
const LONG: usize = 32 * SECOND;
/// The engine has no room for more than this at once.
const MOST: usize = 40 * SECOND;
/// The same for the text it is given, in bytes. The more of those a letter takes, the more room a
/// model usually needs for it as well.
const MOST_TEXT: usize = 1_000;

/// Something for the engine to turn into text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Job {
    /// Stretches of the recording, without the long silences between them. The last one is new.
    sound: Vec<Range<usize>>,
    /// The text of its beginning, which is final. The answer goes on from there.
    pub known: String,
    /// Everything up to here is covered.
    covers: usize,
    /// It may end in the middle of a word.
    cut_off: bool,
}

impl Job {
    /// How much of the recording the answer is about.
    pub fn unknown(&self) -> usize {
        let new = self.sound.last().map_or(0, Range::len);
        if self.known.is_empty() { self.sound.iter().map(Range::len).sum() } else { new }
    }

    /// Whether this job was cut mid-speech during continuous dictation (never a final utterance).
    pub fn is_cut_off(&self) -> bool {
        self.cut_off
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Next {
    Ask(Job),
    /// This is everything that was said.
    Done(String),
}

/// Something the engine has listened to.
struct Stretch {
    sound: Range<usize>,
    /// How many words were said before it.
    words: usize,
}

pub struct Dictation {
    samples: Vec<i16>,
    voice: Voice,
    /// The engine may be asked before the recording is over.
    ahead: bool,
    /// Asking ahead went wrong, so the rest waits for the end.
    held_back: bool,
    /// What the engine will listen to again with the next question.
    heard: VecDeque<Stretch>,
    /// How far into the recording the text reaches, and whether it may end in the middle of a word.
    covered: usize,
    cut_off: bool,
    /// The final text, without a full stop or comma at its end: that is up to what follows.
    settled: String,
    /// What follows, according to the last answer.
    open: String,
}

impl Dictation {
    pub fn new(ahead: bool, voice: Voice) -> Self {
        Self {
            samples: Vec::with_capacity(20 * SECOND),
            voice,
            ahead,
            held_back: false,
            heard: VecDeque::new(),
            covered: 0,
            cut_off: false,
            settled: String::new(),
            open: String::new(),
        }
    }

    pub fn into_samples(self) -> Vec<i16> {
        self.samples
    }

    /// Everything the engine has to listen to for a job.
    pub fn sound(&self, job: &Job) -> Vec<i16> {
        job.sound.iter().flat_map(|range| &self.samples[range.clone()]).copied().collect()
    }

    pub fn anything_said(&self) -> bool {
        self.voice.maybe_spoken(0..self.samples.len()).is_some()
    }

    pub fn record(&mut self, samples: &[i16]) {
        self.samples.extend_from_slice(samples);
        self.voice.hear(samples);
    }

    /// Whether nobody is saying anything at this moment.
    pub fn is_quiet(&self) -> bool {
        const A_MOMENT: usize = SECOND / 10;

        self.quiet().is_none_or(|quiet| quiet >= A_MOMENT)
    }

    /// For how long nothing was said, unless that was before the last question already.
    fn quiet(&self) -> Option<usize> {
        self.voice.quiet_since(self.heard.back().map_or(self.covered, |last| last.sound.start))
    }

    /// Whether there is something worth asking while the recording goes on.
    pub fn catch_up(&mut self) -> Option<Job> {
        let now = self.samples.len();
        if !self.ahead || self.held_back {
            return None;
        }
        if let Some(job) = self.overdue() {
            return Some(job);
        }
        let quiet = self.quiet()?;
        if quiet >= PAUSE {
            let news = self.cut_off || self.covered < now.saturating_sub(quiet);
            return news.then(|| self.job(now, false, LONG));
        }
        let begun = self.voice.spoken(self.covered..now).map_or(now, |spoken| spoken.start);
        (now - begun >= BEHIND).then(|| self.job(now, true, LONG))
    }

    /// The recording is over: its text, or what has to be asked to get there.
    pub fn finish(&mut self) -> Next {
        let now = self.samples.len();
        if let Some(job) = self.overdue() {
            return Next::Ask(job);
        }
        let before_click = now.saturating_sub(STOP_CLICK);
        let news = self.voice.maybe_spoken(self.covered.min(before_click)..before_click).is_some();
        // An engine that is asked only once gets all of it, and decides for itself.
        let all_at_once = !self.ahead && self.heard.is_empty();
        if all_at_once || self.cut_off || news {
            return Next::Ask(self.job(now, false, MOST));
        }
        Next::Done(format!("{}{}", self.settled, self.open))
    }

    pub fn answer(&mut self, job: Job, text: &str) {
        let words = self.words();
        let text = text.trim_end();
        self.open = if text.is_empty() {
            // The full stop stays if there is nothing after it.
            if word_ends(&self.open).is_empty() { std::mem::take(&mut self.open) } else { String::new() }
        } else if job.known.is_empty() {
            let end: String = self.open.chars().take_while(|&c| is_loose(c)).collect();
            join(&(self.settled.clone() + &end), text).split_off(self.settled.len())
        } else {
            // It goes on right behind what is known, with a space or a comma of its own.
            text.to_string()
        };
        self.heard.extend(job.sound.last().map(|new| Stretch { sound: new.clone(), words }));
        (self.covered, self.cut_off) = (job.covers, job.cut_off);
        self.settle(OPEN);
    }

    /// The engine had no answer. The end will ask again.
    pub fn hold_back(&mut self) {
        self.held_back = true;
    }

    /// The final text of what the engine will listen to again.
    fn known(&self) -> &str {
        after(&self.settled, self.heard.front().map_or_else(|| self.words(), |first| first.words))
    }

    /// How many words there are so far.
    fn words(&self) -> usize {
        word_ends(&self.settled).len() + word_ends(&self.open).len()
    }

    /// Nothing but the last few words can still change.
    fn settle(&mut self, last: usize) {
        let ends = word_ends(&self.open);
        if let Some(&end) = ends.iter().rev().nth(last) {
            self.settled.extend(self.open.drain(..end));
        }
    }

    /// An engine that wasn't ready in time gets what it has missed in steps.
    fn overdue(&mut self) -> Option<Job> {
        while self.ahead && self.samples.len() - self.covered > LONG {
            let step = self.covered + LONG / 4..self.covered + LONG / 2;
            let cut = self.voice.quietest(step);
            if self.voice.maybe_spoken(self.covered..cut).is_some() {
                return Some(self.job(cut, false, LONG));
            }
            // Whoever is still thinking about what to say hasn't said anything.
            self.covered = cut;
        }
        None
    }

    /// Ask for the text up to `end`. If that is more than `most` to listen to, the beginning goes.
    fn job(&mut self, end: usize, cut_off: bool, most: usize) -> Job {
        let from = self.heard.back().map_or(0, |last| last.sound.end);
        let mut new = from.max(self.covered.saturating_sub(MARGIN))..end;
        if self.ahead {
            if let Some(spoken) = self.voice.maybe_spoken(new.clone()) {
                new.start = new.start.max(spoken.start.saturating_sub(MARGIN));
                new.end = new.end.min(spoken.end + MARGIN);
            }
        }
        self.leave_behind(new.len(), most);
        Job {
            known: self.known().to_string(),
            sound: self.heard.iter().map(|stretch| stretch.sound.clone()).chain([new]).collect(),
            covers: end,
            cut_off,
        }
    }

    fn leave_behind(&mut self, new: usize, most: usize) {
        let too_long = |now: &Self, sound: usize, text: usize| {
            now.heard.iter().map(|stretch| stretch.sound.len()).sum::<usize>() > sound || now.known().len() > text
        };
        if !too_long(self, most.saturating_sub(new), MOST_TEXT) {
            return;
        }
        // The engine has to listen to the rest as if it was new, so this has to last for a while.
        while too_long(self, (LONG / 2).min(MOST.saturating_sub(new)), MOST_TEXT / 2) {
            self.heard.pop_front();
        }
        // It can't change its mind about what it doesn't get to hear any more.
        let words = self.words();
        self.settle(self.heard.front().map_or(0, |first| words - first.words.min(words)));
    }
}

/// A comma or full stop. Whether it is right depends on what is said next, so that decides about it.
fn is_loose(c: char) -> bool {
    c.is_whitespace() || ".,?!;:…。，？！、；：".contains(c)
}

/// Written without spaces between words.
fn is_spaceless(c: char) -> bool {
    matches!(c, '\u{3000}'..='\u{9FFF}' | '\u{F900}'..='\u{FAFF}' | '\u{FF00}'..='\u{FFEF}' | '\u{0E00}'..='\u{0E7F}')
}

/// How many spoken units (words in spaced scripts, characters in CJK/Thai) are in `text`.
pub fn word_count(text: &str) -> usize {
    word_ends(text).len()
}

/// Where each word of a text ends. If there are no spaces between them, every letter is one.
fn word_ends(text: &str) -> Vec<usize> {
    let mut ends = Vec::new();
    let mut inside = false;
    for (at, c) in text.char_indices() {
        if is_loose(c) {
            inside = false;
            continue;
        }
        if inside && !is_spaceless(c) {
            ends.pop();
        }
        ends.push(at + c.len_utf8());
        inside = !is_spaceless(c);
    }
    ends
}

/// A text without its first few words.
fn after(text: &str, words: usize) -> &str {
    let end = words.checked_sub(1).map_or(0, |last| word_ends(text).get(last).copied().unwrap_or(text.len()));
    text[end..].trim_start_matches(is_loose)
}

/// Two texts in a row.
fn join(text: &str, more: &str) -> String {
    let (text, more) = (text.trim_end(), more.trim());
    let spaceless = |c: Option<char>| c.is_none_or(is_spaceless);
    let space = if spaceless(text.chars().last()) && spaceless(more.chars().next()) || text.is_empty() { "" } else { " " };
    format!("{text}{space}{more}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::voice::tests::{play, Part, Part::*};

    const MS: usize = SECOND / 1000;
    /// How long it takes to say a word.
    const WORD: usize = 400;

    fn dictation() -> Dictation {
        Dictation::new(true, Voice::new(-58.0))
    }

    /// All words in `parts`, and where the middle of each is.
    fn words(parts: &[Part]) -> Vec<(String, usize)> {
        let (mut at, mut words) = (0, Vec::new());
        for part in parts {
            let ms = match *part {
                Talk(ms) => {
                    for n in 0..ms / WORD {
                        words.push((format!("w{}", words.len()), (at + n * WORD + WORD / 2) * MS));
                    }
                    ms
                }
                Hush(ms) | Mumble(ms) | Fan(ms) => ms,
                Click => 20,
            };
            at += ms;
        }
        words
    }

    fn all(words: &[(String, usize)]) -> String {
        words.iter().map(|(word, _)| word.as_str()).collect::<Vec<_>>().join(" ") + "."
    }

    /// What an engine that never mishears answers, with the full stop that some put after everything.
    fn hear(words: &[(String, usize)], job: &Job) -> String {
        let in_sound = |at: &usize| job.sound.iter().any(|range| range.contains(at));
        let heard: Vec<&str> =
            words.iter().filter(|(_, at)| in_sound(at)).map(|(word, _)| word.as_str()).collect();
        let known = job.known.split_whitespace().count();
        assert_eq!(job.known, heard[..known].join(" "), "this is what its sound begins with: {:?}", job.sound);
        let space = if known == 0 { "" } else { " " };
        if known == heard.len() { ".".into() } else { format!("{space}{}.", heard[known..].join(" ")) }
    }

    /// Speak into a dictation and answer whatever it asks. Every answer takes a while.
    fn speak(
        dictation: &mut Dictation,
        parts: &[Part],
        thinks: usize,
        mut reply: impl FnMut(&Job) -> String,
    ) -> Vec<Job> {
        let mut asked: Vec<Job> = Vec::new();
        let mut thinking = 0;
        for chunk in play(parts).chunks(10 * MS) {
            dictation.record(chunk);
            if thinking > 0 {
                thinking -= 10;
            } else if let Some(job) = dictation.catch_up() {
                let text = reply(&job);
                dictation.answer(job.clone(), &text);
                asked.push(job);
                thinking = thinks;
            }
        }
        asked
    }

    /// Press Stop. Returns the text and what had to be asked for it.
    fn stop(dictation: &mut Dictation, mut reply: impl FnMut(&Job) -> String) -> (String, Vec<Job>) {
        let mut asked = Vec::new();
        loop {
            match dictation.finish() {
                Next::Done(text) => return (text, asked),
                Next::Ask(job) => {
                    let text = reply(&job);
                    dictation.answer(job.clone(), &text);
                    asked.push(job);
                }
            }
        }
    }

    fn near(range: &Range<usize>, start: usize, end: usize) -> bool {
        (range.start / MS).abs_diff(start) <= 60 && (range.end / MS).abs_diff(end) <= 60
    }

    fn length(job: &Job) -> usize {
        job.sound.iter().map(Range::len).sum()
    }

    #[test]
    fn the_text_is_ready_before_stop() {
        let mut dictation = dictation();
        let asked = speak(&mut dictation, &[Hush(400), Talk(2_000), Hush(900)], 0, |_| "hello there".into());
        // Asked once, right after the last word.
        assert!(asked.len() == 1 && near(&asked[0].sound[0], 100, 2_550), "{asked:?}");
        assert_eq!(dictation.finish(), Next::Done("hello there".into()));
    }

    #[test]
    fn whatever_is_said_after_a_guess_is_never_lost() {
        for last_words in [100, 150, 400, 3_000] {
            for stopped_after in [0, 40, 80] {
                let mut dictation = dictation();
                speak(&mut dictation, &[Talk(2_000), Hush(400)], 0, |_| "one two three".into());
                let rest = [Talk(last_words), Hush(stopped_after), Hush(STOP_CLICK / MS)];
                // It may just be recognized as a pause before that.
                let mut asked = speak(&mut dictation, &rest, 0, |_| "all of it".into());
                let (text, last) = stop(&mut dictation, |_| "all of it".into());
                asked.extend(last);
                assert_eq!((text.as_str(), asked.len()), ("all of it", 1), "{last_words} ms of speech were dropped");
                let (first, last) = (&asked[0].sound[0], &asked[0].sound[1]);
                assert!(first.start < 60 * MS && last.start <= first.end.max(2_100 * MS), "{:?}", asked[0].sound);
                assert!(last.end / MS + 60 >= 2_400 + last_words, "{:?}", asked[0].sound);
            }
        }
    }

    #[test]
    fn a_click_on_stop_is_not_a_word() {
        let mut dictation = dictation();
        speak(&mut dictation, &[Talk(2_000), Hush(900), Click, Hush(60)], 0, |_| "done".into());
        assert_eq!(dictation.finish(), Next::Done("done".into()));
    }

    #[test]
    fn the_last_words_can_still_change() {
        let mut dictation = dictation();
        let answers = [
            "Well, back then I was only in the six.",
            ", back then I was only in sixth grade there.",
            " then I was only in sixth grade there, I think.",
        ];
        let mut answers = answers.into_iter();
        let parts = [Talk(2_000), Hush(500), Talk(2_000), Hush(500), Talk(1_000), Hush(500)];
        let asked = speak(&mut dictation, &parts, 0, |_| answers.next().unwrap().into());
        // What comes before the last eight of them is final.
        assert_eq!(asked.iter().map(|job| job.known.as_str()).collect::<Vec<_>>(), ["", "Well", "Well, back"]);
        // Every question begins with the sound of the one before it, so an engine can remember that.
        assert!(asked[1].sound.starts_with(&asked[0].sound) && asked[2].sound.starts_with(&asked[1].sound));
        assert_eq!(dictation.finish(), Next::Done("Well, back then I was only in sixth grade there, I think.".into()));
    }

    #[test]
    fn what_follows_decides_how_a_sentence_ends() {
        for (more, text) in [
            (". Good night, everybody.", "It is late. Good night, everybody."),
            (", but not for me.", "It is late, but not for me."),
            (" tonight", "It is late tonight"),
            (".", "It is late."),
            ("", "It is late!"),
        ] {
            let mut dictation = dictation();
            speak(&mut dictation, &[Talk(2_000), Hush(500)], 0, |_| "It is late!".into());
            dictation.settle(0);
            speak(&mut dictation, &[Talk(1_000), Hush(500)], 0, |job| {
                assert_eq!(job.known, "It is late");
                more.into()
            });
            assert_eq!(dictation.finish(), Next::Done(text.into()));
        }
    }

    #[test]
    fn no_word_is_lost_or_said_twice() {
        let mut random = 7u32;
        let mut up_to = |most: usize| {
            random = random.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (random >> 8) as usize % most
        };
        for _ in 0..12 {
            let mut parts = Vec::new();
            for _ in 0..2 + up_to(25) {
                parts.push(Talk(WORD * (1 + if up_to(12) == 0 { 90 } else { up_to(20) })));
                parts.push(Hush(match up_to(12) {
                    0 => 45_000,
                    1..3 => 3_000,
                    _ => 60 + up_to(900),
                }));
            }
            let (words, thinks) = (words(&parts), [0, 400, 3_000][up_to(3)]);
            let mut dictation = dictation();
            let mut asked = speak(&mut dictation, &parts, thinks, |job| hear(&words, job));
            let (text, last) = stop(&mut dictation, |job| hear(&words, job));
            assert_eq!(text, all(&words), "{parts:?}");
            asked.extend(last);
            for job in &asked {
                assert!(length(job) <= MOST, "the engine has no room for {} ms", length(job) / MS);
                assert!(job.sound.windows(2).all(|pair| pair[0].end <= pair[1].start), "{:?}", job.sound);
            }
        }
    }

    #[test]
    fn a_long_dictation_leaves_its_beginning_behind() {
        let parts = [Talk(5_600), Hush(400)].repeat(50);
        let words = words(&parts);
        let mut dictation = dictation();
        let asked = speak(&mut dictation, &parts, 300, |job| hear(&words, job));
        assert!(asked.iter().all(|job| length(job) <= LONG));
        // There is always something before what is new. The engine has to listen to all of it again
        // whenever its beginning changes, so that doesn't happen all the time.
        assert!(asked.iter().skip(1).all(|job| job.sound.len() > 1 && !job.known.is_empty()));
        let changes = asked.windows(2).filter(|pair| pair[0].sound[0].start != pair[1].sound[0].start).count();
        assert!((15..=300 / 13).contains(&changes), "{changes} times in five minutes");
        // Least of all when somebody is waiting for the text.
        speak(&mut dictation, &[Talk(3_000)], 300, |_| panic!("no pause yet"));
        let (_, last) = stop(&mut dictation, |job| hear(&words, job));
        assert_eq!(last.len(), 1);
        assert_eq!(last[0].sound[0].start, asked.last().unwrap().sound[0].start);
    }

    #[test]
    fn so_does_one_with_a_lot_of_text() {
        let parts = [Talk(5_600), Hush(400)].repeat(12);
        let mut words = words(&parts);
        words.iter_mut().for_each(|(word, _)| *word = word.repeat(12));
        let mut dictation = dictation();
        let asked = speak(&mut dictation, &parts, 300, |job| hear(&words, job));
        assert!(asked.iter().all(|job| job.known.len() <= MOST_TEXT));
        assert!(asked.iter().skip(1).all(|job| job.sound.len() > 1), "there is always something before it");
        assert_eq!(stop(&mut dictation, |job| hear(&words, job)).0, all(&words));
    }

    #[test]
    fn somebody_who_never_pauses_is_followed_along() {
        let parts = [Hush(500), Talk(9_600)];
        let words = words(&parts);
        let mut dictation = dictation();
        let asked = speak(&mut dictation, &parts, 0, |job| hear(&words, job));
        // Every four seconds
        assert_eq!(asked.len(), 2);
        assert!(near(&asked[0].sound[0], 200, 4_500) && near(&asked[1].sound[1], 4_500, 8_500), "{asked:?}");
        // A word may have been cut in half, so what was heard then is never the last word on it.
        let (text, last) = stop(&mut dictation, |job| hear(&words, job));
        assert!(last.len() == 1 && near(&last[0].sound[2], 8_500, 10_100), "{last:?}");
        assert_eq!(text, all(&words));

        let mut dictation = Dictation::new(true, Voice::new(-58.0));
        let asked = speak(&mut dictation, &[Talk(4_020), Hush(400)], 0, |job| format!("{}", job.cut_off));
        assert_eq!(asked.len(), 2, "{asked:?}");
        assert_eq!(dictation.finish(), Next::Done("false".into()));
    }

    #[test]
    fn an_engine_that_was_not_ready_in_time_gets_it_in_steps() {
        let parts = [Talk(9_200), Hush(600)].repeat(7);
        let words = words(&parts);
        let mut dictation = dictation();
        dictation.record(&play(&parts));
        dictation.hold_back();
        assert_eq!(dictation.catch_up(), None);
        let (text, asked) = stop(&mut dictation, |job| hear(&words, job));
        assert_eq!(text, all(&words));
        assert!((3..=6).contains(&asked.len()), "{} questions", asked.len());
        assert!(asked.iter().all(|job| length(job) <= MOST));
        assert!(asked[1..].iter().all(|job| !job.known.is_empty()), "each goes on from the one before");
    }

    #[test]
    fn silence_is_not_sent() {
        let mut silent = dictation();
        assert!(speak(&mut silent, &[Hush(5_000)], 0, |_| panic!()).is_empty());
        assert!(!silent.anything_said());
        assert_eq!(silent.finish(), Next::Done(String::new()));

        // A mumble might be a word, so that is.
        let mut unsure = dictation();
        let parts = [Talk(1_000), Hush(2_000), Mumble(900), Talk(1_000), Hush(500)];
        let asked = speak(&mut unsure, &parts, 0, |_| "well".into());
        assert!(asked.len() == 2 && near(&asked[1].sound[1], 2_700, 5_050), "{asked:?}");

        // Neither is a long think before, between and after sentences.
        for think in [8_000, 70_000] {
            let mut thoughtful = dictation();
            let parts = [Hush(think), Talk(1_000), Hush(think), Talk(1_000), Hush(think)];
            let asked = speak(&mut thoughtful, &parts, 0, |_| "so".into());
            assert_eq!(asked.len(), 2, "{asked:?}");
            assert!(near(&asked[1].sound[0], think - 300, think + 1_150), "{asked:?}");
            assert!(near(&asked[1].sound[1], 2 * think + 700, 2 * think + 2_150), "{asked:?}");
            assert_eq!(thoughtful.finish(), Next::Done("so".into()));
        }
    }

    #[test]
    fn other_engines_get_the_whole_recording_once() {
        let mut dictation = Dictation::new(false, Voice::new(-58.0));
        let parts = [Hush(1_000), Talk(20_000), Hush(1_000), Talk(20_000), Hush(1_000)];
        assert!(speak(&mut dictation, &parts, 0, |_| panic!()).is_empty());
        let (text, asked) = stop(&mut dictation, |_| " Everything. ".into());
        assert_eq!((text.as_str(), asked.len()), ("Everything.", 1));
        assert_eq!((asked[0].sound.len(), &asked[0].sound[0]), (1, &(0..43 * SECOND)));
        assert_eq!(asked[0].unknown(), 43 * SECOND);
    }

    #[test]
    fn words_are_found_in_every_language() {
        let ends = |text: &str| word_ends(text).into_iter().map(|end| text[..end].to_string()).collect::<Vec<_>>();
        assert_eq!(ends(" It's \"done\", 50% of it. "), [" It's", " It's \"done\"", " It's \"done\", 50%", " It's \"done\", 50% of", " It's \"done\", 50% of it"]);
        assert_eq!(ends("你好，再见 ok"), ["你", "你好", "你好，再", "你好，再见", "你好，再见 ok"]);
        assert_eq!(ends(" . "), [""; 0]);
        assert_eq!((after("One, two. Three", 2), after("One, two.", 2), after("One", 0)), ("Three", "", "One"));
    }

    #[test]
    fn texts_are_joined_the_way_they_are_written() {
        assert_eq!(join("One.", " Two. "), "One. Two.");
        assert_eq!(join("One. ", "Two."), "One. Two.");
        assert_eq!(join("你好。", "再见"), "你好。再见");
        assert_eq!(join("Echo", "再见"), "Echo 再见");
        assert_eq!(join("", " first"), "first");
    }
}
