//! Tells speech from pauses by how loud it is, ten milliseconds at a time.

use std::ops::Range;

/// Samples in one step, at 16 kHz.
const STEP: usize = 160;
/// The loudest a room is taken to be. Past this it is somebody talking without a break.
const LOUDEST_ROOM: f32 = -38.0;
/// Sound is looked at this many steps at a time.
const WINDOW: usize = 10;

/// What it takes to count as speech.
struct Test {
    /// Decibels above the room.
    above_room: f32,
    /// Decibels below the faintest speech there is.
    leeway: f32,
    /// How many steps of a window have to be that loud. Less is a click: a key, a mouse button.
    steps: usize,
}

/// Definitely speech.
const SPEECH: Test = Test { above_room: 10.0, leeway: 0.0, steps: 5 };
/// Could be speech.
const DOUBT: Test = Test { above_room: 5.0, leeway: 5.0, steps: 4 };

/// Follows a recording and remembers how loud each step of it was.
pub struct Voice {
    /// Quieter than this is never speech, however silent the room is.
    faintest: f32,
    /// In whole decibels below full scale, one for each step.
    levels: Vec<i8>,
    // The step that is not complete yet
    energy: f32,
    collected: usize,
    last_sample: f32,
}

impl Voice {
    /// `faintest` is in decibels below full scale.
    pub fn new(faintest: f32) -> Self {
        Self {
            faintest,
            levels: Vec::with_capacity(3_000),
            energy: 0.0,
            collected: 0,
            last_sample: 0.0,
        }
    }

    /// Listen to what comes next.
    pub fn hear(&mut self, samples: &[i16]) {
        for &sample in samples {
            // Hum and rumble are all in the lowest notes, so those hardly count.
            let sample = f32::from(sample) / 32_768.0;
            let sharp = sample - 0.95 * self.last_sample;
            self.last_sample = sample;
            self.energy += sharp * sharp;
            self.collected += 1;
            if self.collected == STEP {
                self.levels.push((10.0 * (self.energy / STEP as f32 + 1e-10).log10()) as i8);
                self.energy = 0.0;
                self.collected = 0;
            }
        }
    }

    /// The steps that `range` of samples reaches into.
    fn steps(&self, range: Range<usize>) -> Range<usize> {
        let end = range.end.div_ceil(STEP).min(self.levels.len());
        (range.start / STEP).min(end)..end
    }

    /// How loud something in `steps` has to be to pass the test.
    fn threshold(&self, steps: &Range<usize>, test: &Test) -> f32 {
        // The room is what remains between the words, so it takes a few of those to judge it.
        const ENOUGH: usize = 1_000;

        let from = steps.start.min(steps.end.saturating_sub(ENOUGH));
        let around = &self.levels[from..steps.end];
        let mut counts = [0usize; 128];
        for level in around {
            counts[usize::from(level.unsigned_abs().min(127))] += 1;
        }
        // One step in ten is quieter than the room.
        let mut quieter = 0;
        let room = (0..counts.len()).rev().find(|&level| {
            quieter += counts[level];
            quieter * 10 >= around.len()
        });
        let room = room.map_or(LOUDEST_ROOM, |level| -(level as f32)).min(LOUDEST_ROOM);
        (room + test.above_room).max(self.faintest - test.leeway)
    }

    /// Samples since something was last said, or `None` if nothing was said after `from`.
    pub fn quiet_since(&self, from: usize) -> Option<usize> {
        let steps = self.steps(from..usize::MAX);
        let threshold = self.threshold(&steps, &SPEECH);
        let levels = &self.levels[steps];
        let last = last_loud(levels, threshold, SPEECH.steps)?;
        Some((levels.len() - 1 - last) * STEP + self.collected)
    }

    /// The first and last sample of everything said in `range`.
    pub fn spoken(&self, range: Range<usize>) -> Option<Range<usize>> {
        self.find(range, &SPEECH)
    }

    /// The same for everything that might be a word. This is asked before leaving something out
    /// for good, so anything that is not clearly a pause counts.
    pub fn maybe_spoken(&self, range: Range<usize>) -> Option<Range<usize>> {
        self.find(range, &DOUBT)
    }

    fn find(&self, range: Range<usize>, test: &Test) -> Option<Range<usize>> {
        let steps = self.steps(range);
        let threshold = self.threshold(&steps, test);
        let start = steps.start;
        let levels = &self.levels[steps];
        let first = first_loud(levels, threshold, test.steps)?;
        let last = last_loud(levels, threshold, test.steps)?;
        Some((start + first) * STEP..(start + last + 1) * STEP)
    }

    /// The middle of the quietest tenth of a second in `range`, the least bad place to cut.
    pub fn quietest(&self, range: Range<usize>) -> usize {
        let steps = self.steps(range.clone());
        let start = steps.start;
        self.levels[steps]
            .windows(WINDOW)
            .enumerate()
            .min_by_key(|(_, window)| window.iter().map(|&level| i32::from(level)).sum::<i32>())
            .map_or(range.end, |(at, _)| (start + at + WINDOW / 2) * STEP)
    }

    /// Stretches in `range` that might contain speech, merging any pauses shorter than `min_gap`
    /// samples so natural phrasing stays whole.
    pub fn speech_runs(&self, range: Range<usize>, min_gap: usize) -> Vec<Range<usize>> {
        let steps = self.steps(range);
        let start = steps.start;
        let threshold = self.threshold(&steps, &DOUBT);
        let active = loud_mask(&self.levels[steps], threshold, DOUBT.steps);
        let mut runs: Vec<Range<usize>> = Vec::new();
        let mut at = 0;
        while at < active.len() {
            if !active[at] {
                at += 1;
                continue;
            }
            let begin = at;
            while at < active.len() && active[at] {
                at += 1;
            }
            let run = (start + begin) * STEP..(start + at) * STEP;
            if let Some(prev) = runs.last_mut().filter(|prev| run.start.saturating_sub(prev.end) < min_gap) {
                prev.end = run.end;
            } else {
                runs.push(run);
            }
        }
        runs
    }

    /// Per-10ms-step mask marking which steps in `range` might contain speech.
    pub fn speech_mask(&self, range: Range<usize>) -> Vec<bool> {
        let steps = self.steps(range);
        let threshold = self.threshold(&steps, &DOUBT);
        loud_mask(&self.levels[steps], threshold, DOUBT.steps)
    }
}

/// Marks every step inside a qualifying loud window, from its first loud step to its last.
fn loud_mask(levels: &[i8], threshold: f32, enough: usize) -> Vec<bool> {
    let loud = |level: i8| f32::from(level) > threshold;
    let mut active = vec![false; levels.len()];
    for at in 0..levels.len() {
        let window = &levels[at..levels.len().min(at + WINDOW)];
        if loud(window[0]) && window.iter().filter(|&&level| loud(level)).count() >= enough {
            if let Some(last) = window.iter().rposition(|&level| loud(level)) {
                active[at..=at + last].fill(true);
            }
        }
    }
    active
}

/// The first step of the first window with enough steps louder than `threshold`.
fn first_loud(levels: &[i8], threshold: f32, enough: usize) -> Option<usize> {
    let loud = |level: &i8| f32::from(*level) > threshold;
    let window = (0..levels.len()).find(|&at| {
        let window = &levels[at..levels.len().min(at + WINDOW)];
        loud(&window[0]) && window.iter().filter(|level| loud(level)).count() >= enough
    });
    window
}

/// The last step of the last such window.
fn last_loud(levels: &[i8], threshold: f32, enough: usize) -> Option<usize> {
    let loud = |level: &i8| f32::from(*level) > threshold;
    (0..levels.len()).rev().find(|&at| {
        let window = &levels[(at + 1).saturating_sub(WINDOW)..=at];
        loud(&levels[at]) && window.iter().filter(|level| loud(level)).count() >= enough
    })
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use Part::*;

    /// Things a microphone hears, for so many milliseconds.
    #[derive(Debug, Clone, Copy)]
    pub enum Part {
        Talk(usize),
        Mumble(usize),
        Hush(usize),
        Fan(usize),
        Click,
    }

    fn noise(ms: usize, level: f32) -> impl Iterator<Item = i16> {
        let mut noise = 0x2545_F491u32;
        let loud = 32_768.0 * 10f32.powf(level / 20.0);
        (0..ms * 16).map(move |_| {
            noise ^= noise << 13;
            noise ^= noise >> 17;
            noise ^= noise << 5;
            ((noise as f32 / u32::MAX as f32 - 0.5) * 2.45 * loud) as i16
        })
    }

    pub fn play(parts: &[Part]) -> Vec<i16> {
        // Speech comes in syllables with a bit of room between them.
        let syllables = |ms: usize, level: f32| {
            (0..ms).step_by(200).flat_map(move |at| {
                let rest = ms - at;
                noise(rest.min(150), level).chain(noise(rest.saturating_sub(150).min(50), -72.0))
            })
        };
        let mut sound = Vec::new();
        for &part in parts {
            match part {
                Talk(ms) => sound.extend(syllables(ms, -30.0)),
                Mumble(ms) => sound.extend(noise(ms, -61.0)),
                Hush(ms) => sound.extend(noise(ms, -72.0)),
                Fan(ms) => sound.extend(noise(ms, -46.0)),
                Click => sound.extend(noise(20, -15.0)),
            }
        }
        sound
    }

    const MS: usize = 16;
    const ALL: Range<usize> = 0..usize::MAX;

    fn heard(parts: &[Part]) -> Voice {
        let mut voice = Voice::new(-58.0);
        for chunk in play(parts).chunks(137) {
            voice.hear(chunk);
        }
        voice
    }

    #[test]
    fn speech_is_told_from_the_room_whether_that_is_silent_or_not() {
        for room in [Hush as fn(usize) -> Part, Fan] {
            let voice = heard(&[room(500), Talk(750), room(400)]);
            let spoken = voice.spoken(ALL).unwrap();
            assert!(spoken.start.abs_diff(500 * MS) <= 10 * MS, "{:?} starts at {}", room(0), spoken.start / MS);
            assert!(spoken.end.abs_diff(1_250 * MS) <= 20 * MS, "{:?} ends at {}", room(0), spoken.end / MS);
            let quiet = voice.quiet_since(0).unwrap();
            assert!(quiet.abs_diff(400 * MS) <= 20 * MS, "{:?} quiet for {}", room(0), quiet / MS);
            assert_eq!(voice.quiet_since(1_350 * MS), None);
        }
    }

    #[test]
    fn speech_counts_from_the_first_moment_and_without_a_pause() {
        let voice = heard(&[Talk(9_000)]);
        let spoken = voice.spoken(ALL).unwrap();
        assert!(spoken.start == 0 && spoken.end >= 8_900 * MS, "{spoken:?}");
        assert!(voice.quiet_since(0).unwrap() <= 60 * MS);
    }

    #[test]
    fn clicks_and_fans_are_not_speech() {
        for sound in [&[Hush(600), Click, Hush(600)][..], &[Fan(4_000)], &[Hush(3_000)]] {
            let voice = heard(sound);
            assert_eq!(voice.spoken(ALL), None, "{sound:?}");
            assert_eq!(voice.quiet_since(0), None, "{sound:?}");
            assert_eq!(voice.maybe_spoken(ALL), None, "{sound:?}");
        }
    }

    #[test]
    fn a_mumble_is_doubtful_rather_than_nothing() {
        let voice = heard(&[Hush(1_000), Talk(1_000), Hush(600), Mumble(150), Hush(300)]);
        let after = 2_300 * MS..3_050 * MS;
        assert_eq!(voice.spoken(after.clone()), None);
        let doubtful = voice.maybe_spoken(after).unwrap();
        assert!(doubtful.start.abs_diff(2_600 * MS) <= 20 * MS, "{doubtful:?}");
        assert!(doubtful.end.abs_diff(2_750 * MS) <= 20 * MS, "{doubtful:?}");
        assert_eq!(voice.maybe_spoken(2_050 * MS..2_550 * MS), None);
    }

    #[test]
    fn the_quietest_place_is_found() {
        let voice = heard(&[Talk(1_000), Fan(200), Talk(1_000), Hush(150), Talk(500)]);
        let cut = voice.quietest(200 * MS..2_700 * MS);
        assert!((2_200 * MS..2_350 * MS).contains(&cut), "{}", cut / MS);
    }

    #[test]
    fn nothing_at_all_is_no_problem() {
        let voice = heard(&[]);
        assert_eq!((voice.spoken(ALL), voice.maybe_spoken(ALL), voice.quiet_since(0)), (None, None, None));
        assert_eq!(voice.quietest(0..500), 500);
        assert!(voice.speech_runs(ALL, 2_000 * MS).is_empty());
    }

    #[test]
    fn speech_runs_keep_short_pauses_and_split_long_silences() {
        let voice = heard(&[Hush(500), Talk(1_000), Hush(600), Talk(1_000), Hush(3_000), Talk(1_000), Hush(500)]);
        let runs = voice.speech_runs(ALL, 2_000 * MS);
        assert_eq!(runs.len(), 2, "{runs:?}");
        // `Talk(1_000)` ends with a 50 ms inter-syllable gap, so speech ends at ~3050 ms and ~7050 ms.
        assert!(runs[0].start.abs_diff(500 * MS) <= 20 * MS && runs[0].end.abs_diff(3_050 * MS) <= 20 * MS, "{runs:?}");
        assert!(runs[1].start.abs_diff(6_100 * MS) <= 20 * MS && runs[1].end.abs_diff(7_050 * MS) <= 20 * MS, "{runs:?}");

        // Merging everything matches maybe_spoken exactly.
        let single = voice.speech_runs(ALL, usize::MAX);
        assert_eq!(single, vec![voice.maybe_spoken(ALL).unwrap()]);
    }
}
