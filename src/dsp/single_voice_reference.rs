//! Test-only reference: the single-voice harmony (the diatonic fifth) as it
//! was before Phase 1b PR C split the stage into a shared front end and one
//! voice per interval.
//!
//! This is PR A's `Harmony` verbatim, renamed, with its own copies of the
//! constants and helpers, so the split stage can be checked against it
//! sample for sample: with only the fifth on, the output must not change.
//! Never edit the algorithm here; it is the fixed record of what the fifth
//! sounded like.

use std::f64::consts::PI;

use aura::dsp::dsp_util::hermite_interpolate;

use crate::dsp::key_scale::{Key, NoteNamer, Scale, PERFECT_FIFTH};
use crate::dsp::pitch_tracker::PitchTracker;

/// The pitch-synchronous window is the even number of periods closest to this.
const TARGET_WINDOW_SECONDS: f64 = 0.020;
/// Fewest periods in the window (two periods of the low E is 24.3 ms).
const MIN_PERIODS: f64 = 2.0;
/// The window while there is no reliable period.
const FALLBACK_WINDOW_SECONDS: f64 = 0.025;
/// Longest window: two periods at the tracker's 70 Hz floor (28.6 ms), with
/// margin. The delay line holds this plus the interpolation margin.
const MAX_WINDOW_SECONDS: f64 = 0.032;
/// Shortest window a tap may take while two windows meet.
const MIN_WINDOW_SECONDS: f64 = 0.002;
/// Smallest delay a tap reads at: the Hermite read needs one newer sample.
const MIN_DELAY: f64 = 2.0;
/// Interval glide: seconds per semitone.
const GLIDE_SECONDS_PER_SEMITONE: f32 = 0.020;
/// Chord fade, out and back in.
const CHORD_FADE_SECONDS: f32 = 0.030;
/// Onset detector: fast-follower release time constant.
const ONSET_RELEASE_SECONDS: f32 = 0.025;
/// Onset detector: the jump is measured over this window.
const ONSET_WINDOW_SECONDS: f32 = 0.020;
/// Onset detector: a level jump of at least this much is a new pick.
const ONSET_JUMP_DB: f32 = 6.0;
/// The tap fades never sum below this when two windows meet, so the
/// normalisation stays bounded.
const MIN_FADE_SUM: f64 = 0.5;
/// Level reported for silence, so the dB arithmetic stays finite.
const SILENCE_DB: f32 = -200.0;
/// Input is clamped here so a hostile input never overflows.
const MAX_INPUT: f32 = 1.0e6;

fn lin_to_db(x: f32) -> f32 {
    if x > 0.0 {
        (20.0 * x.log10()).max(SILENCE_DB)
    } else {
        SILENCE_DB
    }
}

/// Samples in `seconds` at `sample_rate`, at least 1.
fn samples_in(seconds: f32, sample_rate: f32) -> usize {
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let n = (seconds * sample_rate).round() as usize;
    n.max(1)
}

/// The window, in samples, for a note of `period` samples: the even number
/// of periods closest to the 20 ms target, at least 2, and never longer than
/// `max_window`.
fn pitch_synchronous_window(period: f64, sample_rate: f64, max_window: f64) -> f64 {
    let target = TARGET_WINDOW_SECONDS * sample_rate;
    let mut periods = (2.0 * (target / (2.0 * period)).round()).max(MIN_PERIODS);
    while periods > MIN_PERIODS && periods * period > max_window {
        periods -= 2.0;
    }
    (periods * period).min(max_window)
}

/// One read tap: its delay behind the newest sample and the window it is
/// sweeping. Its fade position is `(delay − MIN_DELAY) / window`.
#[derive(Clone, Copy, Debug)]
struct Tap {
    delay: f64,
    window: f64,
}

impl Tap {
    /// Where the tap is in its sweep, from 1 (just wrapped) down to 0.
    fn position(self) -> f64 {
        ((self.delay - MIN_DELAY) / self.window).clamp(0.0, 1.0)
    }

    /// The tap's fade, sin²(π·p): 0 at both ends of the sweep.
    fn fade(self) -> f64 {
        let s = (PI * self.position()).sin();
        s * s
    }
}

/// PR A's harmony stage, the fifth alone. Feed it one sample at a time with
/// [`SingleVoiceHarmony::process`].
pub struct SingleVoiceHarmony {
    sample_rate: f32,
    tracker: PitchTracker,
    namer: NoteNamer,
    /// The delay line (post-sustain mono), a ring; `write` is the newest.
    line: Vec<f32>,
    write: usize,
    taps: [Tap; 2],
    /// The window each tap adopts at its next wrap, in samples.
    target_window: f64,
    fallback_window: f64,
    min_window: f64,
    max_window: f64,
    /// The current, gliding interval in semitones, and its step per sample.
    semitones: f32,
    glide_step: f32,
    /// Whether the tracker last reported a chord, and the fade it drives.
    chord: bool,
    chord_gain: f32,
    chord_step: f32,
    /// Onset detector: fast follower, and a ring of its last levels in dB
    /// (the oldest entry is the level one onset window ago).
    env: f32,
    env_release: f32,
    history: Vec<f32>,
    history_pos: usize,
    /// Samples until the tracker's frame holds only audio since the last
    /// onset; the namer ignores estimates until then.
    onset_hold: usize,
    onset_hold_len: usize,
    /// Whether the last tracker hop had a note.
    had_note: bool,
}

impl SingleVoiceHarmony {
    /// A harmony stage sized for `sample_rate`. Allocates; call from `init`.
    #[must_use]
    pub fn new(sample_rate: f32) -> Self {
        let tracker = PitchTracker::new(sample_rate);
        let namer = NoteNamer::new(tracker.hop_seconds());
        let mut h = Self {
            sample_rate: 0.0,
            tracker,
            namer,
            line: Vec::new(),
            write: 0,
            taps: [Tap {
                delay: MIN_DELAY + 1.0,
                window: 1.0,
            }; 2],
            target_window: 1.0,
            fallback_window: 1.0,
            min_window: 1.0,
            max_window: 1.0,
            semitones: 0.0,
            glide_step: 0.0,
            chord: false,
            chord_gain: 1.0,
            chord_step: 0.0,
            env: 0.0,
            env_release: 0.0,
            history: Vec::new(),
            history_pos: 0,
            onset_hold: 0,
            onset_hold_len: 1,
            had_note: false,
        };
        h.set_sample_rate(sample_rate);
        h
    }

    /// Re-derives the times and resizes the buffers for a new sample rate,
    /// then resets. May allocate; call from `init` or `reset`, never from
    /// `process`.
    pub fn set_sample_rate(&mut self, sample_rate: f32) {
        let sr = if sample_rate.is_finite() && sample_rate > 0.0 {
            sample_rate
        } else {
            48_000.0
        };
        self.sample_rate = sr;
        self.tracker.set_sample_rate(sr);
        self.namer = NoteNamer::new(self.tracker.hop_seconds());
        let srd = f64::from(sr);
        self.fallback_window = FALLBACK_WINDOW_SECONDS * srd;
        self.min_window = MIN_WINDOW_SECONDS * srd;
        self.max_window = MAX_WINDOW_SECONDS * srd;
        // The longest delay is the longest window above the minimum delay,
        // plus the Hermite read's older neighbour, plus margin.
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let len = (self.max_window + MIN_DELAY).ceil() as usize + 8;
        self.line.resize(len, 0.0);
        self.glide_step = 1.0 / (GLIDE_SECONDS_PER_SEMITONE * sr);
        self.chord_step = 1.0 / (CHORD_FADE_SECONDS * sr);
        self.env_release = (-1.0 / (ONSET_RELEASE_SECONDS * sr)).exp();
        self.history.resize(samples_in(ONSET_WINDOW_SECONDS, sr), SILENCE_DB);
        self.onset_hold_len = samples_in(self.tracker.frame_seconds(), sr);
        self.reset();
    }

    /// Forgets everything heard: silence, no note, the provisional +7. Does
    /// not allocate.
    pub fn reset(&mut self) {
        self.tracker.reset();
        self.namer.reset();
        self.line.fill(0.0);
        self.write = 0;
        self.target_window = self.fallback_window;
        // Half a window apart: one tap silent at the start of its sweep, the
        // other at full level in the middle of it.
        let w = self.fallback_window;
        self.taps = [
            Tap {
                delay: MIN_DELAY + w,
                window: w,
            },
            Tap {
                delay: MIN_DELAY + 0.5 * w,
                window: w,
            },
        ];
        #[allow(clippy::cast_precision_loss)]
        {
            self.semitones = PERFECT_FIFTH as f32;
        }
        self.chord = false;
        self.chord_gain = 1.0;
        self.env = 0.0;
        self.history.fill(SILENCE_DB);
        self.history_pos = 0;
        self.onset_hold = 0;
        self.had_note = false;
    }

    /// Advances by one sample and returns the fifth (before Harmony Level
    /// and Pan).
    ///
    /// `detect` is the mono sum before sustain (the tracker and the onset
    /// detector listen to it); `input` is the mono sum after sustain (the
    /// shifter moves it). Never allocates.
    pub fn process(&mut self, detect: f32, input: f32, key: Key, scale: Scale) -> f32 {
        let detect = sanitize(detect);
        let input = sanitize(input);

        self.onset_hold = self.onset_hold.saturating_sub(1);
        self.detect_onset(detect);
        if self.tracker.process_sample(detect) {
            self.on_hop();
        }

        // The interval glides to the named note's diatonic fifth.
        #[allow(clippy::cast_precision_loss)]
        let target = self.namer.fifth_semitones(key.pitch_class(), scale) as f32;
        let gap = target - self.semitones;
        if gap.abs() <= self.glide_step {
            self.semitones = target;
        } else {
            self.semitones += self.glide_step.copysign(gap);
        }

        // The chord fade.
        if self.chord {
            self.chord_gain = (self.chord_gain - self.chord_step).max(0.0);
        } else {
            self.chord_gain = (self.chord_gain + self.chord_step).min(1.0);
        }

        // Write the newest sample.
        self.write += 1;
        if self.write == self.line.len() {
            self.write = 0;
        }
        self.line[self.write] = input;

        // Move the taps; a tap that reaches the front wraps back.
        let speed = f64::from(self.ratio()) - 1.0;
        for k in 0..2 {
            self.taps[k].delay -= speed;
            if self.taps[k].delay < MIN_DELAY {
                self.wrap(k);
            }
        }

        let mut sum = 0.0f64;
        let mut fades = 0.0f64;
        for tap in self.taps {
            let fade = tap.fade();
            sum += fade * f64::from(self.read(tap.delay));
            fades += fade;
        }
        #[allow(clippy::cast_possible_truncation)]
        let y = (sum / fades.max(MIN_FADE_SUM)) as f32;
        y * self.chord_gain
    }

    /// The fast follower's onset test: a jump of 6 dB within 20 ms. An
    /// onset clears the name (the provisional +7) and holds the namer off
    /// for one tracker frame, so the note is named from the new pick alone,
    /// not from a frame still full of the note ringing under it. Further
    /// onset samples during the hold belong to the same attack.
    fn detect_onset(&mut self, x: f32) {
        self.env = x.abs().max(self.env * self.env_release);
        let level = lin_to_db(self.env);
        let before = self.history[self.history_pos];
        self.history[self.history_pos] = level;
        self.history_pos += 1;
        if self.history_pos == self.history.len() {
            self.history_pos = 0;
        }
        if level > before + ONSET_JUMP_DB && self.onset_hold == 0 {
            self.onset_hold = self.onset_hold_len;
            self.namer.reset();
        }
    }

    /// One tracker hop: name the note, choose the window, follow the chord.
    fn on_hop(&mut self) {
        let estimate = self.tracker.estimate();
        let new_note = estimate.has_note && !self.had_note;
        self.had_note = estimate.has_note;
        if self.onset_hold == 0 {
            self.namer.update(self.tracker.frequency(), new_note);
        }
        self.target_window = if estimate.has_note && estimate.period > 0.0 {
            pitch_synchronous_window(
                f64::from(estimate.period),
                f64::from(self.sample_rate),
                self.max_window,
            )
        } else {
            self.fallback_window
        };
        self.chord = estimate.chord;
    }

    /// Tap `k` reached the front of its sweep, where its fade is zero: it
    /// re-enters half the target window behind the other tap, with the
    /// window that puts it at the silent start of its sweep.
    fn wrap(&mut self, k: usize) {
        let other = self.taps[1 - k];
        let window = ((other.delay - MIN_DELAY) + 0.5 * self.target_window)
            .clamp(self.min_window, self.max_window);
        let tap = &mut self.taps[k];
        tap.window = window;
        tap.delay = (tap.delay + window).max(MIN_DELAY);
    }

    /// The line `delay` samples behind the newest sample, Hermite
    /// interpolated. `delay` is at least `MIN_DELAY` and inside the line.
    fn read(&self, delay: f64) -> f32 {
        let len = self.line.len();
        #[allow(clippy::cast_precision_loss)]
        let position = (self.write + len) as f64 - delay;
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let i = position.floor() as usize;
        #[allow(clippy::cast_possible_truncation, clippy::cast_precision_loss)]
        let t = (position - i as f64) as f32;
        let at = |offset: usize| self.line[(i + offset + len - 1) % len];
        let (y0, y1, y2, y3) = (at(0), at(1), at(2), at(3));
        // Kept within its four neighbours, so the fifth never peaks above
        // the guitar (Hermite overshoots only on content near Nyquist).
        let lo = y0.min(y1).min(y2).min(y3);
        let hi = y0.max(y1).max(y2).max(y3);
        hermite_interpolate(y0, y1, y2, y3, t).clamp(lo, hi)
    }

    /// The current pitch ratio, 2^(semitones/12).
    #[must_use]
    pub fn ratio(&self) -> f32 {
        (self.semitones / 12.0).exp2()
    }
}

fn sanitize(x: f32) -> f32 {
    if x.is_finite() {
        x.clamp(-MAX_INPUT, MAX_INPUT)
    } else {
        0.0
    }
}
