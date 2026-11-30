//! Key and scale: the diatonic intervals and the note namer.
//!
//! Pure logic with no audio; the harmony stage (`harmony`) reads it.
//!
//! - **The interval table.** The diatonic fifth of scale degree *i* is the
//!   scale note four steps above it. That is +7 semitones on six degrees and
//!   +6 on the one degree whose in-key fifth is diminished: the 7th of a
//!   major scale, the 2nd of a natural minor scale. Notes outside the scale
//!   get +7, the perfect fifth of the played note.
//! - **The 3rd, 4th and 7th (Phase 1b).** [`Interval`] names each harmony
//!   interval and [`interval_semitones`] looks it up: the scale note 2, 3, 4
//!   or 6 steps above the played note's degree. Notes outside the scale get
//!   a fixed interval: +4 for the 3rd, +5 for the 4th, +7 for the 5th and +10
//!   for the 7th. The 5th's lookup is [`fifth_semitones`], unchanged. Each
//!   interval drives one harmony voice.
//! - **The note namer** turns the tracker's frequency into a note number
//!   *m* = 69 + 12·log2(*f* / 440), so A4 = 440 Hz is the reference, and
//!   holds a name so vibrato and small bends never flip the interval:
//!   - the first estimate after an onset names the note at once;
//!   - a held name changes only once the pitch has sat on a new note more
//!     than 70 cents from it for 60 ms (hysteresis and latch), so a bend
//!     that passes through a note keeps the starting name, and one that
//!     lands and holds re-names after about 60 ms;
//!   - a legato change (hammer-on, pull-off, a quick slide) that the tracker
//!     confirms re-names at once: the pitch moved more than 70 cents within
//!     40 ms and then held steady for three hops;
//!   - until the first estimate after an onset, the interval is the
//!     provisional +7 (for the 3rd, 4th and 7th, their fixed +4, +5, +10).
//!
//! The tables and the namer's times are the approved rules, not tuning
//! knobs, and must not change without a reviewed decision.

use aura::prelude::*;

/// The perfect fifth, in semitones: the interval for notes outside the
/// scale, and the provisional interval before the note is named.
pub const PERFECT_FIFTH: i32 = 7;
/// The major third, in semitones: the 3rd's interval for notes outside the
/// scale, and its provisional interval before the note is named.
pub const MAJOR_THIRD: i32 = 4;
/// The perfect fourth, in semitones: the 4th's interval for notes outside
/// the scale, and its provisional interval before the note is named.
pub const PERFECT_FOURTH: i32 = 5;
/// The minor seventh, in semitones: the 7th's interval for notes outside the
/// scale, and its provisional interval before the note is named.
pub const MINOR_SEVENTH: i32 = 10;
/// A held name changes only when the pitch is more than this far from it,
/// in semitones (half a semitone plus a 20-cent margin).
pub const HYSTERESIS_SEMITONES: f32 = 0.70;
/// A new name takes effect once the pitch has held it this long.
pub const LATCH_SECONDS: f32 = 0.060;
/// A legato change moves the pitch more than the hysteresis within this
/// time (the tracker's own frame smears a hammer-on over about 20–30 ms).
const LEGATO_SECONDS: f32 = 0.040;
/// The pitch is steady when it moves less than this between hops, in
/// semitones (about 17 semitones per second at a 3 ms hop).
const STEADY_SEMITONES_PER_HOP: f32 = 0.05;
/// Steady hops in a row that confirm where a legato change landed.
const CONFIRM_HOPS: u32 = 3;
/// MIDI note number of A4, the reference.
const A4_NOTE: f32 = 69.0;
/// A4 in Hz.
const A4_HZ: f32 = 440.0;

/// Semitones above the key of each scale degree, major scale.
pub const MAJOR_STEPS: [u8; 7] = [0, 2, 4, 5, 7, 9, 11];
/// Semitones above the key of each scale degree, natural minor scale.
pub const NATURAL_MINOR_STEPS: [u8; 7] = [0, 2, 3, 5, 7, 8, 10];

/// The scales Sustainer offers, in the Scale parameter's (ID 54) choice order.
/// AURA saves a choice as its index, so later scales go at the end and the
/// existing entries never move.
#[derive(Debug, ParamEnum)]
pub enum Scale {
    Major,
    #[name = "Natural Minor"]
    NaturalMinor,
}

/// The key, in the Key parameter's (ID 53) choice order: each entry's index
/// is the key note's pitch class, counting semitones from C. AURA saves a
/// choice as its index, so the order never changes.
#[derive(Debug, ParamEnum)]
pub enum Key {
    C,
    #[name = "C♯/D♭"]
    CSharp,
    D,
    #[name = "E♭"]
    EFlat,
    E,
    F,
    #[name = "F♯/G♭"]
    FSharp,
    G,
    #[name = "A♭"]
    AFlat,
    A,
    #[name = "B♭"]
    BFlat,
    B,
}

impl Key {
    /// The key note's pitch class (C = 0 … B = 11).
    #[must_use]
    pub fn pitch_class(self) -> u8 {
        #[allow(clippy::cast_possible_truncation)]
        let pc = self.to_index() as u8;
        pc
    }
}

impl Scale {
    /// Every scale, in choice order.
    pub const ALL: [Scale; 2] = [Scale::Major, Scale::NaturalMinor];

    /// Semitones above the key of each of the seven degrees.
    #[must_use]
    pub const fn steps(self) -> [u8; 7] {
        match self {
            Scale::Major => MAJOR_STEPS,
            Scale::NaturalMinor => NATURAL_MINOR_STEPS,
        }
    }
}

/// The scale degree (0 = the key note) of `pitch_class` in `key` and
/// `scale`, or `None` when the note is outside the scale. Pitch classes and
/// keys count semitones from C (C = 0, C♯ = 1, … B = 11).
#[must_use]
pub fn scale_degree(pitch_class: u8, key: u8, scale: Scale) -> Option<usize> {
    let above_key = (pitch_class % 12 + 12 - key % 12) % 12;
    scale.steps().iter().position(|&s| s == above_key)
}

/// The diatonic fifth of `pitch_class` in `key` and `scale`, in semitones:
/// +7, or +6 on the scale's one diminished degree, and +7 outside the scale.
#[must_use]
pub fn fifth_semitones(pitch_class: u8, key: u8, scale: Scale) -> i32 {
    let steps = scale.steps();
    match scale_degree(pitch_class, key, scale) {
        Some(degree) => {
            let up = degree + 4;
            let fifth = i32::from(steps[up % 7]) + if up >= 7 { 12 } else { 0 };
            fifth - i32::from(steps[degree])
        }
        None => PERFECT_FIFTH,
    }
}

/// A harmony interval above the played note, in the selected key and scale.
/// Each is one harmony voice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Interval {
    Third,
    Fourth,
    Fifth,
    Seventh,
}

impl Interval {
    /// Every interval, lowest first.
    pub const ALL: [Interval; 4] = [
        Interval::Third,
        Interval::Fourth,
        Interval::Fifth,
        Interval::Seventh,
    ];

    /// How many scale steps the interval is above the played note's degree.
    #[must_use]
    pub const fn scale_steps(self) -> usize {
        match self {
            Interval::Third => 2,
            Interval::Fourth => 3,
            Interval::Fifth => 4,
            Interval::Seventh => 6,
        }
    }

    /// The fixed interval, in semitones, for notes outside the scale, and
    /// the provisional interval before the note is named: +4, +5, +7, +10.
    #[must_use]
    pub const fn fixed_semitones(self) -> i32 {
        match self {
            Interval::Third => MAJOR_THIRD,
            Interval::Fourth => PERFECT_FOURTH,
            Interval::Fifth => PERFECT_FIFTH,
            Interval::Seventh => MINOR_SEVENTH,
        }
    }
}

/// The diatonic `interval` above `pitch_class` in `key` and `scale`, in
/// semitones: the scale note [`Interval::scale_steps`] steps above the
/// note's degree, or [`Interval::fixed_semitones`] outside the scale. The
/// 5th is [`fifth_semitones`], so its table and code path are unchanged.
#[must_use]
pub fn interval_semitones(interval: Interval, pitch_class: u8, key: u8, scale: Scale) -> i32 {
    if interval == Interval::Fifth {
        return fifth_semitones(pitch_class, key, scale);
    }
    let steps = scale.steps();
    match scale_degree(pitch_class, key, scale) {
        Some(degree) => {
            let up = degree + interval.scale_steps();
            let target = i32::from(steps[up % 7]) + if up >= 7 { 12 } else { 0 };
            target - i32::from(steps[degree])
        }
        None => interval.fixed_semitones(),
    }
}

/// The fractional note number of `frequency` (A4 = 440 Hz = 69), or `None`
/// for a frequency that is not finite and positive.
#[must_use]
pub fn note_number(frequency: f32) -> Option<f32> {
    if frequency.is_finite() && frequency > 0.0 {
        Some(A4_NOTE + 12.0 * (frequency / A4_HZ).log2())
    } else {
        None
    }
}

/// The pitch class (C = 0 … B = 11) of a note number.
#[must_use]
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
pub fn pitch_class(note: i32) -> u8 {
    note.rem_euclid(12) as u8
}

/// The nearest whole note number. `m` comes from [`note_number`], so it is
/// finite and well inside the `i32` range.
#[allow(clippy::cast_possible_truncation)]
fn nearest_note(m: f32) -> i32 {
    m.round() as i32
}

/// Hops in `seconds` at one hop per `hop_seconds`, at least 1.
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn hops_in(seconds: f32, hop_seconds: f32) -> u32 {
    let hop = if hop_seconds.is_finite() && hop_seconds > 0.0 {
        hop_seconds
    } else {
        0.003
    };
    ((seconds / hop).round() as u32).max(1)
}

/// Names the played note from the tracker's estimates, one call per tracker
/// hop, with hysteresis, a latch and legato detection. Holds no buffers, so
/// it never allocates.
pub struct NoteNamer {
    /// Hops a new name must be held (beyond the first) before it latches.
    latch_hops: u32,
    /// Longest stretch, in hops, from the last steady pitch to the end of the
    /// confirming steady run, for the move to count as legato.
    legato_hops: u32,
    /// The current name (a whole note number), or `None` until the first
    /// estimate after an onset.
    name: Option<i32>,
    /// The note the pitch is waiting to latch to, and for how many hops.
    candidate: Option<i32>,
    candidate_hops: u32,
    /// The previous estimate's note number.
    last: Option<f32>,
    /// Consecutive hops whose pitch moved less than the steady step.
    steady_hops: u32,
    /// The last steady pitch, and the hops since it was set.
    anchor: Option<f32>,
    since_anchor: u32,
}

impl NoteNamer {
    /// A namer for a tracker that reports once every `hop_seconds`.
    #[must_use]
    pub fn new(hop_seconds: f32) -> Self {
        Self {
            latch_hops: hops_in(LATCH_SECONDS, hop_seconds),
            legato_hops: hops_in(LEGATO_SECONDS, hop_seconds) + CONFIRM_HOPS,
            name: None,
            candidate: None,
            candidate_hops: 0,
            last: None,
            steady_hops: 0,
            anchor: None,
            since_anchor: 0,
        }
    }

    /// Forgets the note: no name, so the interval is the provisional +7.
    pub fn reset(&mut self) {
        self.name = None;
        self.candidate = None;
        self.candidate_hops = 0;
        self.last = None;
        self.steady_hops = 0;
        self.anchor = None;
        self.since_anchor = 0;
    }

    /// Feeds one tracker hop and returns the current name.
    ///
    /// `frequency` is the tracked frequency in Hz when the tracker has a
    /// note, and `None` when it does not; a hop with no note keeps the name.
    /// `onset` marks a new pick: the name is cleared and the next estimate
    /// names the note at once.
    pub fn update(&mut self, frequency: Option<f32>, onset: bool) -> Option<i32> {
        if onset {
            self.reset();
        }
        let Some(m) = frequency.and_then(note_number) else {
            return self.name;
        };
        let nearest = nearest_note(m);

        self.steady_hops = match self.last {
            Some(previous) if (m - previous).abs() < STEADY_SEMITONES_PER_HOP => {
                self.steady_hops.saturating_add(1)
            }
            _ => 0,
        };
        self.last = Some(m);
        self.since_anchor = self.since_anchor.saturating_add(1);

        // The first estimate after an onset names the note at once.
        let Some(mut name) = self.name else {
            self.name = Some(nearest);
            self.candidate = None;
            return self.name;
        };

        // Legato: the pitch left its last steady value, moved past the
        // hysteresis within the legato time, and has held steady since.
        if self.steady_hops >= CONFIRM_HOPS {
            if let Some(anchor) = self.anchor {
                #[allow(clippy::cast_precision_loss)]
                let away_from_name = (m - name as f32).abs() > HYSTERESIS_SEMITONES;
                if (m - anchor).abs() > HYSTERESIS_SEMITONES
                    && away_from_name
                    && self.since_anchor <= self.legato_hops
                {
                    name = nearest;
                    self.candidate = None;
                }
            }
            self.anchor = Some(m);
            self.since_anchor = 0;
        }

        // Hysteresis and latch: a new note held for the latch time.
        #[allow(clippy::cast_precision_loss)]
        let distance = (m - name as f32).abs();
        if distance > HYSTERESIS_SEMITONES {
            if self.candidate == Some(nearest) {
                self.candidate_hops = self.candidate_hops.saturating_add(1);
            } else {
                self.candidate = Some(nearest);
                self.candidate_hops = 1;
            }
            if self.candidate_hops > self.latch_hops {
                name = nearest;
                self.candidate = None;
            }
        } else {
            self.candidate = None;
        }

        self.name = Some(name);
        self.name
    }

    /// The current name (a whole note number), or `None` before the first
    /// estimate after an onset.
    #[must_use]
    pub fn name(&self) -> Option<i32> {
        self.name
    }

    /// The interval for the harmony: the diatonic fifth of the named note in
    /// `key` and `scale`, or the provisional +7 while there is no name. The
    /// voices use [`NoteNamer::interval_semitones`]; this is the single-voice
    /// form the tests and the PR A reference keep.
    #[cfg_attr(not(test), allow(dead_code))]
    #[must_use]
    pub fn fifth_semitones(&self, key: u8, scale: Scale) -> i32 {
        self.name
            .map_or(PERFECT_FIFTH, |n| fifth_semitones(pitch_class(n), key, scale))
    }

    /// The semitones of `interval` above the named note in `key` and
    /// `scale`, or the interval's provisional fixed value (+4, +5, +7, +10)
    /// while there is no name.
    #[must_use]
    pub fn interval_semitones(&self, interval: Interval, key: u8, scale: Scale) -> i32 {
        self.name.map_or(interval.fixed_semitones(), |n| {
            interval_semitones(interval, pitch_class(n), key, scale)
        })
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dsp::pitch_tracker::PitchTracker;
    use crate::test_support::sine_with_pitch;

    /// The interval table: semitones to the diatonic fifth of each degree.
    const MAJOR_FIFTHS: [i32; 7] = [7, 7, 7, 7, 7, 7, 6];
    const NATURAL_MINOR_FIFTHS: [i32; 7] = [7, 6, 7, 7, 7, 7, 7];

    // Pitch classes.
    const C: u8 = 0;
    const D: u8 = 2;
    const E_FLAT: u8 = 3;
    const E: u8 = 4;
    const F: u8 = 5;
    const G: u8 = 7;
    const G_SHARP: u8 = 8;
    const A: u8 = 9;
    const B: u8 = 11;

    /// A tracker hop of 3 ms, as the tracker reports at every host rate.
    const HOP: f32 = 0.003;

    fn hz(note: f32) -> f32 {
        A4_HZ * 2.0f32.powf((note - A4_NOTE) / 12.0)
    }

    fn in_scale(pitch_class: u8, key: u8, scale: Scale) -> bool {
        scale_degree(pitch_class, key, scale).is_some()
    }

    #[test]
    fn diatonic_table_major_and_minor() {
        for key in 0..12u8 {
            for (scale, table) in [
                (Scale::Major, MAJOR_FIFTHS),
                (Scale::NaturalMinor, NATURAL_MINOR_FIFTHS),
            ] {
                let steps = scale.steps();
                for degree in 0..7 {
                    let pc = (key + steps[degree]) % 12;
                    let semis = fifth_semitones(pc, key, scale);
                    assert_eq!(
                        semis, table[degree],
                        "key {key} {scale:?} degree {}: got {semis}",
                        degree + 1
                    );
                    // The fifth is the scale note four degrees up.
                    #[allow(clippy::cast_sign_loss)]
                    let target = (pc + semis as u8) % 12;
                    assert_eq!(
                        scale_degree(target, key, scale),
                        Some((degree + 4) % 7),
                        "key {key} {scale:?} degree {}: the fifth leaves the scale",
                        degree + 1
                    );
                }
            }
        }
        // Worked examples.
        for (pc, semis) in [(C, 7), (D, 7), (E, 7), (F, 7), (G, 7), (A, 7), (B, 6)] {
            assert_eq!(fifth_semitones(pc, C, Scale::Major), semis, "C major, pc {pc}");
            assert_eq!(fifth_semitones(pc, A, Scale::NaturalMinor), semis, "A minor, pc {pc}");
        }
    }

    #[test]
    fn one_plus_six_per_scale() {
        for key in 0..12u8 {
            for scale in Scale::ALL {
                let sixes: Vec<u8> = (0..12u8)
                    .filter(|&pc| fifth_semitones(pc, key, scale) == 6)
                    .collect();
                assert_eq!(sixes.len(), 1, "key {key} {scale:?}: +6 on {sixes:?}");
                assert!(
                    in_scale(sixes[0], key, scale),
                    "key {key} {scale:?}: +6 outside the scale"
                );
                for pc in 0..12u8 {
                    let semis = fifth_semitones(pc, key, scale);
                    assert!(semis == 6 || semis == 7, "key {key} {scale:?} pc {pc}: {semis}");
                }
            }
        }
        // The +6 degree is the 7th in major and the 2nd in natural minor.
        assert_eq!(scale_degree(B, C, Scale::Major), Some(6));
        assert_eq!(scale_degree(B, A, Scale::NaturalMinor), Some(1));
        assert_eq!(fifth_semitones(D, C, Scale::NaturalMinor), 6, "C minor's +6 is D");
    }

    #[test]
    fn relative_keys_match() {
        for major in 0..12u8 {
            let minor = (major + 9) % 12;
            for pc in 0..12u8 {
                assert_eq!(
                    fifth_semitones(pc, major, Scale::Major),
                    fifth_semitones(pc, minor, Scale::NaturalMinor),
                    "major key {major} and its relative minor {minor} differ at pc {pc}"
                );
                assert_eq!(
                    in_scale(pc, major, Scale::Major),
                    in_scale(pc, minor, Scale::NaturalMinor),
                    "major key {major} and minor key {minor} have different notes"
                );
            }
        }
        // C major = A minor, G major = E minor.
        for pc in 0..12u8 {
            let c_major = fifth_semitones(pc, C, Scale::Major);
            assert_eq!(c_major, fifth_semitones(pc, A, Scale::NaturalMinor), "pc {pc}");
            let g_major = fifth_semitones(pc, G, Scale::Major);
            assert_eq!(g_major, fifth_semitones(pc, E, Scale::NaturalMinor), "pc {pc}");
        }
        // In G major the B gets a perfect fifth (F♯) and the F♯ gets +6.
        assert_eq!(fifth_semitones(B, G, Scale::Major), 7);
        assert_eq!(fifth_semitones(6, G, Scale::Major), 6);
    }

    #[test]
    fn out_of_scale_is_plus_seven() {
        for key in 0..12u8 {
            for scale in Scale::ALL {
                let outside: Vec<u8> = (0..12u8).filter(|&pc| !in_scale(pc, key, scale)).collect();
                assert_eq!(outside.len(), 5, "key {key} {scale:?}");
                for pc in outside {
                    let semis = fifth_semitones(pc, key, scale);
                    assert_eq!(semis, PERFECT_FIFTH, "key {key} {scale:?} pc {pc}");
                }
            }
        }
        // A blue note E♭ in C major gets B♭; the G♯ of an E chord in A minor
        // gets D♯.
        assert_eq!(fifth_semitones(E_FLAT, C, Scale::Major), 7);
        assert_eq!(fifth_semitones(G_SHARP, A, Scale::NaturalMinor), 7);
        // Out-of-range inputs wrap rather than panic.
        assert_eq!(fifth_semitones(B + 12, C + 12, Scale::Major), 6);
    }

    #[test]
    fn provisional_plus_seven_and_onset_renames_at_once() {
        let mut n = NoteNamer::new(HOP);
        assert_eq!(n.name(), None);
        assert_eq!(n.fifth_semitones(C, Scale::Major), PERFECT_FIFTH);
        // No estimate yet: still provisional.
        assert_eq!(n.update(None, true), None);
        assert_eq!(n.fifth_semitones(C, Scale::Major), PERFECT_FIFTH);
        // The first estimate names B3 (59) at once: +6 in C major.
        assert_eq!(n.update(Some(hz(59.1)), false), Some(59));
        assert_eq!(n.fifth_semitones(C, Scale::Major), 6);
        // Hops without a note keep the name.
        assert_eq!(n.update(None, false), Some(59));
        // A new pick far away re-names at once.
        assert_eq!(n.update(Some(hz(64.0)), true), Some(64));
        assert_eq!(n.fifth_semitones(C, Scale::Major), 7);
        // An onset with no estimate goes back to the provisional +7.
        assert_eq!(n.update(None, true), None);
        assert_eq!(n.fifth_semitones(C, Scale::Major), PERFECT_FIFTH);
        // Nonsense frequencies are ignored.
        for f in [0.0, -440.0, f32::NAN, f32::INFINITY] {
            assert_eq!(n.update(Some(f), false), None, "frequency {f}");
        }
    }

    #[test]
    fn concert_pitch_reference() {
        let m = note_number(440.0).unwrap();
        assert!((m - 69.0).abs() < 1e-4, "A4 = 440 Hz is note {m}");
        assert_eq!(pitch_class(69), A);
        assert!((note_number(261.6256).unwrap() - 60.0).abs() < 1e-3, "C4");
        assert!((note_number(82.4069).unwrap() - 40.0).abs() < 1e-3, "E2");
        assert_eq!(note_number(0.0), None);
        assert_eq!(pitch_class(-1), B);

        // ±30 cents still names A, through the namer.
        for cents in [-30.0, -15.0, 0.0, 15.0, 30.0] {
            let mut n = NoteNamer::new(HOP);
            let f = 440.0 * 2.0f32.powf(cents / 1200.0);
            let name = n.update(Some(f), true).unwrap();
            assert_eq!(pitch_class(name), A, "{cents} cents named pc {}", pitch_class(name));
        }

        // And through the tracker: A4 ±30 cents at 44.1 and 48 kHz.
        for sr in [44_100.0, 48_000.0] {
            for cents in [-30.0, 0.0, 30.0] {
                let f = 440.0 * 2.0f32.powf(cents / 1200.0);
                let x = sine_with_pitch(sr, 0.3, 0.5, |_| f);
                let names = track_names(&x, sr);
                assert!(!names.is_empty(), "sr={sr} {cents} cents: never named");
                for (t, name) in names {
                    assert_eq!(name, 69, "sr={sr} {cents} cents: named {name} at {t} s");
                }
            }
        }
    }

    /// Runs the tracker and namer over `x` (one onset, at the start) and
    /// returns every name change as `(time, name)`.
    fn track_names(x: &[f32], sample_rate: f32) -> Vec<(f32, i32)> {
        let mut tracker = PitchTracker::new(sample_rate);
        let mut namer = NoteNamer::new(tracker.hop_seconds());
        let mut changes = Vec::new();
        let mut onset = true;
        let mut last = None;
        for (i, &v) in x.iter().enumerate() {
            #[allow(clippy::cast_precision_loss)]
            let t = (i + 1) as f32 / sample_rate;
            if tracker.process_sample(v) {
                let name = namer.update(tracker.frequency(), onset);
                onset = false;
                if name != last {
                    if let Some(n) = name {
                        changes.push((t, n));
                    }
                    last = name;
                }
            }
        }
        changes
    }

    /// Feeds the namer one note number per hop and returns the names.
    fn name_sequence(notes: &[f32]) -> Vec<Option<i32>> {
        let mut n = NoteNamer::new(HOP);
        notes
            .iter()
            .enumerate()
            .map(|(i, &m)| n.update(Some(hz(m)), i == 0))
            .collect()
    }

    #[test]
    fn vibrato_keeps_the_name() {
        // Pure sequences: ±30 cents around G3 at 4–8 Hz, any phase.
        for rate in [4.0, 5.5, 7.0, 8.0] {
            for phase in [0.0, 1.0, 2.0] {
                #[allow(clippy::cast_precision_loss)]
                let notes: Vec<f32> = (0..400)
                    .map(|i| {
                        let t = i as f32 * HOP;
                        55.0 + 0.30 * (std::f32::consts::TAU * rate * t + phase).sin()
                    })
                    .collect();
                let names = name_sequence(&notes);
                assert!(
                    names.iter().all(|&n| n == Some(55)),
                    "rate {rate} phase {phase}: vibrato re-named the note"
                );
            }
        }
        // Through the tracker, on notes across the neck.
        for sr in [44_100.0, 48_000.0] {
            for (f0, note) in [(82.41, 40), (196.0, 55), (440.0, 69), (1318.51, 88)] {
                for rate in [5.0, 7.0] {
                    let x = sine_with_pitch(sr, 1.0, 0.5, |t| {
                        f0 * 2.0f32.powf(0.30 / 12.0 * (std::f32::consts::TAU * rate * t).sin())
                    });
                    let names = track_names(&x, sr);
                    assert_eq!(
                        names.iter().map(|&(_, n)| n).collect::<Vec<_>>(),
                        vec![note],
                        "sr={sr} f0={f0} rate={rate}: names {names:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn bend_through_keeps_interval_bend_and_hold_switches() {
        // Pure sequences: exact latch timing. A held A2 (45), then the pitch
        // moves to B2 (47).
        // An abrupt step is legato (see `legato_change_renames_quickly`); to
        // test the latch alone, ramp in slowly enough to stay steady
        // (0.045 semitone per hop).
        let mut ramp = vec![45.0; 50];
        #[allow(clippy::cast_precision_loss)]
        ramp.extend((1..=50).map(|i| (45.0 + 0.045 * i as f32).min(47.0)));
        ramp.extend(std::iter::repeat_n(47.0, 100));
        let names = name_sequence(&ramp);
        // The first hop that rounds to 47 beyond the hysteresis.
        let first = ramp.iter().position(|&m| m.round() == 47.0 && (m - 45.0) > 0.70).unwrap();
        let switch = names.iter().position(|&n| n == Some(47)).unwrap();
        assert!(names.iter().all(|&n| n != Some(46)), "the passing note was named");
        #[allow(clippy::cast_precision_loss)]
        let held = (switch - first) as f32 * HOP;
        assert!(
            (held - LATCH_SECONDS).abs() < 1.5 * HOP,
            "re-named after {held} s on the new note, not about {LATCH_SECONDS} s"
        );
        // A bend up a whole step and straight back keeps the name.
        let mut through = vec![45.0; 50];
        #[allow(clippy::cast_precision_loss)]
        through.extend((1..=15).map(|i| 45.0 + 2.0 * i as f32 / 15.0));
        #[allow(clippy::cast_precision_loss)]
        through.extend((1..=15).map(|i| 47.0 - 2.0 * i as f32 / 15.0));
        through.extend(std::iter::repeat_n(45.0, 50));
        assert!(
            name_sequence(&through).iter().all(|&n| n == Some(45)),
            "a bend through B2 and back re-named the note"
        );

        // Through the tracker: A2 → B2 over 100 ms and back over 100 ms
        // keeps A2 (+7 in C major); A2 → B2 over 100 ms and held switches to
        // B2 (+6 in C major) about 60 ms after the pitch reaches it.
        let a2 = 110.0f32;
        let b2 = a2 * 2.0f32.powf(2.0 / 12.0);
        let glide = |t: f32, start: f32, length: f32| ((t - start) / length).clamp(0.0, 1.0);
        for sr in [44_100.0, 48_000.0, 96_000.0] {
            let x = sine_with_pitch(sr, 0.7, 0.5, |t| {
                a2 * (b2 / a2).powf(glide(t, 0.2, 0.1) - glide(t, 0.3, 0.1))
            });
            let names = track_names(&x, sr);
            let named: Vec<i32> = names.iter().map(|&(_, n)| n).collect();
            assert_eq!(named, vec![45], "sr={sr}: bend through: {names:?}");

            let x = sine_with_pitch(sr, 0.7, 0.5, |t| a2 * (b2 / a2).powf(glide(t, 0.2, 0.1)));
            let mut tracker = PitchTracker::new(sr);
            let mut namer = NoteNamer::new(tracker.hop_seconds());
            let mut reached = None;
            let mut switched = None;
            let mut seen = Vec::new();
            let mut onset = true;
            for (i, &v) in x.iter().enumerate() {
                if !tracker.process_sample(v) {
                    continue;
                }
                #[allow(clippy::cast_precision_loss)]
                let t = (i + 1) as f32 / sr;
                let f = tracker.frequency();
                let name = namer.update(f, onset);
                onset = false;
                if let Some(m) = f.and_then(note_number) {
                    if reached.is_none() && m.round() == 47.0 && m - 45.0 > HYSTERESIS_SEMITONES {
                        reached = Some(t);
                    }
                }
                if switched.is_none() && name == Some(47) {
                    switched = Some(t);
                }
                if let Some(n) = name {
                    if seen.last() != Some(&n) {
                        seen.push(n);
                    }
                }
            }
            assert_eq!(seen, vec![45, 47], "sr={sr}: bend and hold named {seen:?}");
            let held = switched.unwrap() - reached.unwrap();
            assert!(
                (0.055..=0.070).contains(&held),
                "sr={sr}: bend and hold re-named {held} s after reaching B2"
            );
            assert_eq!(namer.fifth_semitones(C, Scale::Major), 6, "sr={sr}: B2 in C major");
        }
    }

    #[test]
    fn legato_change_renames_quickly() {
        // Pure sequence: an abrupt step re-names as soon as it holds steady.
        let mut notes = vec![45.0; 50];
        notes.extend(std::iter::repeat_n(47.0, 30));
        let names = name_sequence(&notes);
        let switch = names.iter().position(|&n| n == Some(47)).unwrap();
        assert!(switch - 50 <= 4, "a legato step re-named {} hops late", switch - 50);

        // Through the tracker: a hammer-on A2 → B2 at 200 ms re-names well
        // before the 60 ms latch.
        for sr in [44_100.0, 48_000.0] {
            let x = sine_with_pitch(sr, 0.5, 0.5, |t| if t < 0.2 { 110.0 } else { 123.47 });
            let names = track_names(&x, sr);
            let named: Vec<i32> = names.iter().map(|&(_, n)| n).collect();
            assert_eq!(named, vec![45, 47], "sr={sr}: {names:?}");
            let after = names[1].0 - 0.2;
            assert!(after < 0.045, "sr={sr}: the hammer-on re-named {after} s late");
        }
    }

    // -----------------------------------------------------------------------
    // The 3rd, 4th and 7th
    // -----------------------------------------------------------------------

    /// The interval tables: semitones to the 3rd, 4th and 7th of each degree.
    const MAJOR_THIRDS: [i32; 7] = [4, 3, 3, 4, 4, 3, 3];
    const NATURAL_MINOR_THIRDS: [i32; 7] = [3, 3, 4, 3, 3, 4, 4];
    const MAJOR_FOURTHS: [i32; 7] = [5, 5, 5, 6, 5, 5, 5];
    const NATURAL_MINOR_FOURTHS: [i32; 7] = [5, 5, 5, 5, 5, 6, 5];
    const MAJOR_SEVENTHS: [i32; 7] = [11, 10, 10, 11, 10, 10, 10];
    const NATURAL_MINOR_SEVENTHS: [i32; 7] = [10, 10, 11, 10, 10, 11, 10];

    /// Each interval with its scale steps up and its out-of-scale semitones,
    /// written out here rather than read from [`Interval`].
    const INTERVALS: [(Interval, usize, i32); 4] = [
        (Interval::Third, 2, 4),
        (Interval::Fourth, 3, 5),
        (Interval::Fifth, 4, 7),
        (Interval::Seventh, 6, 10),
    ];

    /// The semitones from `pc` up to the scale note `count` scale notes above
    /// it, found by walking up a semitone at a time and counting the notes of
    /// the scale, without the degree arithmetic `interval_semitones` uses.
    fn walk_up(pc: u8, key: u8, scale: Scale, count: usize) -> i32 {
        let mut found = 0;
        for semis in 1..=24u8 {
            if in_scale((pc + semis) % 12, key, scale) {
                found += 1;
                if found == count {
                    return i32::from(semis);
                }
            }
        }
        panic!("no scale note {count} steps above pc {pc} in key {key} {scale:?}");
    }

    #[test]
    fn every_interval_is_the_scale_note_steps_up() {
        for key in 0..12u8 {
            for scale in Scale::ALL {
                for pc in 0..12u8 {
                    for (interval, count, fixed) in INTERVALS {
                        let semis = interval_semitones(interval, pc, key, scale);
                        let expected = if in_scale(pc, key, scale) {
                            walk_up(pc, key, scale, count)
                        } else {
                            fixed
                        };
                        assert_eq!(
                            semis, expected,
                            "key {key} {scale:?} pc {pc} {interval:?}: got {semis}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn interval_tables_major_and_minor() {
        for key in 0..12u8 {
            for (scale, thirds, fourths, sevenths) in [
                (Scale::Major, MAJOR_THIRDS, MAJOR_FOURTHS, MAJOR_SEVENTHS),
                (
                    Scale::NaturalMinor,
                    NATURAL_MINOR_THIRDS,
                    NATURAL_MINOR_FOURTHS,
                    NATURAL_MINOR_SEVENTHS,
                ),
            ] {
                let steps = scale.steps();
                for degree in 0..7 {
                    let pc = (key + steps[degree]) % 12;
                    for (interval, table) in [
                        (Interval::Third, thirds),
                        (Interval::Fourth, fourths),
                        (Interval::Seventh, sevenths),
                    ] {
                        assert_eq!(
                            interval_semitones(interval, pc, key, scale),
                            table[degree],
                            "key {key} {scale:?} degree {} {interval:?}",
                            degree + 1
                        );
                    }
                }
            }
        }
        // Worked examples, in C major and in A minor.
        for (key, scale) in [(C, Scale::Major), (A, Scale::NaturalMinor)] {
            assert_eq!(interval_semitones(Interval::Third, C, key, scale), 4, "C→E");
            assert_eq!(interval_semitones(Interval::Third, D, key, scale), 3, "D→F");
            assert_eq!(interval_semitones(Interval::Fourth, F, key, scale), 6, "F→B");
            assert_eq!(interval_semitones(Interval::Seventh, C, key, scale), 11, "C→B");
            assert_eq!(interval_semitones(Interval::Seventh, G, key, scale), 10, "G→F");
        }
        // Relative keys give the same intervals.
        for major in 0..12u8 {
            let minor = (major + 9) % 12;
            for pc in 0..12u8 {
                for interval in Interval::ALL {
                    assert_eq!(
                        interval_semitones(interval, pc, major, Scale::Major),
                        interval_semitones(interval, pc, minor, Scale::NaturalMinor),
                        "major key {major}, minor key {minor}, pc {pc} {interval:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn every_in_scale_interval_lands_in_the_scale() {
        for key in 0..12u8 {
            for scale in Scale::ALL {
                for pc in (0..12u8).filter(|&pc| in_scale(pc, key, scale)) {
                    let degree = scale_degree(pc, key, scale).unwrap();
                    for (interval, count, _) in INTERVALS {
                        let semis = interval_semitones(interval, pc, key, scale);
                        assert!(
                            (1..12).contains(&semis),
                            "key {key} {scale:?} pc {pc} {interval:?}: {semis}"
                        );
                        #[allow(clippy::cast_sign_loss)]
                        let target = (pc + semis as u8) % 12;
                        assert_eq!(
                            scale_degree(target, key, scale),
                            Some((degree + count) % 7),
                            "key {key} {scale:?} pc {pc} {interval:?}: lands on pc {target}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn one_plus_six_fourth_per_scale() {
        for key in 0..12u8 {
            for scale in Scale::ALL {
                let sixes: Vec<u8> = (0..12u8)
                    .filter(|&pc| interval_semitones(Interval::Fourth, pc, key, scale) == 6)
                    .collect();
                assert_eq!(sixes.len(), 1, "key {key} {scale:?}: +6 on {sixes:?}");
                // The 4th degree of a major scale, the 6th of a natural minor.
                let degree = match scale {
                    Scale::Major => 3,
                    Scale::NaturalMinor => 5,
                };
                assert_eq!(
                    scale_degree(sixes[0], key, scale),
                    Some(degree),
                    "key {key} {scale:?}: +6 on pc {}",
                    sixes[0]
                );
                for pc in (0..12u8).filter(|&pc| pc != sixes[0]) {
                    let semis = interval_semitones(Interval::Fourth, pc, key, scale);
                    assert_eq!(semis, 5, "key {key} {scale:?} pc {pc}");
                }
            }
        }
    }

    #[test]
    fn out_of_scale_gets_the_fixed_interval() {
        assert_eq!(MAJOR_THIRD, 4);
        assert_eq!(PERFECT_FOURTH, 5);
        assert_eq!(PERFECT_FIFTH, 7);
        assert_eq!(MINOR_SEVENTH, 10);
        for (interval, count, fixed) in INTERVALS {
            assert_eq!(interval.scale_steps(), count, "{interval:?}");
            assert_eq!(interval.fixed_semitones(), fixed, "{interval:?}");
        }
        for key in 0..12u8 {
            for scale in Scale::ALL {
                let outside: Vec<u8> = (0..12u8).filter(|&pc| !in_scale(pc, key, scale)).collect();
                assert_eq!(outside.len(), 5, "key {key} {scale:?}");
                for pc in outside {
                    for (interval, _, fixed) in INTERVALS {
                        let semis = interval_semitones(interval, pc, key, scale);
                        assert_eq!(semis, fixed, "key {key} {scale:?} pc {pc} {interval:?}");
                    }
                }
            }
        }
        // A blue note E♭ in C major: +4 (G), +5 (A♭), +7 (B♭), +10 (D♭).
        for (interval, _, fixed) in INTERVALS {
            assert_eq!(interval_semitones(interval, E_FLAT, C, Scale::Major), fixed);
        }
        // Out-of-range inputs wrap rather than panic: B in C major.
        assert_eq!(interval_semitones(Interval::Third, B + 12, C + 12, Scale::Major), 3);
        assert_eq!(interval_semitones(Interval::Fourth, F + 24, C, Scale::Major), 6);
    }

    #[test]
    fn fifth_interval_is_the_fifth_table() {
        for key in 0..12u8 {
            for scale in Scale::ALL {
                for pc in 0..12u8 {
                    assert_eq!(
                        interval_semitones(Interval::Fifth, pc, key, scale),
                        fifth_semitones(pc, key, scale),
                        "key {key} {scale:?} pc {pc}"
                    );
                }
            }
        }
    }

    #[test]
    fn namer_answers_for_every_interval() {
        let mut n = NoteNamer::new(HOP);
        // No name yet: each interval is its provisional fixed value.
        for (interval, _, fixed) in INTERVALS {
            assert_eq!(n.interval_semitones(interval, C, Scale::Major), fixed, "{interval:?}");
        }
        // B3 (59) in C major: D (+3), E (+5), F (+6), A (+10).
        assert_eq!(n.update(Some(hz(59.0)), true), Some(59));
        for (interval, semis) in [
            (Interval::Third, 3),
            (Interval::Fourth, 5),
            (Interval::Fifth, 6),
            (Interval::Seventh, 10),
        ] {
            assert_eq!(n.interval_semitones(interval, C, Scale::Major), semis, "{interval:?}");
        }
        assert_eq!(
            n.interval_semitones(Interval::Fifth, C, Scale::Major),
            n.fifth_semitones(C, Scale::Major)
        );
        // F3 (53) in C major: A (+4), B (+6), C (+7), E (+11).
        assert_eq!(n.update(Some(hz(53.0)), true), Some(53));
        for (interval, semis) in [
            (Interval::Third, 4),
            (Interval::Fourth, 6),
            (Interval::Fifth, 7),
            (Interval::Seventh, 11),
        ] {
            assert_eq!(n.interval_semitones(interval, C, Scale::Major), semis, "{interval:?}");
        }
        // An onset with no estimate goes back to the provisional values.
        assert_eq!(n.update(None, true), None);
        for (interval, _, fixed) in INTERVALS {
            assert_eq!(n.interval_semitones(interval, C, Scale::Major), fixed, "{interval:?}");
        }
    }
}
