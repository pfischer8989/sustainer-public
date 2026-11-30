//! Pitch tracker: YIN on the mono sum.
//!
//! The harmony stage (`harmony`) reads it for the shifter's splice length,
//! the chord fade and, through `key_scale`, the note name.
//!
//! - **Analysis rate.** The input is low-passed (4th-order Butterworth at
//!   2 kHz) and decimated by a whole factor to about 11 kHz, whatever the
//!   host rate (10.7–12 kHz from 44.1 to 192 kHz), so the cost per second is
//!   the same at every host rate.
//! - **Frame.** Long enough for two periods at the 70 Hz floor: the YIN
//!   window is one 70 Hz period and the largest lag is another, about
//!   29 ms in all. The window always ends at the newest sample, so a note is
//!   tracked as soon as one window plus one of its periods has been played.
//!   A new estimate comes every hop, about 3 ms.
//! - **YIN.** The difference function and its cumulative-mean
//!   normalisation. The estimate is the first dip whose floor is under 0.15
//!   and also within 0.1 of the deepest dip's, so a shallow dip at a
//!   fraction of the period never wins over the period itself. Each dip's
//!   floor is refined with a parabola, because on a high note the true dip
//!   falls between lags and its sampled value understates its depth. The
//!   period is then refined with a parabola on the difference function.
//! - **Outputs** ([`PitchEstimate`]): the period, a confidence (1 − the
//!   normalised dip), "has note" (a dip was found and the level is above
//!   −70 dBFS) and "chord" (low confidence with sustained level: no note for
//!   60 ms while the level is above −50 dBFS; it holds until a note returns
//!   or the input falls silent). A fifth (a power chord) is periodic at the
//!   octave below its root, so it is tracked as that note, not as a chord.
//!
//! Buffers are sized in [`PitchTracker::set_sample_rate`] (call it from
//! `init` or `reset`); [`PitchTracker::process_sample`] and
//! [`PitchTracker::process`] never allocate. The tracker adds no latency to
//! anything: it only reports.
//!
//! The constants below are the approved tracker, not tuning knobs, and must
//! not change without a reviewed decision.

// The block `process` and the analysis-rate, frame-length and work
// accessors are used only by the tests; the harmony feeds it per sample.
#![cfg_attr(not(test), allow(dead_code))]

use std::f64::consts::TAU;

/// Target analysis rate. The decimation factor is the whole number nearest
/// `host rate / ANALYSIS_RATE`.
const ANALYSIS_RATE: f32 = 11_025.0;
/// Lowest frequency tracked (below the low E's 82.4 Hz, with margin).
const MIN_FREQUENCY: f32 = 70.0;
/// Highest frequency tracked (above E6's 1318.5 Hz, with margin).
const MAX_FREQUENCY: f32 = 1_600.0;
/// Time between estimates.
const HOP_SECONDS: f32 = 0.003;
/// A normalised dip under this is a note.
const THRESHOLD: f32 = 0.15;
/// The chosen dip's floor may be at most this much above the deepest one's.
const DIP_MARGIN: f32 = 0.10;
/// Anti-alias and analysis low-pass cutoff.
const LOW_PASS_HZ: f64 = 2_000.0;
/// Q of the two sections of a 4th-order Butterworth low-pass.
const BUTTERWORTH_Q: [f64; 2] = [0.541_196_100_146_197, 1.306_562_964_876_377];
/// Below this level (RMS over the YIN window, dBFS) there is no note.
const SILENCE_GATE_DB: f32 = -70.0;
/// "Chord" needs the level above this (RMS over the YIN window, dBFS).
const CHORD_GATE_DB: f32 = -50.0;
/// "Chord" needs no note for this long at that level. A single note locks
/// well before (about 15–30 ms after the pick).
const CHORD_HOLD_SECONDS: f32 = 0.060;
/// Level reported for silence, so the dB arithmetic stays finite.
const SILENCE_DB: f32 = -200.0;
/// Input is clamped here so a hostile input never overflows the sums.
const MAX_INPUT: f32 = 1.0e6;
/// Filter states smaller than this are flushed to zero (no denormals).
const DENORMAL: f64 = 1.0e-30;

/// What the tracker last reported.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct PitchEstimate {
    /// The best candidate period, in samples at the host rate (0 in
    /// silence). Only meaningful when `has_note` is set.
    pub period: f32,
    /// 1 − the normalised YIN dip at `period`, in `[0, 1]`: 1 is perfectly
    /// periodic.
    pub confidence: f32,
    /// A single note is sounding and `period` is its period.
    pub has_note: bool,
    /// A sustained sound with no single pitch: a chord, or loud noise.
    pub chord: bool,
}

/// One biquad section, transposed direct form II, in `f64` so a 2 kHz
/// cutoff stays accurate at 192 kHz.
#[derive(Clone, Copy, Debug, Default)]
struct Biquad {
    b0: f64,
    b1: f64,
    b2: f64,
    a1: f64,
    a2: f64,
    z1: f64,
    z2: f64,
}

impl Biquad {
    /// RBJ low-pass at `cutoff` Hz with quality `q`.
    fn low_pass(cutoff: f64, q: f64, sample_rate: f64) -> Self {
        let w0 = TAU * cutoff / sample_rate;
        let (sin, cos) = w0.sin_cos();
        let alpha = sin / (2.0 * q);
        let a0 = 1.0 + alpha;
        Self {
            b0: (1.0 - cos) / 2.0 / a0,
            b1: (1.0 - cos) / a0,
            b2: (1.0 - cos) / 2.0 / a0,
            a1: -2.0 * cos / a0,
            a2: (1.0 - alpha) / a0,
            z1: 0.0,
            z2: 0.0,
        }
    }

    fn process(&mut self, x: f64) -> f64 {
        let y = self.b0 * x + self.z1;
        self.z1 = self.b1 * x - self.a1 * y + self.z2;
        self.z2 = self.b2 * x - self.a2 * y;
        if self.z1.abs() < DENORMAL {
            self.z1 = 0.0;
        }
        if self.z2.abs() < DENORMAL {
            self.z2 = 0.0;
        }
        y
    }

    fn clear(&mut self) {
        self.z1 = 0.0;
        self.z2 = 0.0;
    }
}

/// Whether lag `tau` is a dip (a local minimum) of `cmnd` within
/// `lo..=hi`. The ends of the range count as dips when they are lowest on
/// their inner side.
fn is_dip(cmnd: &[f32], tau: usize, lo: usize, hi: usize) -> bool {
    let left = if tau > lo { cmnd[tau - 1] } else { f32::INFINITY };
    let right = if tau < hi { cmnd[tau + 1] } else { f32::INFINITY };
    cmnd[tau] <= left && cmnd[tau] < right
}

/// The floor of the dip at lag `tau` (at least 1, at most `hi`): the vertex
/// of the parabola through it and its neighbours, or its own value at the
/// end of the range.
fn dip_floor(cmnd: &[f32], tau: usize, hi: usize) -> f32 {
    let b = cmnd[tau];
    if tau == 0 || tau >= hi {
        return b;
    }
    let (a, c) = (cmnd[tau - 1], cmnd[tau + 1]);
    let curve = a - 2.0 * b + c;
    if curve > 0.0 {
        let offset = (0.5 * (a - c) / curve).clamp(-0.5, 0.5);
        (b - 0.25 * (a - c) * offset).max(0.0)
    } else {
        b
    }
}

/// Monophonic YIN pitch tracker. Feed it the mono sum one sample at a time;
/// it reports a new [`PitchEstimate`] once per hop.
pub struct PitchTracker {
    /// Host sample rate.
    sample_rate: f32,
    /// Host samples per analysis sample.
    decimation: usize,
    /// Host rate / decimation.
    analysis_rate: f32,
    /// Smallest and largest lag searched, in analysis samples.
    tau_min: usize,
    tau_max: usize,
    /// YIN window, in analysis samples (one period at the 70 Hz floor).
    window: usize,
    /// Window + largest lag: the analysis samples each estimate reads.
    frame: usize,
    /// Analysis samples per hop.
    hop: usize,
    /// Hops without a note, at chord level, before "chord" is reported.
    chord_hops: u32,
    low_pass: [Biquad; 2],
    /// The last `frame` analysis samples, stored twice (at `i` and
    /// `i + frame`) so the whole frame is always one contiguous slice
    /// starting at `write`.
    ring: Vec<f32>,
    write: usize,
    /// Host samples since the last analysis sample.
    phase: usize,
    /// Analysis samples since the last estimate.
    since_hop: usize,
    /// The difference function d(τ), τ in `0..=tau_max`.
    diff: Vec<f32>,
    /// The cumulative-mean-normalised difference d′(τ).
    cmnd: Vec<f32>,
    /// Consecutive hops with no note at chord level.
    unvoiced_hops: u32,
    estimate: PitchEstimate,
    /// Multiply-adds done in the difference function since the last reset
    /// (the cost guard in the tests reads it).
    work: u64,
}

impl PitchTracker {
    /// A tracker sized for `sample_rate`. Allocates; call from `init`.
    #[must_use]
    pub fn new(sample_rate: f32) -> Self {
        let mut t = Self {
            sample_rate: 0.0,
            decimation: 1,
            analysis_rate: 0.0,
            tau_min: 2,
            tau_max: 2,
            window: 2,
            frame: 4,
            hop: 1,
            chord_hops: 1,
            low_pass: [Biquad::default(); 2],
            ring: Vec::new(),
            write: 0,
            phase: 0,
            since_hop: 0,
            diff: Vec::new(),
            cmnd: Vec::new(),
            unvoiced_hops: 0,
            estimate: PitchEstimate::default(),
            work: 0,
        };
        t.set_sample_rate(sample_rate);
        t
    }

    /// Re-derives the analysis rate, filter and sizes for a new host sample
    /// rate, then resets. May allocate; call from `init` or `reset`, never
    /// from `process`.
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        clippy::cast_precision_loss
    )]
    pub fn set_sample_rate(&mut self, sample_rate: f32) {
        let sr = if sample_rate.is_finite() && sample_rate > 0.0 {
            sample_rate
        } else {
            48_000.0
        };
        self.sample_rate = sr;
        self.decimation = ((sr / ANALYSIS_RATE).round() as usize).max(1);
        self.analysis_rate = sr / self.decimation as f32;
        self.tau_max = ((self.analysis_rate / MIN_FREQUENCY).ceil() as usize).max(4);
        self.tau_min =
            ((self.analysis_rate / MAX_FREQUENCY).floor() as usize).clamp(2, self.tau_max - 2);
        self.window = self.tau_max;
        self.frame = self.window + self.tau_max;
        self.hop = ((HOP_SECONDS * self.analysis_rate).round() as usize).max(1);
        self.chord_hops = ((CHORD_HOLD_SECONDS / self.hop_seconds()).ceil() as u32).max(1);
        // Keep the cutoff under the host Nyquist at very low host rates.
        let cutoff = LOW_PASS_HZ.min(0.45 * f64::from(sr));
        self.low_pass = BUTTERWORTH_Q.map(|q| Biquad::low_pass(cutoff, q, f64::from(sr)));
        self.ring.resize(2 * self.frame, 0.0);
        self.diff.resize(self.tau_max + 1, 0.0);
        self.cmnd.resize(self.tau_max + 1, 1.0);
        self.reset();
    }

    /// Forgets everything heard: silence, no note. Does not allocate.
    pub fn reset(&mut self) {
        for section in &mut self.low_pass {
            section.clear();
        }
        self.ring.fill(0.0);
        self.write = 0;
        self.phase = 0;
        self.since_hop = 0;
        self.diff.fill(0.0);
        self.cmnd.fill(1.0);
        self.unvoiced_hops = 0;
        self.estimate = PitchEstimate::default();
        self.work = 0;
    }

    /// Feeds one host-rate sample of the mono sum. Returns `true` when a new
    /// estimate is ready (once per hop). Never allocates.
    pub fn process_sample(&mut self, x: f32) -> bool {
        let x = if x.is_finite() {
            x.clamp(-MAX_INPUT, MAX_INPUT)
        } else {
            0.0
        };
        let mut y = f64::from(x);
        for section in &mut self.low_pass {
            y = section.process(y);
        }
        self.phase += 1;
        if self.phase < self.decimation {
            return false;
        }
        self.phase = 0;

        #[allow(clippy::cast_possible_truncation)]
        let y = y as f32;
        self.ring[self.write] = y;
        self.ring[self.write + self.frame] = y;
        self.write += 1;
        if self.write == self.frame {
            self.write = 0;
        }

        self.since_hop += 1;
        if self.since_hop < self.hop {
            return false;
        }
        self.since_hop = 0;
        self.analyse();
        true
    }

    /// Feeds a block of the mono sum and returns how many new estimates it
    /// produced; [`Self::estimate`] is the latest. Never allocates.
    pub fn process(&mut self, mono: &[f32]) -> usize {
        let mut hops = 0;
        for &x in mono {
            if self.process_sample(x) {
                hops += 1;
            }
        }
        hops
    }

    /// One YIN estimate over the current frame.
    #[allow(clippy::cast_precision_loss)]
    fn analyse(&mut self) {
        let frame = &self.ring[self.write..self.write + self.frame];
        let w = self.window;
        // The window is the newest `w` samples; lag τ compares it with the
        // `w` samples τ earlier.
        let base = self.frame - w;
        let newest = &frame[base..];

        let energy: f32 = newest.iter().map(|v| v * v).sum();
        let level_db = if energy > 0.0 {
            (10.0 * (energy / w as f32).log10()).max(SILENCE_DB)
        } else {
            SILENCE_DB
        };

        // Difference function and its cumulative-mean normalisation.
        self.diff[0] = 0.0;
        self.cmnd[0] = 1.0;
        let mut running = 0.0f32;
        for tau in 1..=self.tau_max {
            let lagged = &frame[base - tau..base - tau + w];
            let mut sum = 0.0f32;
            for (a, b) in newest.iter().zip(lagged) {
                let e = a - b;
                sum += e * e;
            }
            self.work += w as u64;
            self.diff[tau] = sum;
            running += sum;
            self.cmnd[tau] = if running > 0.0 {
                sum * tau as f32 / running
            } else {
                1.0
            };
        }

        // The deepest dip in the search range.
        let (lo, hi) = (self.tau_min, self.tau_max);
        let mut deepest = lo;
        let mut deepest_floor = f32::INFINITY;
        for tau in lo..=hi {
            if is_dip(&self.cmnd, tau, lo, hi) {
                let floor = dip_floor(&self.cmnd, tau, hi);
                if floor < deepest_floor {
                    deepest = tau;
                    deepest_floor = floor;
                }
            }
        }
        if deepest_floor.is_infinite() {
            deepest_floor = self.cmnd[deepest];
        }
        // The first dip under the threshold and near the deepest.
        let limit = THRESHOLD.min(deepest_floor + DIP_MARGIN);
        let mut chosen = None;
        for tau in lo..=hi {
            if is_dip(&self.cmnd, tau, lo, hi) {
                let floor = dip_floor(&self.cmnd, tau, hi);
                if floor < limit {
                    chosen = Some((tau, floor));
                    break;
                }
            }
        }
        let voiced = chosen.is_some();
        let (best, floor) = chosen.unwrap_or((deepest, deepest_floor));

        // Parabolic refinement on the difference function.
        let mut period = best as f32;
        if best > self.tau_min && best < self.tau_max {
            let (a, b, c) = (self.diff[best - 1], self.diff[best], self.diff[best + 1]);
            let curve = a - 2.0 * b + c;
            if curve > 0.0 {
                period += (0.5 * (a - c) / curve).clamp(-0.5, 0.5);
            }
        }

        let has_note = voiced && level_db > SILENCE_GATE_DB;
        if has_note {
            self.unvoiced_hops = 0;
            self.estimate.chord = false;
        } else if level_db > CHORD_GATE_DB {
            self.unvoiced_hops = self.unvoiced_hops.saturating_add(1);
            if self.unvoiced_hops >= self.chord_hops {
                self.estimate.chord = true;
            }
        } else {
            self.unvoiced_hops = 0;
            if level_db <= SILENCE_GATE_DB {
                self.estimate.chord = false;
            }
        }
        self.estimate.has_note = has_note;
        self.estimate.confidence = (1.0 - floor).clamp(0.0, 1.0);
        self.estimate.period = if energy > 0.0 {
            period * self.decimation as f32
        } else {
            0.0
        };
    }

    /// The latest estimate.
    #[must_use]
    pub fn estimate(&self) -> PitchEstimate {
        self.estimate
    }

    /// The tracked frequency in Hz when there is a note, else `None`.
    #[must_use]
    pub fn frequency(&self) -> Option<f32> {
        let e = self.estimate;
        (e.has_note && e.period > 0.0).then_some(self.sample_rate / e.period)
    }

    /// Seconds between estimates (about 3 ms).
    #[allow(clippy::cast_precision_loss)]
    #[must_use]
    pub fn hop_seconds(&self) -> f32 {
        self.hop as f32 / self.analysis_rate
    }

    /// Seconds of input each estimate reads (about 29 ms).
    #[allow(clippy::cast_precision_loss)]
    #[must_use]
    pub fn frame_seconds(&self) -> f32 {
        self.frame as f32 / self.analysis_rate
    }

    /// The analysis rate, in Hz (about 11 kHz).
    #[must_use]
    pub fn analysis_rate(&self) -> f32 {
        self.analysis_rate
    }

    /// Multiply-adds done in the difference function since the last reset.
    #[must_use]
    pub fn work(&self) -> u64 {
        self.work
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{
        bend, count_allocations, karplus_strong, karplus_strong_pitch, noise_floor, open_chord,
        two_note_chord,
    };

    /// Karplus-Strong plucks across the guitar range: E2, A2, D3, G3, B3, E4,
    /// E5 and E6.
    const NECK: [f32; 8] = [82.41, 110.0, 146.83, 196.0, 246.94, 329.63, 659.26, 1318.51];
    const RATES: [f32; 4] = [44_100.0, 48_000.0, 96_000.0, 192_000.0];

    /// Each estimate with the time (seconds from the first sample) at which
    /// it was reported.
    fn track(x: &[f32], sample_rate: f32) -> Vec<(f32, PitchEstimate)> {
        let mut t = PitchTracker::new(sample_rate);
        let mut out = Vec::new();
        for (i, &v) in x.iter().enumerate() {
            if t.process_sample(v) {
                #[allow(clippy::cast_precision_loss)]
                let time = (i + 1) as f32 / sample_rate;
                out.push((time, t.estimate()));
            }
        }
        out
    }

    fn cents(f: f32, reference: f32) -> f32 {
        1200.0 * (f / reference).log2()
    }

    fn estimate_hz(e: &PitchEstimate, sample_rate: f32) -> f32 {
        sample_rate / e.period
    }

    #[test]
    fn analysis_rate_is_about_11_khz_everywhere() {
        for sr in [22_050.0, 44_100.0, 48_000.0, 88_200.0, 96_000.0, 176_400.0, 192_000.0] {
            let t = PitchTracker::new(sr);
            let fa = t.analysis_rate();
            assert!((10_000.0..=12_500.0).contains(&fa), "sr={sr}: analysis rate {fa}");
            let hop = t.hop_seconds();
            assert!((0.0028..=0.0032).contains(&hop), "sr={sr}: hop {hop} s");
            let frame = t.frame_seconds();
            assert!(
                frame >= 2.0 / MIN_FREQUENCY && frame < 2.0 / MIN_FREQUENCY + 0.001,
                "sr={sr}: frame {frame} s is not two periods at {MIN_FREQUENCY} Hz"
            );
        }
    }

    #[test]
    fn tracks_plucks_across_the_neck() {
        for sr in RATES {
            for f in NECK {
                for seed in [1, 2] {
                    let truth = karplus_strong_pitch(f, sr);
                    let x = karplus_strong(f, 0.8, sr, 0.3, seed);
                    // The time from which every estimate has a note within
                    // ±10 cents.
                    let mut settled = None;
                    for (t, e) in track(&x, sr) {
                        let ok = e.has_note && cents(estimate_hz(&e, sr), truth).abs() <= 10.0;
                        if !ok {
                            settled = None;
                        } else if settled.is_none() {
                            settled = Some(t);
                        }
                    }
                    let settled = settled.unwrap_or_else(|| {
                        panic!("sr={sr} f={f} seed={seed}: never settled within ±10 cents")
                    });
                    assert!(
                        settled <= 0.050,
                        "sr={sr} f={f} seed={seed}: settled {} ms after the onset",
                        settled * 1000.0
                    );
                }
            }
        }
    }

    #[test]
    fn rare_octave_errors() {
        let mut frames = 0usize;
        let mut voiced = 0usize;
        let mut gross = 0usize;
        for sr in [44_100.0, 48_000.0] {
            for f in NECK {
                let truth = karplus_strong_pitch(f, sr);
                for seed in 1..=6 {
                    let x = karplus_strong(f, 0.8, sr, 0.25, seed);
                    for (t, e) in track(&x, sr) {
                        if t < 0.050 {
                            continue;
                        }
                        frames += 1;
                        if e.has_note {
                            voiced += 1;
                            // An octave, a twelfth or any wrong note.
                            if cents(estimate_hz(&e, sr), truth).abs() > 100.0 {
                                gross += 1;
                            }
                        }
                    }
                }
            }
        }
        #[allow(clippy::cast_precision_loss)]
        let (error_rate, voiced_rate) =
            (gross as f32 / voiced as f32, voiced as f32 / frames as f32);
        assert!(voiced_rate > 0.95, "only {voiced} of {frames} frames had a note");
        assert!(error_rate < 0.02, "{gross} of {voiced} frames were octave or wrong-note errors");
    }

    #[test]
    fn no_note_on_silence_or_noise() {
        for sr in [44_100.0, 48_000.0, 96_000.0] {
            let silent = track(&vec![0.0; 48_000], sr);
            assert!(!silent.is_empty());
            for (t, e) in &silent {
                assert!(!e.has_note && !e.chord, "sr={sr}: silence reported {e:?} at {t} s");
                assert_eq!(e.period, 0.0, "sr={sr}: silence has a period");
            }
            for level in [-80.0, -60.0, -40.0, -20.0, -6.0] {
                for seed in [3, 9] {
                    let x = noise_floor(level, sr, 1.0, seed);
                    if let Some((t, e)) = track(&x, sr).iter().find(|(_, e)| e.has_note) {
                        panic!(
                            "sr={sr} noise at {level} dBFS (seed {seed}): a note at {t} s: {e:?}"
                        );
                    }
                }
            }
        }
        // A note that stops is forgotten within a frame and a hop.
        let sr = 48_000.0;
        let mut x = karplus_strong(196.0, 0.8, sr, 0.3, 4);
        let stop = x.len();
        x.extend(std::iter::repeat_n(0.0, 9_600));
        let mut t = PitchTracker::new(sr);
        let probe = PitchTracker::new(sr);
        let allowed = probe.frame_seconds() + 2.0 * probe.hop_seconds();
        for (i, &v) in x.iter().enumerate() {
            if t.process_sample(v) && i > stop {
                #[allow(clippy::cast_precision_loss)]
                let after = (i - stop) as f32 / sr;
                if after > allowed {
                    assert!(!t.estimate().has_note, "a note {after} s after the input stopped");
                }
            }
        }
    }

    #[test]
    fn follows_a_bend() {
        let (f0, f1, start, length) = (110.0f32, 123.5f32, 0.2f32, 0.2f32);
        let pitch_at = |t: f32| f0 * (f1 / f0).powf(((t - start) / length).clamp(0.0, 1.0));
        for sr in [44_100.0, 48_000.0, 96_000.0] {
            let x = bend(f0, f1, 0.5, sr, 0.8, start, length);
            let lag = PitchTracker::new(sr).frame_seconds() / 2.0;
            for (t, e) in track(&x, sr) {
                if t < 0.050 {
                    continue;
                }
                assert!(e.has_note, "sr={sr}: lost the note at {t} s");
                // The estimate describes the frame it read, so compare with
                // the pitch played half a frame ago.
                let off = cents(estimate_hz(&e, sr), pitch_at(t - lag));
                assert!(off.abs() <= 15.0, "sr={sr}: {off} cents off at {t} s");
                if t > start + length + 2.0 * lag {
                    let settled = cents(estimate_hz(&e, sr), f1);
                    assert!(settled.abs() <= 15.0, "sr={sr}: {settled} cents off {f1} Hz at {t} s");
                }
            }
        }
    }

    #[test]
    fn chord_reports_chord() {
        // Two-note chords (thirds, which share no period in the tracked
        // range) and the strummed open E major chord.
        for sr in [44_100.0, 48_000.0] {
            for seed in [1, 4] {
                let chords = [
                    ("G3+B3", two_note_chord(196.0, 246.94, 0.8, sr, 0.4, seed)),
                    ("C3+E3", two_note_chord(130.81, 164.81, 0.8, sr, 0.4, seed)),
                    ("A2+C#3", two_note_chord(110.0, 138.59, 0.8, sr, 0.4, seed)),
                    ("open E", open_chord(0.8, sr, 0.4, seed)),
                ];
                for (name, x) in chords {
                    let hops = track(&x, sr);
                    let first = hops.iter().find(|(_, e)| e.chord).map(|&(t, _)| t);
                    assert!(
                        first.is_some_and(|t| t <= 0.100),
                        "sr={sr} seed={seed} {name}: chord first reported at {first:?} s"
                    );
                    let held: Vec<bool> = hops
                        .iter()
                        .filter(|(t, _)| (0.100..0.300).contains(t))
                        .map(|(_, e)| e.chord)
                        .collect();
                    #[allow(clippy::cast_precision_loss)]
                    let share = held.iter().filter(|&&c| c).count() as f32 / held.len() as f32;
                    assert!(
                        share >= 0.9,
                        "sr={sr} seed={seed} {name}: chord on only {share} of hops"
                    );
                }
            }
        }
        // Single notes never report a chord, alone or over a noise floor.
        for sr in RATES {
            let hiss = noise_floor(-80.0, sr, 0.6, 11);
            for f in NECK {
                let clean = karplus_strong(f, 0.8, sr, 0.6, 3);
                let noisy: Vec<f32> = clean.iter().zip(&hiss).map(|(a, b)| a + b).collect();
                for (what, x) in [("clean", clean), ("noisy", noisy)] {
                    if let Some((t, _)) = track(&x, sr).iter().find(|(_, e)| e.chord) {
                        panic!("sr={sr} f={f} {what}: a single note reported a chord at {t} s");
                    }
                }
            }
        }
    }

    #[test]
    fn tracker_does_not_allocate() {
        let sr = 48_000.0;
        let mut t = PitchTracker::new(sr);
        let mut x = karplus_strong(110.0, 0.8, sr, 0.3, 2);
        x.extend(open_chord(0.8, sr, 0.3, 5));
        x.extend(noise_floor(-40.0, sr, 0.2, 6));
        let (hops, allocations) = count_allocations(|| {
            let mut hops = 0;
            for chunk in x.chunks(512) {
                hops += t.process(chunk);
            }
            t.reset();
            for &v in &x {
                if t.process_sample(v) {
                    hops += 1;
                }
            }
            hops
        });
        assert_eq!(allocations, 0, "the tracker allocated while processing");
        assert!(hops > 400, "only {hops} estimates");
    }

    /// The cost guard: the difference function's multiply-adds per hop and
    /// per second of input, counted (not timed, so it is never flaky). The
    /// analysis rate is fixed, so the cost is about the same at every host
    /// rate: about 10 M multiply-adds per second.
    #[test]
    fn cost_per_hop_is_bounded() {
        for sr in RATES {
            let mut t = PitchTracker::new(sr);
            let x = karplus_strong(196.0, 0.8, sr, 1.0, 1);
            let hops = t.process(&x);
            #[allow(clippy::cast_precision_loss)]
            let per_hop = t.work() as f32 / hops as f32;
            #[allow(clippy::cast_precision_loss)]
            let per_second = t.work() as f32;
            assert!(per_hop <= 32_000.0, "sr={sr}: {per_hop} multiply-adds per hop");
            assert!(per_second <= 10.5e6, "sr={sr}: {per_second} multiply-adds per second");
            #[allow(clippy::cast_precision_loss)]
            let rate = hops as f32;
            assert!((320.0..=345.0).contains(&rate), "sr={sr}: {rate} estimates per second");
        }
    }

    #[test]
    fn hostile_input_stays_finite_and_recovers() {
        let sr = 48_000.0;
        let mut t = PitchTracker::new(sr);
        let hostile = [f32::NAN, f32::INFINITY, f32::NEG_INFINITY, 1e30, -1e30, 1e-38];
        for i in 0..48_000usize {
            #[allow(clippy::cast_precision_loss)]
            let tone = (i as f32 * 0.05).sin();
            let x = if i % 7 == 0 { hostile[(i / 7) % hostile.len()] } else { tone };
            if t.process_sample(x) {
                let e = t.estimate();
                assert!(e.period.is_finite() && e.period >= 0.0, "sample {i}: {e:?}");
                assert!((0.0..=1.0).contains(&e.confidence), "sample {i}: {e:?}");
            }
        }
        // After a reset, a clean note is tracked again.
        t.reset();
        let truth = karplus_strong_pitch(196.0, sr);
        let x = karplus_strong(196.0, 0.8, sr, 0.2, 1);
        t.process(&x);
        let f = t.frequency().expect("no note after reset");
        assert!(cents(f, truth).abs() <= 10.0, "{f} Hz after reset, want {truth}");
        // A new sample rate re-sizes and keeps tracking.
        t.set_sample_rate(96_000.0);
        let x = karplus_strong(196.0, 0.8, 96_000.0, 0.2, 1);
        t.process(&x);
        let f = t.frequency().expect("no note after a rate change");
        let truth = karplus_strong_pitch(196.0, 96_000.0);
        assert!(cents(f, truth).abs() <= 10.0, "{f} Hz at 96 kHz, want {truth}");
        // Nonsense rates fall back to a sane default.
        for sr in [0.0, -1.0, f32::NAN] {
            let t = PitchTracker::new(sr);
            assert!(t.analysis_rate() > 10_000.0, "rate {sr}");
        }
    }
}
