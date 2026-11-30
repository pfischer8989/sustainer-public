//! Harmony: the diatonic 3rd, 4th, 5th and 7th.
//!
//! A pitch-synchronous two-tap delay-line shifter moves the player's own guitar
//! up by a diatonic interval of the note played, in the selected Key and
//! Scale. It runs in parallel with the dry guitar, so the dry path keeps zero
//! latency; every voice trails the note by about half the shifter's window
//! (about 10 ms, 12 ms on the low E).
//!
//! The stage is split in two:
//!
//! - **A shared front end** ([`Harmony::advance`]): the pitch tracker, the
//!   note namer, the onset detector, the chord fade, the pitch-synchronous
//!   target window and the one delay line. It runs once per sample, however
//!   many voices are on.
//! - **A small voice per interval** ([`Harmony::voice`]): two read taps and
//!   its gliding interval. Each voice reads the shared line at its own
//!   ratio. The caller sums the voices it runs and places them with Harmony
//!   Pan.
//!
//! - **The shifter.** Two read taps sweep through a short delay line half a
//!   window apart, each faded by sin²(π·p) over its sweep, so one tap is
//!   always silent where it jumps back. Each tap's delay falls by
//!   `ratio − 1` samples per sample, which plays the line back `ratio` times
//!   faster. Reads use Hermite interpolation from `aura::dsp`.
//! - **The window** is the even number of tracked periods closest to 20 ms,
//!   at least 2 periods. An even count keeps the two taps, half a window
//!   apart, a whole number of periods apart, so they read in phase and the
//!   voice is one clean line. With no reliable period (the pick attack,
//!   chords, silence) the window is a fixed 25 ms. A tap adopts a new window
//!   only when it wraps (where its fade is zero), and it re-enters half the
//!   new window behind the other tap, so a pitch change never makes a jump.
//!   While two windows meet, the fades are normalised to sum to one. Every
//!   voice shares the target window, so every voice has the same lag.
//! - **The interval** comes from the pitch tracker and the note namer
//!   (`pitch_tracker`, `key_scale`): the scale note 2, 3, 4 or 6 steps above
//!   the played note's degree. It is the voice's fixed interval (+4, +5, +7,
//!   +10) until the note is named, and every change glides at one semitone
//!   per 20 ms, so the taps' speed never jumps.
//! - **A new pick** (a level jump of 6 dB within 20 ms, or a note after none)
//!   re-names the note at its first estimate. After a level jump that is
//!   the first estimate one tracker frame later, so a note still ringing
//!   under the new pick does not name it.
//! - **Chords.** While the tracker reports a chord, every voice fades out
//!   over 30 ms, and fades back in over 30 ms when a single note returns
//!   (Phase 1's chord behaviour; Phase 2 replaces it).
//!
//! The tracker and the onset detector listen to the guitar before sustain;
//! the shifter moves the guitar after sustain, so the voices sustain with the
//! note. [`pan_gains`] is the Harmony Pan law. Buffers are sized in
//! [`Harmony::set_sample_rate`]; [`Harmony::advance`] and [`Harmony::voice`]
//! never allocate, and no voice adds memory: they all read the one line.
//!
//! The constants below are the approved shifter, not tuning knobs, and must
//! not change without a reviewed decision.

use std::f32::consts::{FRAC_PI_4, SQRT_2};
use std::f64::consts::PI;

use aura::dsp::dsp_util::hermite_interpolate;

use crate::dsp::key_scale::{Interval, Key, NoteNamer, Scale};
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
/// How many harmony voices there are: one per [`Interval`].
pub const VOICES: usize = Interval::ALL.len();

/// The Harmony Pan law: constant power, normalised so the centre is unity.
///
/// With pan `p` from −1 (left) to +1 (right), θ = (p + 1)·π/4, and the
/// gains are √2·cos θ (left) and √2·sin θ (right). At the centre both are
/// exactly 1; at ±100% one side carries the harmony at +3 dB and the other
/// none. L² + R² is 2 at every setting.
#[must_use]
pub fn pan_gains(pan: f32) -> (f32, f32) {
    if pan == 0.0 {
        return (1.0, 1.0);
    }
    if pan.is_nan() {
        return (1.0, 1.0);
    }
    if pan <= -1.0 {
        return (SQRT_2, 0.0);
    }
    if pan >= 1.0 {
        return (0.0, SQRT_2);
    }
    let theta = (pan + 1.0) * FRAC_PI_4;
    let (sin, cos) = theta.sin_cos();
    (SQRT_2 * cos, SQRT_2 * sin)
}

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

/// The voice slot of `interval`: its place in [`Interval::ALL`].
#[must_use]
pub const fn slot(interval: Interval) -> usize {
    match interval {
        Interval::Third => 0,
        Interval::Fourth => 1,
        Interval::Fifth => 2,
        Interval::Seventh => 3,
    }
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

/// The shared front end: everything the voices need once, whatever their
/// number.
struct FrontEnd {
    sample_rate: f32,
    tracker: PitchTracker,
    namer: NoteNamer,
    /// The delay line (post-sustain mono), a ring; `write` is the newest.
    /// Every voice reads it.
    line: Vec<f32>,
    write: usize,
    /// The window each tap adopts at its next wrap, in samples.
    target_window: f64,
    fallback_window: f64,
    min_window: f64,
    max_window: f64,
    /// Every voice's interval glide step per sample.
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
    /// Samples the tracker has been fed: its work, whatever the number of
    /// voices.
    tracker_samples: u64,
}

impl FrontEnd {
    fn new(sample_rate: f32) -> Self {
        let tracker = PitchTracker::new(sample_rate);
        let namer = NoteNamer::new(tracker.hop_seconds());
        let mut f = Self {
            sample_rate: 0.0,
            tracker,
            namer,
            line: Vec::new(),
            write: 0,
            target_window: 1.0,
            fallback_window: 1.0,
            min_window: 1.0,
            max_window: 1.0,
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
            tracker_samples: 0,
        };
        f.set_sample_rate(sample_rate);
        f
    }

    /// Re-derives the times and resizes the buffers for a new sample rate.
    /// May allocate. Does not reset; the caller does.
    fn set_sample_rate(&mut self, sample_rate: f32) {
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
    }

    /// Forgets everything heard: silence, no note, the fallback window.
    fn reset(&mut self) {
        self.line.fill(0.0);
        self.write = 0;
        self.forget_note();
    }

    /// Forgets the note (no note, the fallback window) but keeps the line,
    /// so voices starting now read the guitar already heard, not silence.
    fn forget_note(&mut self) {
        self.tracker.reset();
        self.namer.reset();
        self.target_window = self.fallback_window;
        self.chord = false;
        self.chord_gain = 1.0;
        self.env = 0.0;
        self.history.fill(SILENCE_DB);
        self.history_pos = 0;
        self.onset_hold = 0;
        self.had_note = false;
    }

    /// One sample: detect onsets, track and name the note, follow the chord
    /// and write the newest sample into the line.
    fn advance(&mut self, detect: f32, input: f32) {
        self.onset_hold = self.onset_hold.saturating_sub(1);
        self.detect_onset(detect);
        self.tracker_samples = self.tracker_samples.wrapping_add(1);
        if self.tracker.process_sample(detect) {
            self.on_hop();
        }

        // The chord fade.
        if self.chord {
            self.chord_gain = (self.chord_gain - self.chord_step).max(0.0);
        } else {
            self.chord_gain = (self.chord_gain + self.chord_step).min(1.0);
        }

        self.write(input);
    }

    /// Writes the newest sample into the line.
    fn write(&mut self, input: f32) {
        self.write += 1;
        if self.write == self.line.len() {
            self.write = 0;
        }
        self.line[self.write] = input;
    }

    /// The fast follower's onset test: a jump of 6 dB within 20 ms. An
    /// onset clears the name (each voice's fixed interval) and holds the
    /// namer off for one tracker frame, so the note is named from the new
    /// pick alone, not from a frame still full of the note ringing under it.
    /// Further onset samples during the hold belong to the same attack.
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
        // Kept within its four neighbours, so a voice never peaks above the
        // guitar (Hermite overshoots only on content near Nyquist).
        let lo = y0.min(y1).min(y2).min(y3);
        let hi = y0.max(y1).max(y2).max(y3);
        hermite_interpolate(y0, y1, y2, y3, t).clamp(lo, hi)
    }
}

/// One harmony voice: its two read taps and its gliding interval.
#[derive(Clone, Copy, Debug)]
struct Voice {
    interval: Interval,
    taps: [Tap; 2],
    /// The current, gliding interval in semitones.
    semitones: f32,
}

impl Voice {
    fn new(interval: Interval) -> Self {
        Self {
            interval,
            taps: [Tap {
                delay: MIN_DELAY + 1.0,
                window: 1.0,
            }; 2],
            semitones: 0.0,
        }
    }

    /// Places the taps half of `window` apart, one silent at the start of
    /// its sweep and the other at full level in the middle of it, and sets
    /// the interval without a glide.
    fn start(&mut self, window: f64, semitones: i32) {
        self.taps = [
            Tap {
                delay: MIN_DELAY + window,
                window,
            },
            Tap {
                delay: MIN_DELAY + 0.5 * window,
                window,
            },
        ];
        #[allow(clippy::cast_precision_loss)]
        {
            self.semitones = semitones as f32;
        }
    }

    /// The current pitch ratio, 2^(semitones/12).
    fn ratio(&self) -> f32 {
        (self.semitones / 12.0).exp2()
    }

    /// Advances by one sample, after the front end, and returns the voice
    /// (before its level and Pan).
    fn process(&mut self, front: &FrontEnd, key: Key, scale: Scale) -> f32 {
        // The interval glides to the named note's diatonic interval.
        #[allow(clippy::cast_precision_loss)]
        let target = front
            .namer
            .interval_semitones(self.interval, key.pitch_class(), scale) as f32;
        let gap = target - self.semitones;
        if gap.abs() <= front.glide_step {
            self.semitones = target;
        } else {
            self.semitones += front.glide_step.copysign(gap);
        }

        // Move the taps; a tap that reaches the front wraps back.
        let speed = f64::from(self.ratio()) - 1.0;
        for k in 0..2 {
            self.taps[k].delay -= speed;
            if self.taps[k].delay < MIN_DELAY {
                self.wrap(k, front);
            }
        }

        let mut sum = 0.0f64;
        let mut fades = 0.0f64;
        for tap in self.taps {
            let fade = tap.fade();
            sum += fade * f64::from(front.read(tap.delay));
            fades += fade;
        }
        #[allow(clippy::cast_possible_truncation)]
        let y = (sum / fades.max(MIN_FADE_SUM)) as f32;
        y * front.chord_gain
    }

    /// Tap `k` reached the front of its sweep, where its fade is zero: it
    /// re-enters half the target window behind the other tap, with the
    /// window that puts it at the silent start of its sweep.
    fn wrap(&mut self, k: usize, front: &FrontEnd) {
        let other = self.taps[1 - k];
        let window = ((other.delay - MIN_DELAY) + 0.5 * front.target_window)
            .clamp(front.min_window, front.max_window);
        let tap = &mut self.taps[k];
        tap.window = window;
        tap.delay = (tap.delay + window).max(MIN_DELAY);
    }
}

/// The harmony stage: the shared front end and one voice per interval.
///
/// Per sample, call [`Harmony::advance`] once, then [`Harmony::voice`] for
/// each voice that is running. A voice that is skipped keeps still; start
/// it again with [`Harmony::start_voice`] before running it.
pub struct Harmony {
    front: FrontEnd,
    /// One voice per interval, in [`Interval::ALL`] order (see [`slot`]).
    voices: [Voice; VOICES],
}

impl Harmony {
    /// A harmony stage sized for `sample_rate`. Allocates; call from `init`.
    #[must_use]
    pub fn new(sample_rate: f32) -> Self {
        let mut h = Self {
            front: FrontEnd::new(sample_rate),
            voices: Interval::ALL.map(Voice::new),
        };
        h.reset();
        h
    }

    /// Re-derives the times and resizes the buffers for a new sample rate,
    /// then resets. May allocate; call from `init` or `reset`, never from
    /// `process`.
    pub fn set_sample_rate(&mut self, sample_rate: f32) {
        self.front.set_sample_rate(sample_rate);
        self.reset();
    }

    /// Forgets everything heard: silence, no note, and every voice at its
    /// provisional fixed interval (+4, +5, +7, +10). Does not allocate.
    pub fn reset(&mut self) {
        self.front.reset();
        self.start_voices_fixed();
    }

    /// Forgets the note, as [`Harmony::reset`] does, but keeps the guitar
    /// the line has heard (see [`Harmony::listen`]), so a voice starting
    /// now never sweeps from silence into the guitar. Does not allocate.
    pub fn forget_note(&mut self) {
        self.front.forget_note();
        self.start_voices_fixed();
    }

    /// Every voice at its provisional fixed interval.
    fn start_voices_fixed(&mut self) {
        let window = self.front.fallback_window;
        for voice in &mut self.voices {
            voice.start(window, voice.interval.fixed_semitones());
        }
    }

    /// Starts `interval`'s voice afresh while the front end keeps running:
    /// its taps at the current target window and its interval at the named
    /// note's, without a glide. Call it before running a voice that was
    /// skipped; it fades in from silence, so its start never clicks. Does
    /// not allocate.
    pub fn start_voice(&mut self, interval: Interval, key: Key, scale: Scale) {
        let semitones = self
            .front
            .namer
            .interval_semitones(interval, key.pitch_class(), scale);
        let window = self.front.target_window;
        self.voices[slot(interval)].start(window, semitones);
    }

    /// Advances the shared front end by one sample. Call it once per sample
    /// while any voice runs, before the voices.
    ///
    /// `detect` is the mono sum before sustain (the tracker and the onset
    /// detector listen to it); `input` is the mono sum after sustain (the
    /// voices shift it). Never allocates.
    pub fn advance(&mut self, detect: f32, input: f32) {
        self.front.advance(sanitize(detect), sanitize(input));
    }

    /// Only writes `input` (the mono sum after sustain) into the voices'
    /// line. Call it once per sample while no voice runs, so a voice that
    /// starts reads the guitar, not silence. Never allocates.
    pub fn listen(&mut self, input: f32) {
        self.front.write(sanitize(input));
    }

    /// Advances `interval`'s voice by one sample and returns it (before its
    /// level and Pan). Call it after [`Harmony::advance`]. Never allocates.
    pub fn voice(&mut self, interval: Interval, key: Key, scale: Scale) -> f32 {
        self.voices[slot(interval)].process(&self.front, key, scale)
    }

    /// The front end and the fifth alone, one sample: what the single-voice
    /// harmony gave before Phase 1b.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn process(&mut self, detect: f32, input: f32, key: Key, scale: Scale) -> f32 {
        self.advance(detect, input);
        self.voice(Interval::Fifth, key, scale)
    }

    /// The fifth's current pitch ratio, 2^(semitones/12).
    #[cfg_attr(not(test), allow(dead_code))]
    #[must_use]
    pub fn ratio(&self) -> f32 {
        self.voices[slot(Interval::Fifth)].ratio()
    }

    /// The fifth's current, gliding interval in semitones.
    #[cfg_attr(not(test), allow(dead_code))]
    #[must_use]
    pub fn semitones(&self) -> f32 {
        self.semitones_of(Interval::Fifth)
    }

    /// `interval`'s current, gliding interval in semitones.
    #[cfg_attr(not(test), allow(dead_code))]
    #[must_use]
    pub fn semitones_of(&self, interval: Interval) -> f32 {
        self.voices[slot(interval)].semitones
    }

    /// Whether the note is named (the tracker has locked since the onset).
    #[cfg_attr(not(test), allow(dead_code))]
    #[must_use]
    pub fn is_named(&self) -> bool {
        self.front.namer.name().is_some()
    }

    /// The chord fade's gain, 0 to 1, shared by every voice.
    #[cfg_attr(not(test), allow(dead_code))]
    #[must_use]
    pub fn chord_gain(&self) -> f32 {
        self.front.chord_gain
    }

    /// The window each tap adopts at its next wrap, in seconds.
    #[cfg_attr(not(test), allow(dead_code))]
    #[must_use]
    pub fn target_window_seconds(&self) -> f32 {
        #[allow(clippy::cast_possible_truncation)]
        let w = (self.front.target_window / f64::from(self.front.sample_rate)) as f32;
        w
    }

    /// Samples the pitch tracker has been fed since the stage was made: its
    /// work, which more voices never add to.
    #[cfg_attr(not(test), allow(dead_code))]
    #[must_use]
    pub fn tracker_samples(&self) -> u64 {
        self.front.tracker_samples
    }
}

fn sanitize(x: f32) -> f32 {
    if x.is_finite() {
        x.clamp(-MAX_INPUT, MAX_INPUT)
    } else {
        0.0
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use aura::prelude::ParamEnum;
    use crate::dsp::key_scale::interval_semitones;
    use crate::dsp::single_voice_reference::SingleVoiceHarmony;
    use crate::test_support::{
        band_share, bend, burst, count_allocations, decaying_harmonic, karplus_strong,
        karplus_strong_pitch, open_chord, rms, sine, sine_with_pitch, strongest_line,
    };

    const RATES: [f32; 2] = [44_100.0, 48_000.0];

    fn cents(f: f32, reference: f32) -> f32 {
        1200.0 * (f / reference).log2()
    }

    /// `f` moved up by `semitones`.
    fn fifth_of(f: f32, semitones: i32) -> f32 {
        #[allow(clippy::cast_precision_loss)]
        let s = semitones as f32;
        f * (s / 12.0).exp2()
    }

    /// The harmony stage's output for `x` (the same signal before and after
    /// sustain, as with sustain off).
    fn shift(x: &[f32], sample_rate: f32, key: Key, scale: Scale) -> Vec<f32> {
        let mut h = Harmony::new(sample_rate);
        x.iter().map(|&v| h.process(v, v, key, scale)).collect()
    }

    /// `interval`'s voice alone for `x`, run on the front end.
    fn shift_voice(x: &[f32], sample_rate: f32, interval: Interval, key: Key, scale: Scale) -> Vec<f32> {
        let mut h = Harmony::new(sample_rate);
        x.iter()
            .map(|&v| {
                h.advance(v, v);
                h.voice(interval, key, scale)
            })
            .collect()
    }

    /// Every voice for `x`, all four running on one front end: one output
    /// per voice, in [`Interval::ALL`] order.
    fn shift_all(x: &[f32], sample_rate: f32, key: Key, scale: Scale) -> [Vec<f32>; VOICES] {
        let mut h = Harmony::new(sample_rate);
        let mut out: [Vec<f32>; VOICES] = std::array::from_fn(|_| Vec::with_capacity(x.len()));
        for &v in x {
            h.advance(v, v);
            for (i, interval) in Interval::ALL.into_iter().enumerate() {
                out[i].push(h.voice(interval, key, scale));
            }
        }
        out
    }

    fn seconds(sample_rate: f32, t: f32) -> usize {
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let n = (t * sample_rate).round() as usize;
        n
    }

    #[test]
    fn voices_are_in_interval_order() {
        for (i, interval) in Interval::ALL.into_iter().enumerate() {
            assert_eq!(slot(interval), i, "{interval:?}");
        }
        assert_eq!(VOICES, 4);
    }

    #[test]
    fn pan_law() {
        assert_eq!(pan_gains(0.0), (1.0, 1.0), "the centre is unity");
        assert_eq!(pan_gains(-1.0), (SQRT_2, 0.0));
        assert_eq!(pan_gains(1.0), (0.0, SQRT_2));
        for i in -20..=20 {
            #[allow(clippy::cast_precision_loss)]
            let p = i as f32 / 20.0;
            let (l, r) = pan_gains(p);
            assert!((l * l + r * r - 2.0).abs() < 1e-5, "pan {p}: L²+R² = {}", l * l + r * r);
            assert!(l >= 0.0 && r >= 0.0, "pan {p}: ({l}, {r})");
        }
        assert!(pan_gains(-0.5).0 > pan_gains(-0.5).1, "negative pans go left");
        assert_eq!(pan_gains(f32::NAN), (1.0, 1.0));
        assert_eq!(pan_gains(-7.0), (SQRT_2, 0.0));
    }

    #[test]
    fn window_is_an_even_number_of_periods_near_20_ms() {
        let sr = 44_100.0f64;
        let max = MAX_WINDOW_SECONDS * sr;
        // Measured windows: 82.41 Hz → 2 periods, 24.3 ms; 110 Hz → 2,
        // 18.2 ms; 196 Hz → 4, 20.4 ms.
        for (f, periods, ms) in [(82.41, 2.0, 24.3), (110.0, 2.0, 18.2), (196.0, 4.0, 20.4)] {
            let period = sr / f;
            let w = pitch_synchronous_window(period, sr, max);
            assert!((w / period - periods).abs() < 1e-9, "{f} Hz: {} periods", w / period);
            assert!((w / sr * 1000.0 - ms).abs() < 0.1, "{f} Hz: {} ms", w / sr * 1000.0);
        }
        for f in [70.0, 82.41, 146.83, 329.63, 659.26, 1318.51, 1600.0] {
            let period = sr / f;
            let w = pitch_synchronous_window(period, sr, max);
            let n = w / period;
            assert!((n - n.round()).abs() < 1e-9 && n.round() % 2.0 == 0.0, "{f} Hz: {n} periods");
            assert!(n >= 2.0, "{f} Hz: {n} periods");
            assert!(w <= max, "{f} Hz: window {w} over the line");
            if n > 2.0 {
                assert!((w / sr - 0.020).abs() <= period / sr + 1e-9, "{f} Hz: {} s", w / sr);
            }
        }
    }

    /// Sines and slowly decaying harmonic tones from 82 to 660 Hz: at least
    /// 70% of the band's energy within 3 Hz of the expected fifth; plucks:
    /// the strongest line within ±15 cents of it. The worked examples: in C
    /// major B3 gives F4 (+6) and C4 gives G4 (+7); in G major B3 gives F♯4.
    #[test]
    fn harmony_is_the_diatonic_fifth() {
        // (frequency, key, scale, semitones)
        let notes: [(f32, Key, Scale, i32); 9] = [
            (82.41, Key::C, Scale::Major, 7),         // E2
            (110.0, Key::C, Scale::Major, 7),         // A2
            (146.83, Key::C, Scale::Major, 7),        // D3
            (196.0, Key::C, Scale::Major, 7),         // G3
            (246.94, Key::C, Scale::Major, 6),        // B3 → F4
            (261.63, Key::C, Scale::Major, 7),        // C4 → G4
            (246.94, Key::G, Scale::Major, 7),        // B3 → F♯4 in G major
            (329.63, Key::A, Scale::NaturalMinor, 7), // E4
            (659.26, Key::C, Scale::Major, 7),        // E5
        ];
        for sr in RATES {
            for &(f, key, scale, semis) in &notes {
                let expected = fifth_of(f, semis);
                let from = seconds(sr, 0.25);
                for (what, x) in [
                    ("sine", sine(f, 0.5, sr, 1.0)),
                    ("harmonic", decaying_harmonic(f, 0.8, 6, 8.0, sr, 1.0)),
                ] {
                    let y = shift(&x, sr, key, scale);
                    let share = band_share(&y[from..], sr, expected, 3.0);
                    assert!(
                        share >= 0.70,
                        "sr={sr} {what} {f} Hz {key:?} {scale:?}: {:.0}% of the band within 3 Hz of {expected} Hz",
                        share * 100.0
                    );
                    let line = strongest_line(&y[from..], sr, 0.85 * expected, 1.15 * expected);
                    assert!(
                        cents(line, expected).abs() <= 5.0,
                        "sr={sr} {what} {f} Hz: strongest line {line} Hz, want {expected} Hz"
                    );
                }
                for seed in [1, 2] {
                    let x = karplus_strong(f, 0.8, sr, 0.8, seed);
                    let truth = karplus_strong_pitch(f, sr);
                    let expected = fifth_of(truth, semis);
                    let from = seconds(sr, 0.15);
                    let y = shift(&x, sr, key, scale);
                    let line = strongest_line(&y[from..], sr, 0.85 * expected, 1.15 * expected);
                    assert!(
                        cents(line, expected).abs() <= 15.0,
                        "sr={sr} pluck {f} Hz seed {seed}: strongest line {line} Hz is {} cents from {expected} Hz",
                        cents(line, expected)
                    );
                }
            }
        }
    }

    #[test]
    fn out_of_scale_note_gets_a_perfect_fifth() {
        // A blue note E♭4 in C major, and G♯3 in A minor: both +7.
        for sr in RATES {
            for (f, key, scale) in [
                (311.13, Key::C, Scale::Major),
                (207.65, Key::A, Scale::NaturalMinor),
                (277.18, Key::C, Scale::Major),
            ] {
                let x = sine(f, 0.5, sr, 1.0);
                let y = shift(&x, sr, key, scale);
                let expected = fifth_of(f, 7);
                let from = seconds(sr, 0.25);
                let share = band_share(&y[from..], sr, expected, 3.0);
                assert!(share >= 0.70, "sr={sr} {f} Hz: {share}");
                let line = strongest_line(&y[from..], sr, 0.85 * expected, 1.15 * expected);
                assert!(cents(line, expected).abs() <= 5.0, "sr={sr} {f} Hz: {line} Hz");
            }
        }
    }

    #[test]
    fn provisional_plus_seven_until_lock() {
        // B3 in C major takes +6, but only once the tracker has named it.
        for sr in RATES {
            let mut h = Harmony::new(sr);
            assert!((h.semitones() - 7.0).abs() < 1e-6);
            assert!((h.ratio() - fifth_of(1.0, 7)).abs() < 1e-6);
            let x = burst(246.94, 0.5, sr, 0.5, 0.05, 0.45);
            let mut named_at = None;
            let mut reached_six = None;
            for (i, &v) in x.iter().enumerate() {
                let _ = h.process(v, v, Key::C, Scale::Major);
                if named_at.is_none() {
                    if h.is_named() {
                        named_at = Some(i);
                    } else {
                        assert!(
                            (h.semitones() - 7.0).abs() < 1e-6,
                            "sr={sr} sample {i}: {} semitones before the note was named",
                            h.semitones()
                        );
                    }
                }
                if reached_six.is_none() && (h.semitones() - 6.0).abs() < 1e-6 {
                    reached_six = Some(i);
                }
            }
            let named_at = named_at.expect("never named");
            let onset = seconds(sr, 0.05);
            #[allow(clippy::cast_precision_loss)]
            let lock = (named_at - onset) as f32 / sr;
            assert!(lock > 0.0 && lock <= 0.050, "sr={sr}: named {lock} s after the onset");
            // The glide down to +6 takes about 20 ms.
            #[allow(clippy::cast_precision_loss)]
            let glide = (reached_six.expect("never reached +6") - named_at) as f32 / sr;
            assert!((0.015..=0.025).contains(&glide), "sr={sr}: glided in {glide} s");
            assert!((h.semitones() - 6.0).abs() < 1e-6);
        }
    }

    #[test]
    fn repick_over_ringing_note_renames() {
        // C4 rings in C major (+7), then B3 is picked hard over it with C4
        // still sounding. B3 is the 7th degree of C major, so its diatonic
        // fifth is F, +6. The name must come from the new pick: B3 within
        // 50 ms of its onset, +6 within 75 ms, and never C4 again.
        const C4: i32 = 60;
        const B3: i32 = 59;
        for sr in RATES {
            let ringing = decaying_harmonic(261.63, 0.2, 3, 3.0, sr, 1.0);
            let picked = decaying_harmonic(246.94, 0.8, 3, 3.0, sr, 0.65);
            let onset = seconds(sr, 0.35);
            let mut x = vec![0.0f32; seconds(sr, 0.05)];
            x.extend_from_slice(&ringing);
            for (i, &v) in picked.iter().enumerate() {
                x[onset + i] += v;
            }
            // End the input with the pick: past it only C4 rings, and
            // renaming back to C4 there is correct.
            x.truncate(onset + picked.len());
            let mut h = Harmony::new(sr);
            let mut named_b3_at = None;
            let mut reached_six = None;
            for (i, &v) in x.iter().enumerate() {
                let _ = h.process(v, v, Key::C, Scale::Major);
                if i + 1 == onset {
                    assert_eq!(h.front.namer.name(), Some(C4), "sr={sr}: C4 not named first");
                }
                if i < onset {
                    continue;
                }
                let name = h.front.namer.name();
                if named_b3_at.is_none() && name == Some(B3) {
                    named_b3_at = Some(i);
                }
                if named_b3_at.is_some() || i >= onset + h.front.onset_hold_len {
                    assert_ne!(name, Some(C4), "sr={sr} sample {i}: named C4 after the pick");
                }
                if reached_six.is_none() && (h.semitones() - 6.0).abs() < 1e-6 {
                    reached_six = Some(i);
                }
            }
            #[allow(clippy::cast_precision_loss)]
            let named = (named_b3_at.expect("B3 never named") - onset) as f32 / sr;
            assert!(named <= 0.050, "sr={sr}: B3 named {named} s after its onset");
            #[allow(clippy::cast_precision_loss)]
            let six = (reached_six.expect("never reached +6") - onset) as f32 / sr;
            assert!(six <= 0.075, "sr={sr}: +6 reached {six} s after the onset");
        }
    }

    /// The largest sample-to-sample step of `y[range]`.
    fn max_step(y: &[f32]) -> f32 {
        y.windows(2).fold(0.0f32, |m, w| m.max((w[1] - w[0]).abs()))
    }

    #[test]
    fn key_and_scale_change_the_interval() {
        // A3 held: +7 in C major. Switching Key to B♭ major (A is its 7th
        // degree) or Scale to G natural minor (A is its 2nd degree) glides to
        // +6 with no discontinuity.
        let a3 = 220.0f32;
        for sr in RATES {
            let x = sine(a3, 0.5, sr, 1.2);
            let switch = seconds(sr, 0.5);
            for (from, to) in [
                ((Key::C, Scale::Major), (Key::BFlat, Scale::Major)),
                ((Key::G, Scale::Major), (Key::G, Scale::NaturalMinor)),
            ] {
                let mut h = Harmony::new(sr);
                let mut semis = Vec::with_capacity(x.len());
                let y: Vec<f32> = x
                    .iter()
                    .enumerate()
                    .map(|(i, &v)| {
                        let (key, scale) = if i < switch { from } else { to };
                        let out = h.process(v, v, key, scale);
                        semis.push(h.semitones());
                        out
                    })
                    .collect();
                assert!((semis[switch - 1] - 7.0).abs() < 1e-6, "sr={sr} {from:?}: not +7 before");
                assert!((semis[x.len() - 1] - 6.0).abs() < 1e-6, "sr={sr} {to:?}: not +6 after");
                // The interval glides, one semitone over about 20 ms.
                let glide_end = semis[switch..].iter().position(|&s| (s - 6.0).abs() < 1e-6).unwrap();
                #[allow(clippy::cast_precision_loss)]
                let glide = glide_end as f32 / sr;
                assert!((0.015..=0.025).contains(&glide), "sr={sr}: glide {glide} s");
                for w in semis.windows(2) {
                    assert!((w[1] - w[0]).abs() <= 1.01 / (0.020 * sr), "the interval jumped");
                }
                // No discontinuity: steps stay within the steady fifth's.
                let steady = max_step(&y[seconds(sr, 0.3)..switch]);
                let across = max_step(&y[switch - seconds(sr, 0.05)..switch + seconds(sr, 0.2)]);
                assert!(across <= 1.5 * steady, "sr={sr} {from:?}→{to:?}: step {across} vs steady {steady}");
                // And it lands on the new fifth.
                let expected = fifth_of(a3, 6);
                let after = &y[switch + seconds(sr, 0.15)..];
                let line = strongest_line(after, sr, 0.85 * expected, 1.15 * expected);
                assert!(cents(line, expected).abs() <= 10.0, "sr={sr}: {line} Hz after the change");
            }
        }
    }

    /// The −6 dB onset lag of `interval`'s voice on tone bursts in C major
    /// from 82 to 660 Hz, at `starts` tap phases 3.7 ms apart: (worst, mean)
    /// in seconds. The envelope is exact: a second stage, driven by the same
    /// tracker input, moves the burst's quadrature (cosine) twin, and the
    /// shifter is linear in what it moves.
    fn onset_lags(interval: Interval, sr: f32, starts: u8) -> (f32, f32) {
        let mut worst = 0.0f32;
        let mut total = 0.0f32;
        let mut count = 0.0f32;
        for f in [82.41, 110.0, 146.83, 196.0, 329.63, 659.26] {
            for k in 0..starts {
                let start = 0.1 + 0.0037 * f32::from(k);
                let x = burst(f, 0.5, sr, start + 0.3, start, 0.3);
                let onset = seconds(sr, start);
                let end = onset + seconds(sr, 0.3);
                #[allow(clippy::cast_precision_loss)]
                let twin: Vec<f32> = (0..x.len())
                    .map(|i| {
                        if (onset..end).contains(&i) {
                            let t = (i - onset) as f32 / sr;
                            0.5 * (std::f32::consts::TAU * f * t).cos()
                        } else {
                            0.0
                        }
                    })
                    .collect();
                let (mut a, mut b) = (Harmony::new(sr), Harmony::new(sr));
                let envelope: Vec<f32> = x
                    .iter()
                    .zip(&twin)
                    .map(|(&s, &c)| {
                        a.advance(s, s);
                        b.advance(s, c);
                        let ys = a.voice(interval, Key::C, Scale::Major);
                        let yc = b.voice(interval, Key::C, Scale::Major);
                        ys.hypot(yc)
                    })
                    .collect();
                let settled = &envelope[onset + seconds(sr, 0.1)..onset + seconds(sr, 0.25)];
                #[allow(clippy::cast_precision_loss)]
                let steady = settled.iter().sum::<f32>() / settled.len() as f32;
                assert!(steady > 0.4, "sr={sr} {interval:?} {f} Hz: steady level {steady}");
                let reached = envelope[onset..].iter().position(|&e| e >= 0.5 * steady).unwrap();
                #[allow(clippy::cast_precision_loss)]
                let lag = reached as f32 / sr;
                worst = worst.max(lag);
                total += lag;
                count += 1.0;
            }
        }
        (worst, total / count)
    }

    #[test]
    fn harmony_lag_within_budget() {
        // A tone burst: the fifth reaches −6 dB of its steady level within
        // 15 ms of the onset, wherever the taps are in their sweeps, and
        // within 12 ms on average.
        for sr in RATES {
            let (worst, mean) = onset_lags(Interval::Fifth, sr, 8);
            assert!(worst <= 0.015, "sr={sr}: −6 dB after {} ms", worst * 1000.0);
            assert!(mean <= 0.012, "sr={sr}: mean lag {} ms (worst {} ms)", mean * 1000.0, worst * 1000.0);
        }
    }

    /// The worst −6 dB onset lag allowed for `interval`'s voice, in seconds.
    ///
    /// Before the tracker locks, a voice sweeps the 25 ms fallback window at
    /// its provisional ratio, and a burst reaches a tap after its delay ÷
    /// ratio. So the lower the ratio, the later the worst tap phase: the 3rd
    /// (+4, ×1.26) and the 4th (+5, ×1.33) reach −6 dB up to about 16 ms
    /// after the onset where the 5th takes up to about 14.5 ms. Every voice
    /// keeps the fifth's 12 ms mean.
    fn worst_lag_limit(interval: Interval) -> f32 {
        match interval {
            Interval::Third | Interval::Fourth => 0.017,
            Interval::Fifth | Interval::Seventh => 0.015,
        }
    }

    #[test]
    fn every_voice_lag_within_budget() {
        // Every voice reads the shared window, so every voice trails by
        // about the fifth's lag. Sixteen tap phases cover the slowest
        // voice's sweep.
        for sr in RATES {
            for interval in Interval::ALL {
                let (worst, mean) = onset_lags(interval, sr, 16);
                let limit = worst_lag_limit(interval);
                assert!(
                    worst <= limit,
                    "sr={sr} {interval:?}: −6 dB after {} ms (limit {} ms)",
                    worst * 1000.0,
                    limit * 1000.0
                );
                assert!(
                    mean <= 0.012,
                    "sr={sr} {interval:?}: mean lag {} ms (worst {} ms)",
                    mean * 1000.0,
                    worst * 1000.0
                );
            }
        }
    }

    #[test]
    fn pitch_change_mid_note_no_discontinuity() {
        // A legato step from 110 to 165 Hz (the window changes from 2
        // periods of 110 Hz to 4 of 165 Hz).
        for sr in RATES {
            let x = sine_with_pitch(sr, 1.0, 0.5, |t| if t < 0.4 { 110.0 } else { 165.0 });
            let mut h = Harmony::new(sr);
            let mut windows = Vec::new();
            let y: Vec<f32> = x
                .iter()
                .map(|&v| {
                    let out = h.process(v, v, Key::C, Scale::Major);
                    windows.push(h.target_window_seconds());
                    out
                })
                .collect();
            let late = seconds(sr, 0.9);
            assert!((windows[late] - 4.0 / 165.0).abs() < 0.001, "sr={sr}: window {} s", windows[late]);
            let early = seconds(sr, 0.35);
            assert!((windows[early] - 2.0 / 110.0).abs() < 0.001, "sr={sr}: window {} s", windows[early]);
            // The steady fifth of 165 Hz (247.5 Hz) at the input's level
            // steps at most 2π·f·A/sr per sample.
            let steady = std::f32::consts::TAU * 165.0 * 1.5 * 0.5 / sr;
            let step = max_step(&y[seconds(sr, 0.1)..]);
            assert!(step <= 2.0 * steady, "sr={sr}: step {step} vs a steady {steady}");
            // And the fifth follows the new note.
            let line = strongest_line(&y[seconds(sr, 0.6)..], sr, 200.0, 300.0);
            assert!(cents(line, 247.5).abs() <= 10.0, "sr={sr}: {line} Hz after the step");
        }
    }

    #[test]
    fn chords_fade_harmony_out() {
        for sr in RATES {
            for seed in [1, 4] {
                // An open E chord for 0.6 s, then a single G3.
                let mut x = open_chord(0.8, sr, 0.6, seed);
                x.extend(karplus_strong(196.0, 0.8, sr, 0.6, seed));
                let mut h = Harmony::new(sr);
                let mut gains = Vec::with_capacity(x.len());
                let y: Vec<f32> = x
                    .iter()
                    .map(|&v| {
                        let out = h.process(v, v, Key::E, Scale::Major);
                        gains.push(h.chord_gain());
                        out
                    })
                    .collect();
                let chord = seconds(sr, 0.2)..seconds(sr, 0.55);
                let silent = gains[chord.clone()].iter().filter(|&&g| g == 0.0).count();
                #[allow(clippy::cast_precision_loss)]
                let share = silent as f32 / chord.len() as f32;
                assert!(share >= 0.85, "sr={sr} seed={seed}: faded out on only {share} of the chord");
                assert!(gains[seconds(sr, 0.15)] < 1.0, "sr={sr} seed={seed}: no fade by 150 ms");
                // The single note brings the harmony back.
                let single = seconds(sr, 0.75)..seconds(sr, 1.1);
                assert!(gains[single.clone()].iter().all(|&g| g == 1.0), "sr={sr} seed={seed}: no fade-in");
                let during = rms(&y[chord]);
                let after = rms(&y[single]);
                assert!(during < 0.1 * after, "sr={sr} seed={seed}: chord {during} vs single {after}");
                // The fade steps no more than 1/30 ms per sample.
                for w in gains.windows(2) {
                    assert!((w[1] - w[0]).abs() <= 1.01 / (0.030 * sr), "the chord fade jumped");
                }
            }
        }
    }

    #[test]
    fn silence_stays_silent_and_hostile_input_stays_finite() {
        let sr = 48_000.0;
        let mut h = Harmony::new(sr);
        for _ in 0..48_000 {
            assert_eq!(h.process(0.0, 0.0, Key::C, Scale::Major), 0.0);
        }
        let hostile = [f32::NAN, f32::INFINITY, f32::NEG_INFINITY, 1e30, -1e30, 1e-38];
        for i in 0..48_000usize {
            #[allow(clippy::cast_precision_loss)]
            let tone = (i as f32 * 0.05).sin();
            let x = if i % 7 == 0 { hostile[(i / 7) % hostile.len()] } else { tone };
            let y = h.process(x, x, Key::FSharp, Scale::NaturalMinor);
            assert!(y.is_finite() && y.abs() <= 2.0 * MAX_INPUT, "sample {i}: {y}");
        }
        h.reset();
        for _ in 0..4_800 {
            assert_eq!(h.process(0.0, 0.0, Key::C, Scale::Major), 0.0);
        }
    }

    #[test]
    fn harmony_does_not_allocate() {
        let sr = 48_000.0;
        let mut h = Harmony::new(sr);
        let mut x = karplus_strong(110.0, 0.8, sr, 0.3, 2);
        x.extend(open_chord(0.8, sr, 0.3, 5));
        x.extend(sine_with_pitch(sr, 0.3, 0.5, |t| 200.0 + 50.0 * t));
        let (_, allocations) = count_allocations(|| {
            for (i, &v) in x.iter().enumerate() {
                let key = Key::from_index(i / 4_000 % 12);
                let scale = if i % 9_000 < 4_500 { Scale::Major } else { Scale::NaturalMinor };
                std::hint::black_box(h.process(v, 0.5 * v, key, scale));
            }
            h.reset();
        });
        assert_eq!(allocations, 0, "the harmony allocated while processing");
    }

    #[test]
    fn renders_across_sample_rates() {
        for sr in [44_100.0, 48_000.0, 96_000.0, 192_000.0] {
            let x = karplus_strong(146.83, 0.8, sr, 0.6, 3);
            let y = shift(&x, sr, Key::D, Scale::Major);
            assert!(y.iter().all(|v| v.is_finite()), "sr={sr}: not finite");
            let peak_in = x.iter().fold(0.0f32, |m, v| m.max(v.abs()));
            let peak_out = y.iter().fold(0.0f32, |m, v| m.max(v.abs()));
            assert!(peak_out <= peak_in, "sr={sr}: {peak_out} over {peak_in}");
            assert!(rms(&y) > 0.2 * rms(&x), "sr={sr}: the fifth is too quiet");
            let truth = karplus_strong_pitch(146.83, sr);
            let expected = fifth_of(truth, 7);
            let line = strongest_line(&y[seconds(sr, 0.15)..], sr, 0.85 * expected, 1.15 * expected);
            assert!(cents(line, expected).abs() <= 15.0, "sr={sr}: {line} Hz, want {expected}");
        }
    }

    // ── Phase 1b: four voices ──────────────────────────────────────

    /// Runs the split stage's fifth and PR A's single-voice harmony side by
    /// side on `x` (detected before sustain) and `sustained` (shifted), with
    /// the key and scale `at(i)` gives each sample, and checks every sample
    /// is bit-identical. With `others`, the 3rd, 4th and 7th run too.
    fn assert_fifth_matches_single_voice(
        what: &str,
        x: &[f32],
        sustained: &[f32],
        sr: f32,
        others: bool,
        at: impl Fn(usize) -> (Key, Scale),
    ) {
        let mut split = Harmony::new(sr);
        let mut reference = SingleVoiceHarmony::new(sr);
        let mut heard = 0.0f32;
        for (i, (&d, &s)) in x.iter().zip(sustained).enumerate() {
            let (key, scale) = at(i);
            split.advance(d, s);
            if others {
                for interval in [Interval::Third, Interval::Fourth, Interval::Seventh] {
                    let _ = split.voice(interval, key, scale);
                }
            }
            let y = split.voice(Interval::Fifth, key, scale);
            let want = reference.process(d, s, key, scale);
            assert!(
                y.to_bits() == want.to_bits(),
                "{what} sr={sr} others={others} sample {i}: {y} vs the single-voice {want}"
            );
            heard = heard.max(y.abs());
        }
        assert!(heard > 0.01, "{what} sr={sr}: no fifth at all ({heard})");
    }

    #[test]
    fn only_the_fifth_is_the_single_voice_harmony() {
        // Plucks, a bend, a chord into a single note and a re-pick over a
        // ringing note, each with a sustained copy that differs from what
        // the tracker hears, and Key and Scale changing mid-note.
        for sr in RATES {
            let mut cases: Vec<(&str, Vec<f32>)> = Vec::new();
            let mut plucks = Vec::new();
            for (f, seed) in [(82.41, 1), (146.83, 2), (246.94, 3), (659.26, 4)] {
                plucks.extend(karplus_strong(f, 0.8, sr, 0.5, seed));
            }
            cases.push(("plucks", plucks));
            cases.push(("bend", bend(196.0, 220.0, 0.6, sr, 1.0, 0.3, 0.2)));
            let mut chord = open_chord(0.8, sr, 0.6, 1);
            chord.extend(karplus_strong(196.0, 0.8, sr, 0.6, 1));
            cases.push(("chord", chord));
            let ringing = decaying_harmonic(261.63, 0.2, 3, 3.0, sr, 1.0);
            let picked = decaying_harmonic(246.94, 0.8, 3, 3.0, sr, 0.65);
            let mut repick = ringing.clone();
            for (r, &v) in repick[seconds(sr, 0.35)..].iter_mut().zip(&picked) {
                *r += v;
            }
            cases.push(("re-pick", repick));
            for (what, x) in &cases {
                #[allow(clippy::cast_precision_loss)]
                let sustained: Vec<f32> = x
                    .iter()
                    .enumerate()
                    .map(|(i, &v)| v * (1.0 + 2.0 * i as f32 / x.len() as f32))
                    .collect();
                let quarter = x.len() / 4;
                let at = |i: usize| match i / quarter {
                    0 => (Key::C, Scale::Major),
                    1 => (Key::G, Scale::Major),
                    2 => (Key::A, Scale::NaturalMinor),
                    _ => (Key::BFlat, Scale::Major),
                };
                for others in [false, true] {
                    assert_fifth_matches_single_voice(what, x, &sustained, sr, others, at);
                }
            }
        }
    }

    #[test]
    fn reset_matches_the_single_voice_harmony() {
        // A reset mid-note forgets the note in both, identically.
        let sr = 48_000.0;
        let x = karplus_strong(110.0, 0.8, sr, 1.0, 9);
        let mut split = Harmony::new(sr);
        let mut reference = SingleVoiceHarmony::new(sr);
        for (i, &v) in x.iter().enumerate() {
            if i == x.len() / 2 {
                split.reset();
                reference.reset();
            }
            let y = split.process(v, v, Key::D, Scale::NaturalMinor);
            let want = reference.process(v, v, Key::D, Scale::NaturalMinor);
            assert!(y.to_bits() == want.to_bits(), "sample {i}: {y} vs {want}");
        }
    }

    /// Notes in and out of the scale, in several keys and both scales:
    /// (frequency, pitch class, key, scale, interval, semitones).
    const VOICE_NOTES: [(f32, u8, Key, Scale, Interval, i32); 21] = [
        (261.63, 0, Key::C, Scale::Major, Interval::Third, 4),          // C4 → E4
        (146.83, 2, Key::C, Scale::Major, Interval::Third, 3),          // D3 → F3
        (110.0, 9, Key::C, Scale::Major, Interval::Third, 3),           // A2 → C3
        (174.61, 5, Key::C, Scale::Major, Interval::Fourth, 6),         // F3 → B3
        (196.0, 7, Key::C, Scale::Major, Interval::Fourth, 5),          // G3 → C4
        (261.63, 0, Key::C, Scale::Major, Interval::Seventh, 11),       // C4 → B4
        (196.0, 7, Key::C, Scale::Major, Interval::Seventh, 10),        // G3 → F4
        (82.41, 4, Key::C, Scale::Major, Interval::Seventh, 10),        // E2 → D3, the low E
        (246.94, 11, Key::C, Scale::Major, Interval::Fifth, 6),         // B3 → F4
        (220.0, 9, Key::A, Scale::NaturalMinor, Interval::Third, 3),    // A3 → C4
        (261.63, 0, Key::A, Scale::NaturalMinor, Interval::Third, 4),   // C4 → E4
        (174.61, 5, Key::A, Scale::NaturalMinor, Interval::Fourth, 6),  // F3 → B3
        (329.63, 4, Key::A, Scale::NaturalMinor, Interval::Seventh, 10), // E4 → D5
        (185.0, 6, Key::G, Scale::Major, Interval::Third, 3),           // F♯3 → A3
        (261.63, 0, Key::G, Scale::Major, Interval::Fourth, 6),         // C4 → F♯4
        (196.0, 7, Key::G, Scale::Major, Interval::Seventh, 11),        // G3 → F♯4
        // Outside the scale: each voice's fixed interval.
        (311.13, 3, Key::C, Scale::Major, Interval::Third, 4),          // E♭4 → G4
        (311.13, 3, Key::C, Scale::Major, Interval::Fourth, 5),         // E♭4 → A♭4
        (311.13, 3, Key::C, Scale::Major, Interval::Seventh, 10),       // E♭4 → D♭5
        (207.65, 8, Key::A, Scale::NaturalMinor, Interval::Third, 4),   // G♯3 → C4
        (207.65, 8, Key::A, Scale::NaturalMinor, Interval::Seventh, 10), // G♯3 → F♯4
    ];

    /// Each voice sits at its diatonic interval within a few cents: sines
    /// have at least 70% of the band's energy within 3 Hz of it and their
    /// strongest line within 5 cents; plucks their strongest line within
    /// ±15 cents.
    #[test]
    fn each_voice_is_its_diatonic_interval() {
        for &(_, pc, key, scale, interval, semis) in &VOICE_NOTES {
            assert_eq!(
                interval_semitones(interval, pc, key.pitch_class(), scale),
                semis,
                "{interval:?} of pitch class {pc} in {key:?} {scale:?}"
            );
        }
        for sr in RATES {
            for &(f, _, key, scale, interval, semis) in &VOICE_NOTES {
                let what = format!("sr={sr} {interval:?} of {f} Hz in {key:?} {scale:?}");
                let expected = fifth_of(f, semis);
                let from = seconds(sr, 0.25);
                let y = shift_voice(&sine(f, 0.5, sr, 1.0), sr, interval, key, scale);
                let share = band_share(&y[from..], sr, expected, 3.0);
                assert!(
                    share >= 0.70,
                    "{what}: {:.0}% of the band within 3 Hz of {expected} Hz",
                    share * 100.0
                );
                let line = strongest_line(&y[from..], sr, 0.85 * expected, 1.15 * expected);
                assert!(cents(line, expected).abs() <= 5.0, "{what}: strongest line {line} Hz, want {expected} Hz");
                for seed in [1, 2] {
                    let x = karplus_strong(f, 0.8, sr, 0.8, seed);
                    let expected = fifth_of(karplus_strong_pitch(f, sr), semis);
                    let y = shift_voice(&x, sr, interval, key, scale);
                    let line = strongest_line(&y[seconds(sr, 0.15)..], sr, 0.85 * expected, 1.15 * expected);
                    assert!(
                        cents(line, expected).abs() <= 15.0,
                        "{what} pluck seed {seed}: strongest line {line} Hz is {} cents from {expected} Hz",
                        cents(line, expected)
                    );
                }
            }
        }
    }

    #[test]
    fn every_voice_is_provisional_until_lock() {
        // Before the note is named, each voice holds its fixed interval
        // (+4, +5, +7, +10); B3 in C major then takes +3, +5, +6 and +10.
        for sr in RATES {
            let mut h = Harmony::new(sr);
            for interval in Interval::ALL {
                #[allow(clippy::cast_precision_loss)]
                let fixed = interval.fixed_semitones() as f32;
                assert!((h.semitones_of(interval) - fixed).abs() < 1e-6, "{interval:?} after a reset");
            }
            let x = burst(246.94, 0.5, sr, 0.5, 0.05, 0.45);
            let mut named = false;
            for &v in &x {
                h.advance(v, v);
                named |= h.is_named();
                for interval in Interval::ALL {
                    let _ = h.voice(interval, Key::C, Scale::Major);
                    if !named {
                        #[allow(clippy::cast_precision_loss)]
                        let fixed = interval.fixed_semitones() as f32;
                        assert!(
                            (h.semitones_of(interval) - fixed).abs() < 1e-6,
                            "sr={sr} {interval:?}: {} semitones before the note was named",
                            h.semitones_of(interval)
                        );
                    }
                }
            }
            assert!(named, "sr={sr}: B3 never named");
            for (interval, want) in [
                (Interval::Third, 3.0),
                (Interval::Fourth, 5.0),
                (Interval::Fifth, 6.0),
                (Interval::Seventh, 10.0),
            ] {
                assert!(
                    (h.semitones_of(interval) - want).abs() < 1e-6,
                    "sr={sr} {interval:?}: {} once B3 is named",
                    h.semitones_of(interval)
                );
            }
        }
    }

    #[test]
    fn every_voice_glides_to_a_new_interval_without_a_click() {
        // A3 held. From C major to E major, A moves from the 6th degree to
        // the 4th: the 3rd goes +3 → +4, the 4th +5 → +6 and the 7th +10 →
        // +11. From A major to A minor the 3rd goes +4 → +3 and the 7th
        // +11 → +10.
        let a3 = 220.0f32;
        let changes = [
            (Interval::Third, (Key::C, Scale::Major), (Key::E, Scale::Major), 3, 4),
            (Interval::Fourth, (Key::C, Scale::Major), (Key::E, Scale::Major), 5, 6),
            (Interval::Seventh, (Key::C, Scale::Major), (Key::E, Scale::Major), 10, 11),
            (Interval::Third, (Key::A, Scale::Major), (Key::A, Scale::NaturalMinor), 4, 3),
            (Interval::Seventh, (Key::A, Scale::Major), (Key::A, Scale::NaturalMinor), 11, 10),
        ];
        for sr in RATES {
            let x = sine(a3, 0.5, sr, 1.2);
            let switch = seconds(sr, 0.5);
            for &(interval, from, to, before, after) in &changes {
                let what = format!("sr={sr} {interval:?} {from:?}→{to:?}");
                let mut h = Harmony::new(sr);
                let mut semis = Vec::with_capacity(x.len());
                let y: Vec<f32> = x
                    .iter()
                    .enumerate()
                    .map(|(i, &v)| {
                        let (key, scale) = if i < switch { from } else { to };
                        h.advance(v, v);
                        let out = h.voice(interval, key, scale);
                        semis.push(h.semitones_of(interval));
                        out
                    })
                    .collect();
                #[allow(clippy::cast_precision_loss)]
                let (before, after) = (before as f32, after as f32);
                assert!((semis[switch - 1] - before).abs() < 1e-6, "{what}: not {before} before");
                assert!((semis[x.len() - 1] - after).abs() < 1e-6, "{what}: not {after} after");
                // The interval glides, one semitone over about 20 ms.
                let glide_end = semis[switch..].iter().position(|&s| (s - after).abs() < 1e-6).unwrap();
                #[allow(clippy::cast_precision_loss)]
                let glide = glide_end as f32 / sr;
                assert!((0.015..=0.025).contains(&glide), "{what}: glide {glide} s");
                for w in semis.windows(2) {
                    assert!((w[1] - w[0]).abs() <= 1.01 / (0.020 * sr), "{what}: the interval jumped");
                }
                // No click: steps stay within the steady voice's.
                let steady = max_step(&y[seconds(sr, 0.3)..switch]);
                let across = max_step(&y[switch - seconds(sr, 0.05)..switch + seconds(sr, 0.2)]);
                assert!(across <= 1.5 * steady, "{what}: step {across} vs steady {steady}");
                // And it lands on the new interval.
                #[allow(clippy::cast_possible_truncation)]
                let expected = fifth_of(a3, after as i32);
                let line = strongest_line(&y[switch + seconds(sr, 0.15)..], sr, 0.85 * expected, 1.15 * expected);
                assert!(cents(line, expected).abs() <= 10.0, "{what}: {line} Hz after the change");
            }
        }
    }

    #[test]
    fn started_voice_joins_at_the_named_interval() {
        // B3 in C major, the fifth alone until the note is named; then the
        // 3rd and the 7th start at once on +3 and +10, with no glide from a
        // stale interval, and sound at their lines.
        for sr in RATES {
            let x = sine(246.94, 0.5, sr, 1.0);
            let join = seconds(sr, 0.3);
            let mut h = Harmony::new(sr);
            let mut third = Vec::new();
            let mut seventh = Vec::new();
            for (i, &v) in x.iter().enumerate() {
                h.advance(v, v);
                let _ = h.voice(Interval::Fifth, Key::C, Scale::Major);
                if i == join {
                    assert!(h.is_named(), "sr={sr}: B3 not named by 300 ms");
                    h.start_voice(Interval::Third, Key::C, Scale::Major);
                    h.start_voice(Interval::Seventh, Key::C, Scale::Major);
                    assert!((h.semitones_of(Interval::Third) - 3.0).abs() < 1e-6);
                    assert!((h.semitones_of(Interval::Seventh) - 10.0).abs() < 1e-6);
                }
                if i >= join {
                    third.push(h.voice(Interval::Third, Key::C, Scale::Major));
                    seventh.push(h.voice(Interval::Seventh, Key::C, Scale::Major));
                    assert!((h.semitones_of(Interval::Third) - 3.0).abs() < 1e-6, "sr={sr}: the 3rd glided");
                    assert!((h.semitones_of(Interval::Seventh) - 10.0).abs() < 1e-6, "sr={sr}: the 7th glided");
                }
            }
            for (what, y, semis) in [("3rd", &third, 3), ("7th", &seventh, 10)] {
                let expected = fifth_of(246.94, semis);
                let from = seconds(sr, 0.1);
                let line = strongest_line(&y[from..], sr, 0.85 * expected, 1.15 * expected);
                assert!(cents(line, expected).abs() <= 5.0, "sr={sr} {what}: {line} Hz, want {expected} Hz");
                let share = band_share(&y[from..], sr, expected, 3.0);
                assert!(share >= 0.70, "sr={sr} {what}: {share}");
            }
        }
    }

    #[test]
    fn chords_fade_every_voice_out() {
        for sr in RATES {
            for seed in [1, 4] {
                // An open E chord for 0.6 s, then a single G3.
                let mut x = open_chord(0.8, sr, 0.6, seed);
                x.extend(karplus_strong(196.0, 0.8, sr, 0.6, seed));
                let voices = shift_all(&x, sr, Key::E, Scale::Major);
                let chord = seconds(sr, 0.2)..seconds(sr, 0.55);
                let single = seconds(sr, 0.75)..seconds(sr, 1.1);
                for (interval, y) in Interval::ALL.into_iter().zip(&voices) {
                    let during = rms(&y[chord.clone()]);
                    let after = rms(&y[single.clone()]);
                    assert!(after > 0.01, "sr={sr} seed={seed} {interval:?}: no voice after the chord");
                    assert!(
                        during < 0.1 * after,
                        "sr={sr} seed={seed} {interval:?}: chord {during} vs single {after}"
                    );
                }
            }
        }
    }

    #[test]
    fn voices_share_one_tracker() {
        // Four voices cost the tracker exactly what one does, and running
        // more voices never changes the shared front end.
        let sr = 48_000.0;
        let mut x = karplus_strong(110.0, 0.8, sr, 0.5, 3);
        x.extend(open_chord(0.8, sr, 0.3, 2));
        let mut one = Harmony::new(sr);
        let mut four = Harmony::new(sr);
        for &v in &x {
            one.advance(v, v);
            let alone = one.voice(Interval::Fifth, Key::C, Scale::Major);
            four.advance(v, v);
            let mut together = 0.0;
            for interval in Interval::ALL {
                let y = four.voice(interval, Key::C, Scale::Major);
                if interval == Interval::Fifth {
                    together = y;
                }
            }
            assert!(alone.to_bits() == together.to_bits(), "the other voices changed the fifth");
        }
        assert_eq!(one.tracker_samples(), x.len() as u64, "the tracker heard every sample once");
        assert_eq!(four.tracker_samples(), one.tracker_samples(), "four voices did more tracker work");
    }

    #[test]
    fn every_voice_stays_under_the_guitar_and_finite() {
        // Each voice never peaks above the guitar it moves, at any rate, and
        // hostile input with every voice running stays finite.
        for sr in [44_100.0, 48_000.0, 96_000.0, 192_000.0] {
            let mut x = karplus_strong(146.83, 0.8, sr, 0.5, 3);
            x.extend(sine_with_pitch(sr, 0.4, 0.7, |t| 330.0 + 200.0 * t));
            let peak_in = x.iter().fold(0.0f32, |m, v| m.max(v.abs()));
            for (interval, y) in Interval::ALL.into_iter().zip(shift_all(&x, sr, Key::D, Scale::Major)) {
                assert!(y.iter().all(|v| v.is_finite()), "sr={sr} {interval:?}: not finite");
                let peak_out = y.iter().fold(0.0f32, |m, v| m.max(v.abs()));
                assert!(peak_out <= peak_in, "sr={sr} {interval:?}: {peak_out} over {peak_in}");
                assert!(rms(&y) > 0.2 * rms(&x), "sr={sr} {interval:?}: too quiet");
            }
        }
        let sr = 48_000.0;
        let mut h = Harmony::new(sr);
        let hostile = [f32::NAN, f32::INFINITY, f32::NEG_INFINITY, 1e30, -1e30, 1e-38];
        for i in 0..48_000usize {
            #[allow(clippy::cast_precision_loss)]
            let tone = (i as f32 * 0.05).sin();
            let x = if i % 7 == 0 { hostile[(i / 7) % hostile.len()] } else { tone };
            h.advance(x, x);
            for interval in Interval::ALL {
                let y = h.voice(interval, Key::FSharp, Scale::NaturalMinor);
                assert!(y.is_finite() && y.abs() <= 2.0 * MAX_INPUT, "sample {i} {interval:?}: {y}");
            }
        }
    }

    #[test]
    fn every_voice_does_not_allocate() {
        let sr = 48_000.0;
        let mut h = Harmony::new(sr);
        let mut x = karplus_strong(110.0, 0.8, sr, 0.3, 2);
        x.extend(open_chord(0.8, sr, 0.3, 5));
        x.extend(sine_with_pitch(sr, 0.3, 0.5, |t| 200.0 + 50.0 * t));
        let (_, allocations) = count_allocations(|| {
            for (i, &v) in x.iter().enumerate() {
                let key = Key::from_index(i / 4_000 % 12);
                let scale = if i % 9_000 < 4_500 { Scale::Major } else { Scale::NaturalMinor };
                if i % 5_000 == 0 {
                    h.start_voice(Interval::ALL[i / 5_000 % VOICES], key, scale);
                }
                h.advance(v, 0.5 * v);
                for interval in Interval::ALL {
                    std::hint::black_box(h.voice(interval, key, scale));
                }
            }
            h.reset();
        });
        assert_eq!(allocations, 0, "the voices allocated while processing");
    }
}
