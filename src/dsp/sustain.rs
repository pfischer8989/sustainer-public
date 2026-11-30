//! Sustain: the decay stretcher.
//!
//! An envelope-driven gain referenced to each note's peak. The gain is 0 dB
//! at the peak and rises as the string decays, so the decay in dB is divided
//! by the stretch factor *S*:
//!
//! ```text
//! gain_dB = min( (L0 − Ls)·(1 − 1/S),  max_boost,  max(0, Lf − noise_floor) )
//! ```
//!
//! Two level followers run on the mono sum (approved change of 2026-11-19):
//!
//! - **The fast follower** *L* (instant attack, 25 ms release) finds onsets
//!   and mutes. *L0*, the current note's peak, resets when *L* rises above
//!   it or jumps 6 dB or more within 20 ms. The choke reads it through a
//!   30 ms peak hold: a held level falling faster than 150 dB/s over 40 ms,
//!   more than 80 ms after the onset, is a mute and releases the boost until
//!   the next note. The hold keeps the follower's sag within one low-E
//!   period from looking like a mute.
//! - **The smooth follower** *Ls* drives the gain law. It is the peak over the
//!   last 30 ms, which spans two periods of the low E, so it does not ripple
//!   at the note's own rate the way the fast follower does. It is never below
//!   the current sample, so the output never rises above the note's peak.
//! - **The floor level** *Lf* follows *Ls* up at once and down over 50 ms,
//!   so hiss peaks leaving the smooth window do not step the gain.
//!
//! On a choke the gain falls instantly. On an onset it falls at once only
//! as far as the new note has risen above the level the output was already
//! playing, so a re-pick never overshoots and the ringing note's boost is
//! never cut in one sample (a click; listening test, 2026-11-20).
//! Otherwise it falls over 1 ms and rises over 10 ms, so a decay never
//! zippers. Max boost (30 dB) and the noise-floor term end the sustain as a
//! fade.
//!
//! There is no swell on the attack: the attack is exactly as played. One
//! gain, computed from the mono sum, is applied to every channel.
//!
//! **The look-ahead** ([`LookAhead`], listening report of 2026-11-23: a
//! crackle right at the start of a picked note). A pick over a note the
//! sustain is still boosting must take that boost away within the pick's
//! first millisecond, or the pick itself is boosted; the law above does it
//! in steps of up to 20 dB per sample that follow the pick's waveform, and
//! the guitar's own spectrum ends up with a burst of energy above 2 kHz.
//! So the chain plays the guitar 2 ms late and applies, to each sample, the
//! lowest gain the law gives over the next 2 ms, smoothed by two 1 ms
//! running averages: the gain is already down when the pick arrives, falls
//! over 2 ms, and is never above what the law gives for that sample. The
//! plugin reports that delay as its latency.
//!
//! The constants below are the approved law, not tuning knobs, and must not
//! change without a reviewed decision. The choke hold and slope window, the
//! floor level and the 1 ms fall are part of the same law, approved in the
//! decision of 2026-11-19.

/// Largest boost the sustain applies, in dB.
pub const MAX_BOOST_DB: f32 = 30.0;
/// Fast-follower release time constant.
const RELEASE_SECONDS: f32 = 0.025;
/// Length of the smooth follower's peak window: two low-E periods (24.3 ms)
/// with margin.
const SMOOTH_WINDOW_SECONDS: f32 = 0.030;
/// Gain rise time constant.
const RISE_SECONDS: f32 = 0.010;
/// Gain fall time constant. On a choke the gain falls instantly, and on an
/// onset at once by as much as the new note rose above the output's level;
/// otherwise (the smooth level rising inside a note, as the partials of a
/// stiff string beat, or the rest of the boost after a re-pick) it falls
/// over 1 ms, so it never steps.
const FALL_SECONDS: f32 = 0.001;
/// Window over which the onset jump is measured.
const ONSET_WINDOW_SECONDS: f32 = 0.020;
/// A level jump of at least this much within the onset window is a new note.
const ONSET_JUMP_DB: f32 = 6.0;
/// The choke reads the fast follower through a peak hold this long (two
/// low-E periods with margin), so the follower's sag between the peaks of
/// one period of a low note is never read as a mute.
const CHOKE_HOLD_SECONDS: f32 = 0.030;
/// Window over which the choke measures the slope of the held level: more
/// than three low-E periods.
const CHOKE_SLOPE_WINDOW_SECONDS: f32 = 0.040;
/// A held level falling faster than this (dB/s) is a mute.
const CHOKE_SLOPE_DB_PER_SECOND: f32 = -150.0;
/// The noise-floor term follows the smooth level up at once but down with
/// this time constant, so hiss peaks leaving the smooth window do not step
/// the gain.
const FLOOR_FALL_SECONDS: f32 = 0.050;
/// The choke only arms this long after an onset, so a fast-fading pick
/// transient is never taken for a mute.
const CHOKE_WAIT_SECONDS: f32 = 0.080;
/// How far ahead the gain looks: the guitar is played this late, so the
/// gain can fall before a pick reaches the output.
pub const LOOKAHEAD_SECONDS: f32 = 0.002;
/// Stretch factor at 100% Sustain Amount: *S* = 8^amount.
const MAX_STRETCH: f32 = 8.0;
/// Level reported for silence, so the dB arithmetic stays finite.
const SILENCE_DB: f32 = -200.0;
/// Detector input is clamped here so a hostile input never latches inf.
const MAX_DETECTOR_LEVEL: f32 = 1.0e6;

/// The stretch factor *S* for a Sustain Amount in `[0, 1]`:
/// 0 → ×1 (no stretch), 0.5 → ×2.8, 1 → ×8.
#[must_use]
pub fn stretch_factor(amount: f32) -> f32 {
    MAX_STRETCH.powf(amount.clamp(0.0, 1.0))
}

fn lin_to_db(x: f32) -> f32 {
    if x > 0.0 {
        (20.0 * x.log10()).max(SILENCE_DB)
    } else {
        SILENCE_DB
    }
}

fn db_to_lin(db: f32) -> f32 {
    10.0f32.powf(db / 20.0)
}

/// One-pole coefficient for a time constant of `seconds`.
fn one_pole(seconds: f32, sample_rate: f32) -> f32 {
    (-1.0 / (seconds * sample_rate)).exp()
}

/// Samples in `seconds` at `sample_rate`, at least 1.
fn samples_in(seconds: f32, sample_rate: f32) -> usize {
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let n = (seconds * sample_rate).round() as usize;
    n.max(1)
}

/// The largest value of the last `window` samples, in O(1) amortized time
/// per sample (a monotonic queue in a fixed ring). Sized in `resize`; `push`
/// never allocates.
struct WindowPeak {
    values: Vec<f32>,
    stamps: Vec<usize>,
    head: usize,
    len: usize,
    now: usize,
}

impl WindowPeak {
    fn new() -> Self {
        Self {
            values: Vec::new(),
            stamps: Vec::new(),
            head: 0,
            len: 0,
            now: 0,
        }
    }

    /// Sets the window length in samples and clears. May allocate.
    fn resize(&mut self, window: usize) {
        let window = window.max(1);
        self.values.resize(window, 0.0);
        self.stamps.resize(window, 0);
        self.clear();
    }

    fn clear(&mut self) {
        self.head = 0;
        self.len = 0;
        self.now = 0;
    }

    fn slot(&self, offset: usize) -> usize {
        (self.head + offset) % self.values.len()
    }

    /// Adds one sample and returns the peak of the window ending at it.
    fn push(&mut self, x: f32) -> f32 {
        let window = self.values.len();
        // Drop the oldest entry once it has left the window. At most one
        // entry expires per sample, and afterwards at most `window - 1`
        // remain, so the push below always fits.
        if self.len > 0 && self.now.wrapping_sub(self.stamps[self.head]) >= window {
            self.head = self.slot(1);
            self.len -= 1;
        }
        // Entries no larger than the new sample can never be the peak again.
        while self.len > 0 && self.values[self.slot(self.len - 1)] <= x {
            self.len -= 1;
        }
        let back = self.slot(self.len);
        self.values[back] = x;
        self.stamps[back] = self.now;
        self.len += 1;
        self.now = self.now.wrapping_add(1);
        self.values[self.head]
    }
}

/// The sustain gain computer. Feed it the mono sum one sample at a time with
/// [`Sustain::next_gain`] and multiply every channel by the gain it returns.
pub struct Sustain {
    /// Fast-follower release multiplier per sample.
    release: f32,
    /// Gain-rise smoothing step per sample (`1 − pole`).
    rise: f32,
    /// Gain-fall smoothing step per sample between onsets (`1 − pole`).
    fall: f32,
    /// Noise-floor level fall step per sample (`1 − pole`).
    floor_fall: f32,
    /// Samples to wait after an onset before the choke may engage.
    choke_wait: u32,
    /// Choke slope window in seconds, matching `choke_history` exactly.
    choke_window_seconds: f32,
    /// Fast follower, linear.
    env: f32,
    /// Smooth follower: the peak over the last 30 ms.
    smooth: WindowPeak,
    /// The smooth level at the previous sample, dB. With the gain it gives
    /// the level the output was playing, which an onset never drops.
    smooth_db: f32,
    /// Peak hold of the fast follower over the last 30 ms (the choke's level).
    hold: WindowPeak,
    /// Level the noise-floor term reads, dB: the smooth level, falling slowly.
    floor_level_db: f32,
    /// Current note's peak, dB.
    l0_db: f32,
    /// Ring of the last `history.len()` fast levels in dB: the oldest entry
    /// is the level one onset window ago. Sized in `set_sample_rate`.
    history: Vec<f32>,
    history_pos: usize,
    /// Ring of the last `choke_history.len()` held levels in dB: the oldest
    /// entry is the held level one choke slope window ago.
    choke_history: Vec<f32>,
    choke_history_pos: usize,
    /// Samples since the last onset (saturating).
    since_onset: u32,
    choked: bool,
    /// Current gain, dB.
    gain_db: f32,
    /// Whether the last sample was an onset (read by the tests).
    #[cfg_attr(not(test), allow(dead_code))]
    last_was_onset: bool,
}

impl Sustain {
    /// A sustain sized for `sample_rate`. Allocates; call from `init`.
    #[must_use]
    pub fn new(sample_rate: f32) -> Self {
        let mut s = Self {
            release: 0.0,
            rise: 0.0,
            fall: 0.0,
            floor_fall: 0.0,
            choke_wait: 0,
            choke_window_seconds: CHOKE_SLOPE_WINDOW_SECONDS,
            env: 0.0,
            smooth: WindowPeak::new(),
            smooth_db: SILENCE_DB,
            hold: WindowPeak::new(),
            floor_level_db: SILENCE_DB,
            l0_db: SILENCE_DB,
            history: Vec::new(),
            history_pos: 0,
            choke_history: Vec::new(),
            choke_history_pos: 0,
            since_onset: 0,
            choked: false,
            gain_db: 0.0,
            last_was_onset: false,
        };
        s.set_sample_rate(sample_rate);
        s
    }

    /// Re-derives the time constants and resizes the buffers for a new sample
    /// rate, then resets. May allocate; call from `init` or `reset`, never
    /// from `process`.
    pub fn set_sample_rate(&mut self, sample_rate: f32) {
        let sr = if sample_rate.is_finite() && sample_rate > 0.0 {
            sample_rate
        } else {
            48_000.0
        };
        self.release = one_pole(RELEASE_SECONDS, sr);
        self.rise = 1.0 - one_pole(RISE_SECONDS, sr);
        self.fall = 1.0 - one_pole(FALL_SECONDS, sr);
        self.floor_fall = 1.0 - one_pole(FLOOR_FALL_SECONDS, sr);
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        {
            self.choke_wait = (CHOKE_WAIT_SECONDS * sr).round() as u32;
        }
        self.history
            .resize(samples_in(ONSET_WINDOW_SECONDS, sr), SILENCE_DB);
        self.choke_history
            .resize(samples_in(CHOKE_SLOPE_WINDOW_SECONDS, sr), SILENCE_DB);
        #[allow(clippy::cast_precision_loss)]
        {
            self.choke_window_seconds = self.choke_history.len() as f32 / sr;
        }
        self.smooth.resize(samples_in(SMOOTH_WINDOW_SECONDS, sr));
        self.hold.resize(samples_in(CHOKE_HOLD_SECONDS, sr));
        self.reset();
    }

    /// Forgets the current note: silence, no boost. Does not allocate.
    pub fn reset(&mut self) {
        self.env = 0.0;
        self.smooth.clear();
        self.smooth_db = SILENCE_DB;
        self.hold.clear();
        self.floor_level_db = SILENCE_DB;
        self.l0_db = SILENCE_DB;
        self.history.fill(SILENCE_DB);
        self.history_pos = 0;
        self.choke_history.fill(SILENCE_DB);
        self.choke_history_pos = 0;
        self.since_onset = 0;
        self.choked = false;
        self.gain_db = 0.0;
        self.last_was_onset = false;
    }

    /// Advances the detector by one sample of the mono sum and returns the
    /// linear gain to apply to every channel at this sample.
    ///
    /// `amount` is Sustain Amount in `[0, 1]`; `noise_floor_db` is where the
    /// sustain fades out, in dBFS.
    pub fn next_gain(&mut self, mono: f32, amount: f32, noise_floor_db: f32) -> f32 {
        let x = if mono.is_finite() {
            mono.abs().min(MAX_DETECTOR_LEVEL)
        } else {
            0.0
        };

        // Fast follower (onsets and choke): instant attack, 25 ms release.
        self.env = x.max(self.env * self.release);
        let level = lin_to_db(self.env);
        // Smooth follower (the gain law): the peak over the last 30 ms.
        let smooth_level = lin_to_db(self.smooth.push(x));
        // The level the output was playing one sample ago: its smooth level
        // with the gain applied.
        let output_level = self.gain_db + self.smooth_db;
        self.smooth_db = smooth_level;
        // The noise-floor term's level: up at once, down over 50 ms.
        if smooth_level >= self.floor_level_db {
            self.floor_level_db = smooth_level;
        } else {
            self.floor_level_db += (smooth_level - self.floor_level_db) * self.floor_fall;
        }

        // The fast level one onset window ago.
        let previous = self.history[self.history_pos];
        self.history[self.history_pos] = level;
        self.history_pos += 1;
        if self.history_pos == self.history.len() {
            self.history_pos = 0;
        }

        // The choke's slope: the fast follower held over 30 ms, measured
        // over 40 ms.
        let held = lin_to_db(self.hold.push(self.env));
        let held_before = self.choke_history[self.choke_history_pos];
        self.choke_history[self.choke_history_pos] = held;
        self.choke_history_pos += 1;
        if self.choke_history_pos == self.choke_history.len() {
            self.choke_history_pos = 0;
        }
        let slope = (held - held_before) / self.choke_window_seconds;

        // Onset: a new peak, or a jump of 6 dB or more.
        self.last_was_onset = level > self.l0_db || level > previous + ONSET_JUMP_DB;
        if self.last_was_onset {
            self.l0_db = level;
            self.choked = false;
            self.since_onset = 0;
        } else {
            self.since_onset = self.since_onset.saturating_add(1);
        }

        // Choke: a mute (fast fall) well after the onset.
        if self.since_onset > self.choke_wait && slope < CHOKE_SLOPE_DB_PER_SECOND {
            self.choked = true;
        }

        let target = if self.choked {
            0.0
        } else {
            let stretch = (self.l0_db - smooth_level) * (1.0 - 1.0 / stretch_factor(amount));
            let floor_fade = (self.floor_level_db - noise_floor_db).max(0.0);
            stretch.min(MAX_BOOST_DB).min(floor_fade)
        };
        let target = if target.is_finite() { target.max(0.0) } else { 0.0 };

        // Instant fall on a choke. On an onset the gain falls at once only
        // as far as the new note has risen above the output's level, so the
        // output never overshoots and never drops in one sample: the onset
        // fires only once a pick has climbed 6 dB over the ringing note, and
        // falling straight to the target there cut the ringing note's boost
        // in one sample, a click. The rest falls over 1 ms, like any other
        // fall; otherwise the gain rises over 10 ms.
        if target < self.gain_db && self.choked {
            self.gain_db = target;
        } else if target < self.gain_db && self.last_was_onset {
            self.gain_db = target.max((output_level - smooth_level).min(self.gain_db));
        } else if target < self.gain_db {
            self.gain_db += (target - self.gain_db) * self.fall;
        } else {
            self.gain_db += (target - self.gain_db) * self.rise;
        }

        if self.gain_db == 0.0 {
            1.0
        } else {
            db_to_lin(self.gain_db)
        }
    }

    /// The current gain in dB (0 = untouched).
    #[must_use]
    pub fn gain_db(&self) -> f32 {
        self.gain_db
    }

    /// Whether the last sample fed to [`Self::next_gain`] was an onset.
    #[cfg_attr(not(test), allow(dead_code))]
    #[must_use]
    pub fn last_was_onset(&self) -> bool {
        self.last_was_onset
    }

    /// Whether the choke is holding the boost released (read by the tests).
    #[cfg_attr(not(test), allow(dead_code))]
    #[must_use]
    pub fn is_choked(&self) -> bool {
        self.choked
    }
}

/// The mean of the last `len` values, in O(1) per sample, in a fixed ring.
/// The sum is rebuilt from the ring every time it wraps, so rounding never
/// drifts. Sized in `resize`; `push` never allocates.
struct RunningMean {
    ring: Vec<f32>,
    pos: usize,
    sum: f64,
}

impl RunningMean {
    fn new() -> Self {
        Self {
            ring: Vec::new(),
            pos: 0,
            sum: 0.0,
        }
    }

    /// Sets the length in samples and clears. May allocate.
    fn resize(&mut self, len: usize) {
        self.ring.resize(len.max(1), 0.0);
        self.clear();
    }

    fn clear(&mut self) {
        self.ring.fill(0.0);
        self.pos = 0;
        self.sum = 0.0;
    }

    /// Adds one value and returns the mean of the last `len`.
    fn push(&mut self, x: f32) -> f32 {
        self.sum += f64::from(x) - f64::from(self.ring[self.pos]);
        self.ring[self.pos] = x;
        self.pos += 1;
        if self.pos == self.ring.len() {
            self.pos = 0;
            self.sum = self.ring.iter().map(|&v| f64::from(v)).sum();
        }
        #[allow(clippy::cast_possible_truncation, clippy::cast_precision_loss)]
        let mean = (self.sum / self.ring.len() as f64) as f32;
        mean
    }
}

/// The sustain's look-ahead: feed it [`Sustain::gain_db`] for each sample
/// as it arrives, play the guitar [`LookAhead::latency`] samples late, and
/// multiply each late sample by the gain [`LookAhead::next_gain`] returns.
///
/// The gain it returns for a sample is the lowest gain the law gave over
/// the 2 ms after that sample, smoothed by two running means about 1 ms
/// long. Each mean reaches only into that lowest-gain window, so the gain
/// is never above the law's for the sample it is applied to: the output
/// never rises over what the law allowed, and a pick is never boosted. A
/// fall the law makes at once is spread over the 2 ms before it, and the
/// gain moves at most `MAX_BOOST_DB` / (about 1 ms of samples) per sample.
pub struct LookAhead {
    /// The look-ahead in samples: the delay the caller gives the audio.
    delay: usize,
    /// The lowest gain over the last `delay + 1` samples (pushed negated).
    lowest: WindowPeak,
    /// Two running means in a row: a triangular smoothing whose reach
    /// stays inside the lowest gain's window.
    first: RunningMean,
    second: RunningMean,
}

impl LookAhead {
    /// A look-ahead sized for `sample_rate`. Allocates; call from `init`.
    #[must_use]
    pub fn new(sample_rate: f32) -> Self {
        let mut l = Self {
            delay: 1,
            lowest: WindowPeak::new(),
            first: RunningMean::new(),
            second: RunningMean::new(),
        };
        l.set_sample_rate(sample_rate);
        l
    }

    /// Resizes for a new sample rate, then resets. May allocate; call from
    /// `init` or `reset`, never from `process`.
    pub fn set_sample_rate(&mut self, sample_rate: f32) {
        let sr = if sample_rate.is_finite() && sample_rate > 0.0 {
            sample_rate
        } else {
            48_000.0
        };
        self.delay = samples_in(LOOKAHEAD_SECONDS, sr);
        self.lowest.resize(self.delay + 1);
        // Two means of `len` reach back 2·len − 2 samples, which must stay
        // within the lowest gain's `delay` samples.
        let len = self.delay / 2 + 1;
        self.first.resize(len);
        self.second.resize(len);
        self.reset();
    }

    /// Forgets the gains so far: no boost. Does not allocate.
    pub fn reset(&mut self) {
        self.lowest.clear();
        self.first.clear();
        self.second.clear();
    }

    /// How late the caller plays the guitar, in samples (2 ms).
    #[must_use]
    pub fn latency(&self) -> usize {
        self.delay
    }

    /// Takes the law's gain (dB) for the newest sample and returns the
    /// linear gain for the sample [`Self::latency`] samples older.
    pub fn next_gain(&mut self, gain_db: f32) -> f32 {
        let g = if gain_db.is_finite() {
            gain_db.clamp(0.0, MAX_BOOST_DB)
        } else {
            0.0
        };
        let lowest = -self.lowest.push(-g);
        let smoothed = self.second.push(self.first.push(lowest));
        if smoothed == 0.0 {
            1.0
        } else {
            db_to_lin(smoothed)
        }
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{
        count_allocations, decaying_harmonic, karplus_strong, noise_floor, rms, stiff_string_pluck,
    };

    /// Default Noise Floor (param 49).
    const FLOOR: f32 = -66.0;

    /// Karplus-Strong plucks across the guitar range: E2, A2, D3, G3, B3, E4,
    /// E5 and E6.
    const NECK: [f32; 8] = [82.41, 110.0, 146.83, 196.0, 246.94, 329.63, 659.26, 1318.51];

    struct Run {
        out: Vec<f32>,
        gain_db: Vec<f32>,
        onset: Vec<bool>,
        choked: Vec<bool>,
    }

    fn run(x: &[f32], sample_rate: f32, amount: f32, floor: f32) -> Run {
        let mut s = Sustain::new(sample_rate);
        let mut r = Run {
            out: Vec::with_capacity(x.len()),
            gain_db: Vec::with_capacity(x.len()),
            onset: Vec::with_capacity(x.len()),
            choked: Vec::with_capacity(x.len()),
        };
        for &v in x {
            let g = s.next_gain(v, amount, floor);
            r.out.push(v * g);
            r.gain_db.push(s.gain_db());
            r.onset.push(s.last_was_onset());
            r.choked.push(s.is_choked());
        }
        r
    }

    fn db(x: f32) -> f32 {
        20.0 * x.max(1e-30).log10()
    }

    fn peak_of(x: &[f32]) -> f32 {
        x.iter().fold(0.0f32, |m, s| m.max(s.abs()))
    }

    fn frames(sample_rate: f32, seconds: f32) -> usize {
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let n = (sample_rate * seconds).round() as usize;
        n
    }

    /// RMS level in dB of consecutive 10 ms windows.
    fn window_db(x: &[f32], sample_rate: f32) -> Vec<f32> {
        x.chunks_exact(frames(sample_rate, 0.010))
            .map(|w| db(rms(w)))
            .collect()
    }

    /// Seconds until the 10 ms RMS first sits 20 dB under the first window.
    #[allow(clippy::cast_precision_loss)]
    fn time_to_fall_20_db(x: &[f32], sample_rate: f32) -> Option<f32> {
        let w = window_db(x, sample_rate);
        w.iter()
            .position(|&l| l <= w[0] - 20.0)
            .map(|i| i as f32 * 0.010)
    }

    /// Largest per-sample gain change, in dB, on samples that are not onsets.
    fn largest_step_outside_onsets(r: &Run) -> f32 {
        (1..r.gain_db.len())
            .filter(|&i| !r.onset[i])
            .map(|i| (r.gain_db[i] - r.gain_db[i - 1]).abs())
            .fold(0.0, f32::max)
    }

    #[test]
    fn stretch_factor_maps_amount() {
        assert!((stretch_factor(0.0) - 1.0).abs() < 1e-6);
        assert!((stretch_factor(0.5) - 8.0f32.sqrt()).abs() < 1e-4);
        assert!((stretch_factor(1.0) - 8.0).abs() < 1e-5);
        // Out-of-range amounts clamp.
        assert!((stretch_factor(-1.0) - 1.0).abs() < 1e-6);
        assert!((stretch_factor(2.0) - 8.0).abs() < 1e-5);
    }

    #[test]
    fn zero_amount_is_unity_gain() {
        let x = karplus_strong(110.0, 0.8, 48_000.0, 1.0, 1);
        let r = run(&x, 48_000.0, 0.0, FLOOR);
        assert!(r.out == x, "amount 0 changed the signal");
    }

    #[test]
    fn attack_peak_not_boosted() {
        for sr in [44_100.0, 48_000.0, 96_000.0] {
            for f in NECK {
                let x = karplus_strong(f, 0.8, sr, 0.3, 3);
                let first = frames(sr, 0.050);
                for amount in [0.5, 1.0] {
                    let r = run(&x, sr, amount, FLOOR);
                    let boost = db(peak_of(&r.out[..first])) - db(peak_of(&x[..first]));
                    assert!(
                        boost <= 0.1,
                        "sr={sr} f={f} amount={amount}: attack peak raised by {boost} dB"
                    );
                }
            }
        }
    }

    #[test]
    fn decay_is_stretched() {
        let sr = 48_000.0;
        // 60 dB over 3 s: the input takes 1 s to fall 20 dB.
        let x = decaying_harmonic(196.0, 0.9, 8, 3.0, sr, 3.5);
        let t_in = time_to_fall_20_db(&x, sr).expect("the input never fell 20 dB");
        assert!((t_in - 1.0).abs() < 0.03, "input 20 dB time {t_in}");

        let ratios: Vec<f32> = [0.0, 0.25, 0.5, 0.75, 1.0]
            .iter()
            .map(|&amount| {
                let r = run(&x, sr, amount, FLOOR);
                let t = time_to_fall_20_db(&r.out, sr)
                    .unwrap_or_else(|| panic!("amount {amount}: output never fell 20 dB"));
                t / t_in
            })
            .collect();

        assert!((ratios[0] - 1.0).abs() < 0.03, "amount 0 changed the decay: {ratios:?}");
        assert!(ratios[2] >= 1.8, "amount 50% stretched only ×{}: {ratios:?}", ratios[2]);
        assert!(ratios[1] > ratios[0] + 0.3, "amount 25% barely stretched: {ratios:?}");
        assert!(ratios[2] > ratios[1] + 0.2, "amount 50% no longer than 25%: {ratios:?}");
        for pair in ratios.windows(2) {
            assert!(pair[1] >= pair[0] - 0.02, "stretch shrank with more amount: {ratios:?}");
        }
    }

    #[test]
    fn gain_never_exceeds_max_boost() {
        let sr = 48_000.0;
        // Falls 120 dB over 4 s, so the cap is reached with a low floor.
        let tone = decaying_harmonic(110.0, 0.9, 8, 2.0, sr, 4.0);
        let r = run(&tone, sr, 1.0, -90.0);
        let max = r.gain_db.iter().copied().fold(0.0, f32::max);
        assert!(max <= MAX_BOOST_DB + 1e-3, "gain {max} dB is over the cap");
        assert!(max >= MAX_BOOST_DB - 0.1, "the cap was never reached ({max} dB)");

        for f in NECK {
            let x = karplus_strong(f, 0.8, sr, 3.0, 4);
            for floor in [-90.0, FLOOR, -40.0] {
                let r = run(&x, sr, 1.0, floor);
                let max = r.gain_db.iter().copied().fold(0.0, f32::max);
                assert!(max <= MAX_BOOST_DB + 1e-3, "f={f} floor={floor}: gain {max} dB");
            }
        }
    }

    #[test]
    fn noise_below_floor_not_boosted() {
        let sr = 48_000.0;
        let x = noise_floor(-80.0, sr, 2.0, 9);
        for amount in [0.5, 1.0] {
            let r = run(&x, sr, amount, FLOOR);
            let change = db(rms(&r.out)) - db(rms(&x));
            assert!(change.abs() < 0.1, "amount {amount}: noise level changed by {change} dB");
            let max = r.gain_db.iter().copied().fold(0.0, f32::max);
            assert!(max < 0.01, "amount {amount}: noise was boosted by {max} dB");
        }
    }

    #[test]
    fn tail_fades_not_cliffs() {
        let sr = 48_000.0;
        // A fast-ish decay (60 dB/s) that crosses the noise floor about
        // 1 s in, with up to 30 dB of boost to give back on the way.
        let x = decaying_harmonic(220.0, 0.9, 8, 1.0, sr, 4.0);
        let w_in = window_db(&x, sr);
        assert!(
            w_in.iter().any(|&l| l < FLOOR - 20.0),
            "the input never crossed the noise floor"
        );
        for amount in [0.5, 1.0] {
            let r = run(&x, sr, amount, FLOOR);
            let w_out = window_db(&r.out, sr);
            // From 100 ms on, until the input is far below anything audible.
            for i in 10..w_out.len() {
                if w_in[i] < -110.0 {
                    break;
                }
                let drop = w_out[i - 1] - w_out[i];
                assert!(
                    drop <= 3.0,
                    "amount {amount}: the tail dropped {drop} dB in 10 ms at {} ms (input {} dBFS)",
                    i * 10,
                    w_in[i]
                );
            }
        }
    }

    #[test]
    fn mute_chokes_note() {
        let sr = 48_000.0;
        let tone = decaying_harmonic(196.0, 0.9, 8, 3.0, sr, 2.0);
        // A mute 1 s in: the input falls 30 dB over 50 ms, then keeps decaying.
        let at = frames(sr, 1.0);
        let muted: Vec<f32> = tone
            .iter()
            .enumerate()
            .map(|(i, &s)| {
                #[allow(clippy::cast_precision_loss)]
                let t = i.saturating_sub(at) as f32 / sr;
                s * 10.0f32.powf(-30.0 * (t / 0.050).min(1.0) / 20.0)
            })
            .collect();
        let before = frames(sr, 0.95)..at;
        let after = frames(sr, 1.15)..frames(sr, 1.25);
        let in_drop = db(rms(&muted[before.clone()])) - db(rms(&muted[after.clone()]));
        assert!(in_drop >= 30.0, "the test mute only dropped {in_drop} dB");

        for amount in [0.5, 1.0] {
            let r = run(&muted, sr, amount, FLOOR);
            assert!(r.gain_db[at - 1] > 6.0, "amount {amount}: sustain was not boosting before the mute");
            let out_drop = db(rms(&r.out[before.clone()])) - db(rms(&r.out[after.clone()]));
            assert!(
                out_drop >= in_drop,
                "amount {amount}: the output fell {out_drop} dB, less than the input's {in_drop} dB (the sustain fought the mute)"
            );
        }
    }

    #[test]
    fn repick_after_long_sustain_no_overshoot() {
        let sr = 48_000.0;
        for f in [110.0, 196.0] {
            let mut x = karplus_strong(f, 0.8, sr, 3.0, 7);
            let at = x.len();
            x.extend(karplus_strong(f, 0.8, sr, 0.5, 8));
            let r = run(&x, sr, 1.0, FLOOR);
            assert!(r.gain_db[at - 1] > 10.0, "f={f}: little boost before the re-pick ({} dB)", r.gain_db[at - 1]);
            let window = at..at + frames(sr, 0.050);
            let overshoot = db(peak_of(&r.out[window.clone()])) - db(peak_of(&x[window]));
            assert!(overshoot <= 0.5, "f={f}: the re-pick overshot by {overshoot} dB");
        }
    }

    /// Regression (listening test, 2026-11-20: "a static click" when
    /// a note is hit). A note picked while another still rings with boost
    /// clicked: the onset fires only once the new pick has climbed 6 dB over
    /// the ringing note, and the gain then fell straight to 0 dB, cutting the
    /// ringing note's boost (up to 20 dB) in one sample. The output's level
    /// (the gain plus the input's 30 ms peak, as the sustain sees it) must
    /// never drop more than 1 dB in one sample in the first 20 ms after the
    /// pick, and the output must not overshoot the loudest input so far.
    #[test]
    fn repick_over_ringing_note_does_not_click() {
        // (ringing note, picked note), across the neck.
        const PAIRS: [(f32, f32); 5] = [
            (123.47, 82.41),
            (82.41, 110.0),
            (146.83, 196.0),
            (246.94, 329.63),
            (659.26, 987.77),
        ];
        for sr in [44_100.0, 48_000.0] {
            let at = frames(sr, 1.5);
            let after = at..at + frames(sr, 0.020);
            for (ringing, picked) in PAIRS {
                // A louder, a similar and a softer pick than the ringing note.
                for level in [0.8, 0.2, 0.05] {
                    let mut x = stiff_string_pluck(ringing, 0.8, 0.0, sr, 2.0, 5);
                    let pick = stiff_string_pluck(picked, level, 0.0, sr, 0.5, 6);
                    for (v, p) in x[at..].iter_mut().zip(&pick) {
                        *v += p;
                    }
                    let mut window = WindowPeak::new();
                    window.resize(samples_in(SMOOTH_WINDOW_SECONDS, sr));
                    let smooth_db: Vec<f32> = x.iter().map(|v| db(window.push(v.abs()))).collect();
                    let loudest = peak_of(&x[..after.end]);
                    for amount in [0.5, 1.0] {
                        let what = format!("sr={sr} {ringing} Hz ringing, {picked} Hz picked at {level}, amount={amount}");
                        let r = run(&x, sr, amount, FLOOR);
                        assert!(r.gain_db[at - 1] > 6.0, "{what}: the ringing note had little boost ({} dB)", r.gain_db[at - 1]);
                        let drop = after
                            .clone()
                            .map(|i| (r.gain_db[i - 1] + smooth_db[i - 1]) - (r.gain_db[i] + smooth_db[i]))
                            .fold(0.0, f32::max);
                        assert!(drop <= 1.0, "{what}: the output level dropped {drop} dB in one sample (a click)");
                        let overshoot = db(peak_of(&r.out[after.clone()])) - db(loudest);
                        assert!(overshoot <= 0.5, "{what}: the output overshot the loudest input by {overshoot} dB");
                    }
                }
            }
        }
    }

    #[test]
    fn gain_changes_smoothly() {
        for sr in [44_100.0, 48_000.0] {
            for f in NECK {
                let x = karplus_strong(f, 0.8, sr, 2.0, 5);
                for amount in [0.25, 0.5, 1.0] {
                    let r = run(&x, sr, amount, FLOOR);
                    let step = largest_step_outside_onsets(&r);
                    assert!(
                        step < 0.1,
                        "sr={sr} f={f} amount={amount}: gain moved {step} dB in one sample"
                    );
                }
            }
        }
    }

    /// Regression: single bright low notes once tripped the choke about
    /// 100 ms in, because the fast follower sags between the peaks of one
    /// low-E period. A stiff string (upper partials decaying faster than
    /// the fundamental) on E2 and D3 must get the stretch with no choke and
    /// no gain step over 0.1 dB, at the default settings.
    #[test]
    fn low_string_plucks_stretched_without_choke() {
        let sr = 48_000.0;
        for f in [82.41, 146.83] {
            for inharmonicity in [0.0, 0.0002] {
                let x = stiff_string_pluck(f, 0.8, inharmonicity, sr, 4.0, 7);
                let t_in = time_to_fall_20_db(&x, sr).expect("the input never fell 20 dB");
                let r = run(&x, sr, 0.5, FLOOR);
                let what = format!("f={f} B={inharmonicity}");
                if let Some(i) = r.choked.iter().position(|&c| c) {
                    #[allow(clippy::cast_precision_loss)]
                    let at = i as f32 / sr;
                    panic!("{what}: the choke engaged at {at} s on a single note");
                }
                let step = largest_step_outside_onsets(&r);
                assert!(step <= 0.1, "{what}: gain moved {step} dB in one sample");
                let t_out = time_to_fall_20_db(&r.out, sr).unwrap_or(f32::INFINITY);
                assert!(
                    t_out >= 1.8 * t_in,
                    "{what}: stretched only ×{} ({t_in} s → {t_out} s)",
                    t_out / t_in
                );
            }
        }
    }

    /// Regression: with input hiss, the smooth follower steps each time a
    /// hiss peak leaves its window, and near the noise floor those steps
    /// once passed straight into the gain. Plucks across the neck decaying
    /// into -80 dBFS hiss must keep the gain within 0.1 dB per sample.
    #[test]
    fn decay_into_hiss_changes_gain_smoothly() {
        for sr in [44_100.0, 48_000.0] {
            let hiss = noise_floor(-80.0, sr, 5.0, 11);
            for f in NECK {
                for inharmonicity in [0.0, 0.0002] {
                    let mut x = stiff_string_pluck(f, 0.8, inharmonicity, sr, 5.0, 3);
                    for (v, n) in x.iter_mut().zip(&hiss) {
                        *v += n;
                    }
                    for amount in [0.5, 1.0] {
                        let what = format!("sr={sr} f={f} B={inharmonicity} amount={amount}");
                        let r = run(&x, sr, amount, FLOOR);
                        let max = r.gain_db.iter().copied().fold(0.0, f32::max);
                        assert!(max > 10.0, "{what}: little sustain ({max} dB)");
                        let last = *r.gain_db.last().unwrap();
                        assert!(last < 0.5, "{what}: the tail never reached the floor ({last} dB)");
                        let step = largest_step_outside_onsets(&r);
                        assert!(step <= 0.1, "{what}: gain moved {step} dB in one sample");
                    }
                }
            }
        }
    }

    #[test]
    fn sustain_across_sample_rates() {
        for sr in [44_100.0, 48_000.0, 96_000.0, 192_000.0] {
            let x = karplus_strong(110.0, 0.8, sr, 1.5, 6);
            let r = run(&x, sr, 1.0, FLOOR);
            assert!(r.out.iter().all(|s| s.is_finite()), "sr={sr}: non-finite output");
            assert!(
                peak_of(&r.out) <= peak_of(&x) * (1.0 + 1e-5),
                "sr={sr}: output peak above the input peak"
            );
            let step = largest_step_outside_onsets(&r);
            assert!(step < 0.1, "sr={sr}: gain moved {step} dB in one sample");
            let last = *r.gain_db.last().unwrap();
            assert!(last > 3.0, "sr={sr}: no sustain after 1.5 s ({last} dB)");
        }
    }

    #[test]
    fn hostile_input_keeps_gain_finite_and_capped() {
        let mut s = Sustain::new(48_000.0);
        let hostile = [f32::NAN, f32::INFINITY, f32::NEG_INFINITY, 1e30, -1e30, 0.0, 1e-38];
        for i in 0..96_000usize {
            #[allow(clippy::cast_precision_loss)]
            let x = if i % 97 == 0 {
                hostile[(i / 97) % hostile.len()]
            } else {
                0.5 * (i as f32 * 0.05).sin() * (-(i as f32) / 20_000.0).exp()
            };
            let amount = if i % 1000 < 500 { 1.0 } else { 0.0 };
            let g = s.next_gain(x, amount, -90.0);
            assert!(g.is_finite() && g >= 1.0, "sample {i}: gain {g}");
            assert!(s.gain_db() <= MAX_BOOST_DB + 1e-3, "sample {i}: gain {} dB", s.gain_db());
        }
    }

    #[test]
    fn window_peak_is_the_max_of_the_window() {
        let mut w = WindowPeak::new();
        w.resize(5);
        let x: Vec<f32> = (0..200u32)
            .map(|i| ((i.wrapping_mul(2_654_435_761) >> 20) % 1000) as f32)
            .collect();
        for (i, &v) in x.iter().enumerate() {
            let got = w.push(v);
            let want = x[i.saturating_sub(4)..=i].iter().copied().fold(0.0, f32::max);
            assert_eq!(got, want, "sample {i}");
        }
    }

    #[test]
    fn sustain_does_not_allocate() {
        let mut s = Sustain::new(48_000.0);
        let mut ahead = LookAhead::new(48_000.0);
        let x = karplus_strong(196.0, 0.8, 48_000.0, 0.5, 2);
        let (_, allocations) = count_allocations(|| {
            for (i, &v) in x.iter().enumerate() {
                #[allow(clippy::cast_precision_loss)]
                let amount = (i % 480) as f32 / 480.0;
                let _ = s.next_gain(v, amount, FLOOR);
                let _ = ahead.next_gain(s.gain_db());
            }
            s.reset();
            ahead.reset();
            for &v in &x {
                let _ = s.next_gain(v, 0.5, FLOOR);
                let _ = ahead.next_gain(s.gain_db());
            }
        });
        assert_eq!(allocations, 0, "the sustain allocated while processing");
    }

    // ── The look-ahead ────────────────────────────────────────────

    /// The law's gain (dB) for each sample of `x`, and the look-ahead's gain
    /// (dB) for each sample it reached, aligned to the sample it applies to.
    fn run_look_ahead(x: &[f32], sample_rate: f32, amount: f32) -> (Vec<f32>, Vec<f32>) {
        let mut s = Sustain::new(sample_rate);
        let mut ahead = LookAhead::new(sample_rate);
        let mut law = Vec::with_capacity(x.len());
        let mut late = Vec::with_capacity(x.len());
        for &v in x {
            let _ = s.next_gain(v, amount, FLOOR);
            law.push(s.gain_db());
            late.push(db(ahead.next_gain(s.gain_db())));
        }
        // The gain returned with sample n is for sample n − latency.
        (law, late.split_off(ahead.latency()))
    }

    /// Notes picked over a ringing note across the neck, as in
    /// `repick_over_ringing_note_does_not_click`: (signal, pick sample).
    fn repicks(sample_rate: f32) -> Vec<(Vec<f32>, usize)> {
        const PAIRS: [(f32, f32); 4] = [(123.47, 82.41), (82.41, 110.0), (146.83, 196.0), (246.94, 329.63)];
        let at = frames(sample_rate, 1.5);
        let mut out = Vec::new();
        for (ringing, picked) in PAIRS {
            for level in [0.8, 0.2] {
                let mut x = stiff_string_pluck(ringing, 0.8, 0.0, sample_rate, 1.7, 5);
                let pick = stiff_string_pluck(picked, level, 0.0, sample_rate, 0.2, 6);
                for (v, p) in x[at..].iter_mut().zip(&pick) {
                    *v += p;
                }
                out.push((x, at));
            }
        }
        out
    }

    #[test]
    fn look_ahead_is_2_ms() {
        for (sr, want) in [(44_100.0, 88), (48_000.0, 96), (96_000.0, 192), (192_000.0, 384)] {
            assert_eq!(LookAhead::new(sr).latency(), want, "sr={sr}");
        }
    }

    #[test]
    fn look_ahead_never_raises_the_gain() {
        // The look-ahead only brings falls forward: for every sample its
        // gain is at most the law's, so nothing is boosted that the law did
        // not boost (the attack and re-pick tests above still hold).
        for sr in [44_100.0, 48_000.0, 96_000.0] {
            for (x, _) in repicks(sr) {
                for amount in [0.5, 1.0] {
                    let (law, late) = run_look_ahead(&x, sr, amount);
                    for (i, (&a, &l)) in late.iter().zip(&law).enumerate() {
                        assert!(a <= l + 1e-3, "sr={sr} amount={amount} sample {i}: look-ahead {a} dB over the law's {l} dB");
                    }
                }
            }
        }
    }

    /// Regression (listening report, 2026-11-23: still "a crackle/static
    /// click right at the start of a picked note" after the re-pick fix).
    /// A pick over a note the sustain is boosting takes the boost away in
    /// steps of up to 20 dB per sample that follow the pick's waveform. With
    /// the look-ahead the gain never moves more than `MAX_BOOST_DB` over
    /// its 1 ms means per sample (well under 1 dB), and it keeps the
    /// ringing note's boost until the fall it brings forward.
    #[test]
    fn look_ahead_gain_moves_smoothly_through_a_repick() {
        for sr in [44_100.0, 48_000.0] {
            let mut law_worst = 0.0f32;
            #[allow(clippy::cast_precision_loss)]
            let bound = MAX_BOOST_DB / (LookAhead::new(sr).latency() / 2 + 1) as f32 + 1e-3;
            assert!(bound < 1.0, "sr={sr}: bound {bound} dB");
            for (x, at) in repicks(sr) {
                for amount in [0.5, 1.0] {
                    let (law, late) = run_look_ahead(&x, sr, amount);
                    let around = at - frames(sr, 0.01)..at + frames(sr, 0.03);
                    let step = |g: &[f32]| around.clone().map(|i| (g[i] - g[i - 1]).abs()).fold(0.0, f32::max);
                    law_worst = law_worst.max(step(&law));
                    let s = step(&late);
                    assert!(s <= bound, "sr={sr} amount={amount}: the look-ahead gain moved {s} dB in one sample");
                    // Before the pick it keeps the ringing note's boost.
                    let before = at - frames(sr, 0.01) - 1;
                    assert!(law[before] > 6.0, "sr={sr} amount={amount}: little boost before the pick");
                    assert!(
                        (late[before] - law[before]).abs() < 0.25,
                        "sr={sr} amount={amount}: the look-ahead is {} dB, the law {} dB, before the pick",
                        late[before],
                        law[before]
                    );
                }
            }
            assert!(law_worst > 10.0, "sr={sr}: the law no longer steps at a re-pick ({law_worst} dB)");
        }
    }

    #[test]
    fn look_ahead_at_zero_amount_is_unity() {
        let x = karplus_strong(110.0, 0.8, 48_000.0, 1.0, 1);
        let mut s = Sustain::new(48_000.0);
        let mut ahead = LookAhead::new(48_000.0);
        for &v in &x {
            let _ = s.next_gain(v, 0.0, FLOOR);
            assert!(ahead.next_gain(s.gain_db()) == 1.0, "amount 0 changed the gain");
        }
    }
}
