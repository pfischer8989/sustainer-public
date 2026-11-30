//! Test-only support: a deterministic signal kit, a multi-block render
//! helper and a counting allocator.
//!
//! Compiled only under `cfg(test)`; nothing here reaches the plugin binary.
//! The signals are generated in code (no fixture files) and seeded, so every
//! run sees the same input. Tests assert properties of the output, not exact
//! samples.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::f32::consts::TAU;

use aura::prelude::*;

// ---------------------------------------------------------------------------
// Signal kit
// ---------------------------------------------------------------------------

/// Small seeded PRNG (xorshift32), so signals never touch a global
/// generator and stay identical from run to run.
pub(crate) struct Rng(u32);

impl Rng {
    pub(crate) fn new(seed: u32) -> Self {
        Self(seed.max(1))
    }

    pub(crate) fn next_u32(&mut self) -> u32 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        self.0 = x;
        x
    }

    /// Uniform in `[-1, 1)`.
    pub(crate) fn bipolar(&mut self) -> f32 {
        (self.next_u32() >> 8) as f32 / (1u32 << 23) as f32 - 1.0
    }

    /// Uniform in `[0, 1)`.
    pub(crate) fn unit(&mut self) -> f32 {
        (self.next_u32() >> 8) as f32 / (1u32 << 24) as f32
    }
}

fn frames_for(sample_rate: f32, seconds: f32) -> usize {
    (sample_rate * seconds).round() as usize
}

/// A steady sine tone.
pub(crate) fn sine(freq: f32, amp: f32, sample_rate: f32, seconds: f32) -> Vec<f32> {
    (0..frames_for(sample_rate, seconds))
        .map(|i| amp * (TAU * freq * i as f32 / sample_rate).sin())
        .collect()
}

/// Silence, then a sine burst from `start` lasting `length` seconds, then silence.
pub(crate) fn burst(
    freq: f32,
    amp: f32,
    sample_rate: f32,
    seconds: f32,
    start: f32,
    length: f32,
) -> Vec<f32> {
    let on = frames_for(sample_rate, start);
    let off = frames_for(sample_rate, start + length);
    (0..frames_for(sample_rate, seconds))
        .map(|i| {
            if i >= on && i < off {
                amp * (TAU * freq * (i - on) as f32 / sample_rate).sin()
            } else {
                0.0
            }
        })
        .collect()
}

/// A harmonic tone (1/k partial amplitudes) whose level falls by 60 dB
/// over `t60` seconds: a known decay time.
pub(crate) fn decaying_harmonic(
    f0: f32,
    amp: f32,
    harmonics: usize,
    t60: f32,
    sample_rate: f32,
    seconds: f32,
) -> Vec<f32> {
    let norm: f32 = (1..=harmonics).map(|k| 1.0 / k as f32).sum();
    // 60 dB = a factor of 1000.
    let decay_per_second = 1000.0f32.ln() / t60;
    (0..frames_for(sample_rate, seconds))
        .map(|i| {
            let t = i as f32 / sample_rate;
            let partials: f32 = (1..=harmonics)
                .filter(|&k| k as f32 * f0 < sample_rate * 0.45)
                .map(|k| (TAU * f0 * k as f32 * t).sin() / k as f32)
                .sum();
            amp * (-decay_per_second * t).exp() * partials / norm
        })
        .collect()
}

/// A seeded Karplus-Strong pluck: a noise burst in a delay line of one
/// period, averaged on every pass so it decays like a string.
pub(crate) fn karplus_strong(
    freq: f32,
    amp: f32,
    sample_rate: f32,
    seconds: f32,
    seed: u32,
) -> Vec<f32> {
    let period = ((sample_rate / freq).round() as usize).max(2);
    let mut rng = Rng::new(seed);
    let mut line: Vec<f32> = (0..period).map(|_| rng.bipolar()).collect();
    let mut idx = 0;
    let mut out = Vec::with_capacity(frames_for(sample_rate, seconds));
    for _ in 0..frames_for(sample_rate, seconds) {
        let next = (idx + 1) % period;
        let y = line[idx];
        line[idx] = 0.996 * 0.5 * (line[idx] + line[next]);
        out.push(amp * y);
        idx = next;
    }
    out
}

/// The pitch [`karplus_strong`] actually plays. Its loop is one period
/// rounded to a whole sample, and the two-tap average feeds back the mean of
/// the samples one period and one period less a sample ago, so the loop
/// delay is the rounded period less half a sample.
pub(crate) fn karplus_strong_pitch(freq: f32, sample_rate: f32) -> f32 {
    let period = ((sample_rate / freq).round() as usize).max(2);
    #[allow(clippy::cast_precision_loss)]
    let delay = period as f32 - 0.5;
    sample_rate / delay
}

/// A seeded plucked stiff string: partials at `k·f0·√(1 + B·k²)` (`B` is the
/// inharmonicity) with 1/k amplitudes and random phases. The fundamental
/// falls 60 dB in 4 s and each upper partial decays faster, as on a real
/// string, so the waveform's crest changes as the note rings.
pub(crate) fn stiff_string_pluck(
    f0: f32,
    amp: f32,
    inharmonicity: f32,
    sample_rate: f32,
    seconds: f32,
    seed: u32,
) -> Vec<f32> {
    const PARTIALS: usize = 12;
    const FUNDAMENTAL_T60: f32 = 4.0;
    let mut rng = Rng::new(seed);
    let partials: Vec<(f32, f32, f32, f32)> = (1..=PARTIALS)
        .map(|k| {
            let k = k as f32;
            let freq = k * f0 * (1.0 + inharmonicity * k * k).sqrt();
            let t60 = FUNDAMENTAL_T60 / (1.0 + 0.6 * (k - 1.0));
            // 60 dB = a factor of 1000.
            let decay = 1000.0f32.ln() / t60;
            (freq, 1.0 / k, decay, TAU * rng.unit())
        })
        .filter(|&(freq, ..)| freq < sample_rate * 0.45)
        .collect();
    let norm: f32 = partials.iter().map(|p| p.1).sum();
    (0..frames_for(sample_rate, seconds))
        .map(|i| {
            let t = i as f32 / sample_rate;
            let y: f32 = partials
                .iter()
                .map(|&(freq, a, decay, phase)| a * (-decay * t).exp() * (TAU * freq * t + phase).sin())
                .sum();
            amp * y / norm
        })
        .collect()
}

/// A sine that glides from `f_start` to `f_end` between `bend_start` and
/// `bend_start + bend_length` seconds (phase-continuous).
pub(crate) fn bend(
    f_start: f32,
    f_end: f32,
    amp: f32,
    sample_rate: f32,
    seconds: f32,
    bend_start: f32,
    bend_length: f32,
) -> Vec<f32> {
    let mut phase = 0.0f32;
    (0..frames_for(sample_rate, seconds))
        .map(|i| {
            let t = i as f32 / sample_rate;
            let x = ((t - bend_start) / bend_length.max(1e-6)).clamp(0.0, 1.0);
            let freq = f_start * (f_end / f_start).powf(x);
            let y = amp * (TAU * phase).sin();
            phase = (phase + freq / sample_rate).fract();
            y
        })
        .collect()
}

/// A sine whose frequency at `t` seconds is `pitch(t)` Hz (phase-continuous):
/// vibrato, bends and abrupt legato steps.
pub(crate) fn sine_with_pitch(
    sample_rate: f32,
    seconds: f32,
    amp: f32,
    pitch: impl Fn(f32) -> f32,
) -> Vec<f32> {
    let mut phase = 0.0f32;
    (0..frames_for(sample_rate, seconds))
        .map(|i| {
            let y = amp * (TAU * phase).sin();
            phase = (phase + pitch(i as f32 / sample_rate) / sample_rate).fract();
            y
        })
        .collect()
}

fn mix_into(dst: &mut [f32], src: &[f32], offset: usize, gain: f32) {
    for (d, s) in dst.iter_mut().skip(offset).zip(src) {
        *d += s * gain;
    }
}

/// Two plucked notes struck together.
pub(crate) fn two_note_chord(
    f1: f32,
    f2: f32,
    amp: f32,
    sample_rate: f32,
    seconds: f32,
    seed: u32,
) -> Vec<f32> {
    let mut out = vec![0.0; frames_for(sample_rate, seconds)];
    mix_into(&mut out, &karplus_strong(f1, amp, sample_rate, seconds, seed), 0, 0.5);
    mix_into(
        &mut out,
        &karplus_strong(f2, amp, sample_rate, seconds, seed.wrapping_add(1)),
        0,
        0.5,
    );
    out
}

/// An open E major chord strummed low to high, 10 ms between strings.
pub(crate) fn open_chord(amp: f32, sample_rate: f32, seconds: f32, seed: u32) -> Vec<f32> {
    const OPEN_E: [f32; 6] = [82.41, 123.47, 164.81, 207.65, 246.94, 329.63];
    let mut out = vec![0.0; frames_for(sample_rate, seconds)];
    for (s, &f) in OPEN_E.iter().enumerate() {
        let string = karplus_strong(f, amp, sample_rate, seconds, seed.wrapping_add(s as u32));
        mix_into(&mut out, &string, frames_for(sample_rate, 0.010 * s as f32), 1.0 / 6.0);
    }
    out
}

/// A deliberate mute: from `at` seconds the signal drops by 60 dB over
/// `fall` seconds (a fast level drop), then stays down.
pub(crate) fn mute(signal: &[f32], sample_rate: f32, at: f32, fall: f32) -> Vec<f32> {
    let start = frames_for(sample_rate, at);
    let per_sample = 1000.0f32.ln() / (fall.max(1e-6) * sample_rate);
    signal
        .iter()
        .enumerate()
        .map(|(i, &s)| {
            if i < start {
                s
            } else {
                s * (-per_sample * (i - start) as f32).exp().max(1e-3)
            }
        })
        .collect()
}

/// A seeded white noise floor at `level_db` dBFS peak.
pub(crate) fn noise_floor(level_db: f32, sample_rate: f32, seconds: f32, seed: u32) -> Vec<f32> {
    let amp = 10.0f32.powf(level_db / 20.0);
    let mut rng = Rng::new(seed);
    (0..frames_for(sample_rate, seconds))
        .map(|_| amp * rng.bipolar())
        .collect()
}

/// Peak absolute value over all channels.
pub(crate) fn peak(channels: &[Vec<f32>]) -> f32 {
    channels
        .iter()
        .flat_map(|c| c.iter())
        .fold(0.0f32, |m, s| m.max(s.abs()))
}

/// RMS of one channel.
pub(crate) fn rms(samples: &[f32]) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }
    (samples.iter().map(|s| s * s).sum::<f32>() / samples.len() as f32).sqrt()
}

/// `x` under a Hann window, in `f64`, ready for [`power_at`].
fn hann(x: &[f32]) -> Vec<f64> {
    let n = x.len();
    let last = (n.max(2) - 1) as f64;
    x.iter()
        .enumerate()
        .map(|(i, &v)| {
            let w = 0.5 - 0.5 * (std::f64::consts::TAU * i as f64 / last).cos();
            f64::from(v) * w
        })
        .collect()
}

/// The power of a windowed signal at `freq` Hz (Goertzel, any frequency).
fn power_at(windowed: &[f64], sample_rate: f32, freq: f32) -> f64 {
    let coeff = 2.0 * (std::f64::consts::TAU * f64::from(freq) / f64::from(sample_rate)).cos();
    let (mut s1, mut s2) = (0.0f64, 0.0f64);
    for &v in windowed {
        let s = v + coeff * s1 - s2;
        s2 = s1;
        s1 = s;
    }
    s1 * s1 + s2 * s2 - coeff * s1 * s2
}

/// The share of the energy in 0.85–1.15× of `target` that lies within
/// `tolerance` Hz of it: the measure of how much of a shifted note
/// sits on its intended line, scanned at 1 Hz under a
/// Hann window.
pub(crate) fn band_share(x: &[f32], sample_rate: f32, target: f32, tolerance: f32) -> f32 {
    let windowed = hann(x);
    let (mut near, mut all) = (0.0f64, 0.0f64);
    let mut f = (0.85 * target).ceil();
    while f <= 1.15 * target {
        let p = power_at(&windowed, sample_rate, f);
        all += p;
        if (f - target).abs() <= tolerance {
            near += p;
        }
        f += 1.0;
    }
    if all > 0.0 { (near / all) as f32 } else { 0.0 }
}

/// The frequency of the strongest spectral line of `x` between `lo` and `hi`
/// Hz: a 1 Hz scan under a Hann window, refined to 0.05 Hz.
pub(crate) fn strongest_line(x: &[f32], sample_rate: f32, lo: f32, hi: f32) -> f32 {
    let windowed = hann(x);
    let scan = |from: f32, to: f32, step: f32| {
        let mut best = (from, f64::NEG_INFINITY);
        let mut f = from;
        while f <= to {
            let p = power_at(&windowed, sample_rate, f);
            if p > best.1 {
                best = (f, p);
            }
            f += step;
        }
        best.0
    };
    let coarse = scan(lo, hi, 1.0);
    scan(coarse - 1.0, coarse + 1.0, 0.05)
}

/// Panics on the first non-finite sample.
pub(crate) fn assert_finite(channels: &[Vec<f32>], what: &str) {
    for (c, ch) in channels.iter().enumerate() {
        if let Some(i) = ch.iter().position(|s| !s.is_finite()) {
            panic!("{what}: non-finite sample {} at ch={c} i={i}", ch[i]);
        }
    }
}

// ---------------------------------------------------------------------------
// Multi-block rendering
// ---------------------------------------------------------------------------

/// Calls `f(block_index, start, len)` for consecutive blocks of at most
/// `block_size` frames covering `frames`. The last block may be short.
pub(crate) fn for_each_block(
    frames: usize,
    block_size: usize,
    mut f: impl FnMut(usize, usize, usize),
) {
    assert!(block_size > 0, "block size must be at least 1");
    let mut start = 0;
    let mut index = 0;
    while start < frames {
        let len = block_size.min(frames - start);
        f(index, start, len);
        start += len;
        index += 1;
    }
}

/// Renders a plugin offline over many blocks, at any sample rate and block
/// size, the way a host would: `init`, smoother sample rate, `reset`, then
/// one `process` call per block.
///
/// `layout_index` picks the bus layout from `L::bus_layouts()`. Input
/// channels missing from `input` are fed silence. Before each block,
/// `before_block(block_index, start, params, ctx)` may automate parameters
/// or queue note events on `ctx`. Returns one output buffer per main output
/// channel, `frames` long.
pub(crate) fn render_plugin<L: PluginLogic>(
    params: &L::Params,
    sample_rate: f64,
    block_size: usize,
    layout_index: usize,
    input: &[Vec<f32>],
    frames: usize,
    mut before_block: impl FnMut(usize, usize, &L::Params, &mut ProcessContext),
) -> Vec<Vec<f32>> {
    let layout = L::bus_layouts()[layout_index];
    let ch_in = layout.main_input_channels() as usize;
    let ch_out = layout.main_output_channels() as usize;

    params.set_sample_rate(sample_rate);
    let mut state = L::init(params, sample_rate);
    let config = AudioConfig::new(sample_rate, block_size)
        .with_channels(ch_in as u32, ch_out as u32);
    L::reset(&mut state, params, &config);

    let owned_in: Vec<Vec<f32>> = (0..ch_in)
        .map(|c| {
            let mut ch = input.get(c).cloned().unwrap_or_default();
            ch.resize(frames, 0.0);
            ch
        })
        .collect();
    let mut owned_out = vec![vec![0.0f32; frames]; ch_out];

    for_each_block(frames, block_size, |index, start, len| {
        let in_refs: Vec<&[f32]> = owned_in.iter().map(|c| &c[start..start + len]).collect();
        let mut out_refs: Vec<&mut [f32]> = owned_out
            .iter_mut()
            .map(|c| &mut c[start..start + len])
            .collect();
        let mut ctx =
            ProcessContext::new(sample_rate, len).with_process_mode(ProcessMode::Realtime);
        before_block(index, start, params, &mut ctx);
        let mut buffer = AudioBuffer::from_slices_checked(&in_refs, &mut out_refs, len);
        let status = L::process(&mut state, params, &mut buffer, &mut ctx);
        assert!(
            matches!(status, ProcessStatus::Continue | ProcessStatus::TailFinished),
            "process returned an error at block {index} (sr={sample_rate}, block={block_size})"
        );
    });
    owned_out
}

// ---------------------------------------------------------------------------
// Counting allocator
// ---------------------------------------------------------------------------

/// Global allocator for the test binary that forwards to `System` and, on
/// threads that opted in, counts every allocation. Counting is per thread,
/// so tests running in parallel never see each other's allocations.
pub(crate) struct CountingAllocator;

thread_local! {
    static COUNTING: Cell<bool> = const { Cell::new(false) };
    static ALLOCATIONS: Cell<usize> = const { Cell::new(0) };
}

fn note_allocation() {
    // `try_with`: the allocator can run while thread-locals are torn down.
    let counting = COUNTING.try_with(Cell::get).unwrap_or(false);
    if counting {
        let _ = ALLOCATIONS.try_with(|n| n.set(n.get() + 1));
    }
}

// SAFETY: every call forwards unchanged to `System`; the counting touches
// only const-initialised thread-locals, which never allocate.
unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        note_allocation();
        // SAFETY: same contract as the caller's.
        unsafe { System.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        note_allocation();
        // SAFETY: same contract as the caller's.
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        note_allocation();
        // SAFETY: same contract as the caller's.
        unsafe { System.realloc(ptr, layout, new_size) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: same contract as the caller's.
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static GLOBAL: CountingAllocator = CountingAllocator;

/// Runs `f` and returns its result with the number of heap allocations
/// (including reallocations) it made on this thread.
pub(crate) fn count_allocations<R>(f: impl FnOnce() -> R) -> (R, usize) {
    ALLOCATIONS.with(|n| n.set(0));
    COUNTING.with(|c| c.set(true));
    let result = f();
    COUNTING.with(|c| c.set(false));
    (result, ALLOCATIONS.with(Cell::get))
}

// ---------------------------------------------------------------------------
// Self-tests for the kit
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    const SR: f32 = 48_000.0;

    fn all_signals(seed: u32) -> Vec<(&'static str, Vec<f32>)> {
        let pluck = karplus_strong(196.0, 0.8, SR, 1.0, seed);
        vec![
            ("sine", sine(440.0, 0.5, SR, 0.5)),
            ("burst", burst(440.0, 0.5, SR, 0.5, 0.1, 0.2)),
            ("decaying_harmonic", decaying_harmonic(110.0, 0.8, 8, 1.5, SR, 1.0)),
            ("karplus_strong", pluck.clone()),
            ("stiff_string_pluck", stiff_string_pluck(82.41, 0.8, 0.0002, SR, 1.0, seed)),
            ("bend", bend(196.0, 220.0, 0.5, SR, 0.5, 0.1, 0.2)),
            (
                "sine_with_pitch",
                sine_with_pitch(SR, 0.5, 0.5, |t| 220.0 + 10.0 * (TAU * 5.0 * t).sin()),
            ),
            ("two_note_chord", two_note_chord(196.0, 293.66, 0.8, SR, 1.0, seed)),
            ("open_chord", open_chord(0.8, SR, 1.0, seed)),
            ("mute", mute(&pluck, SR, 0.3, 0.02)),
            ("noise_floor", noise_floor(-60.0, SR, 0.5, seed)),
        ]
    }

    #[test]
    fn signal_kit_is_deterministic_finite_and_bounded() {
        let a = all_signals(7);
        let b = all_signals(7);
        for ((name, x), (_, y)) in a.iter().zip(&b) {
            assert!(!x.is_empty(), "{name} is empty");
            assert_eq!(x, y, "{name} is not deterministic for a fixed seed");
            assert_finite(std::slice::from_ref(x), name);
            let p = peak(std::slice::from_ref(x));
            assert!(p <= 1.0, "{name} peak {p} exceeds full scale");
            assert!(p > 1e-4, "{name} is silent");
        }
        assert_ne!(
            karplus_strong(196.0, 0.8, SR, 0.1, 1),
            karplus_strong(196.0, 0.8, SR, 0.1, 2),
            "different seeds should give different plucks"
        );
    }

    #[test]
    fn signal_kit_shapes() {
        // Burst is silent outside its window.
        let b = burst(440.0, 0.5, SR, 0.5, 0.1, 0.2);
        assert!(b[..4_800].iter().all(|&s| s == 0.0));
        assert!(b[14_400..].iter().all(|&s| s == 0.0));
        // The decaying tone loses about 60 dB over its t60.
        let d = decaying_harmonic(110.0, 0.8, 8, 0.5, SR, 1.0);
        let early = rms(&d[..2_400]);
        let late = rms(&d[24_000..26_400]);
        let drop_db = 20.0 * (early / late).log10();
        assert!((50.0..70.0).contains(&drop_db), "decay {drop_db} dB over t60");
        // The pluck decays.
        let k = karplus_strong(110.0, 0.8, SR, 2.0, 3);
        assert!(rms(&k[..4_800]) > 4.0 * rms(&k[86_400..91_200]));
        // The mute drops the level fast.
        let m = mute(&sine(220.0, 0.5, SR, 0.5), SR, 0.2, 0.01);
        assert!(rms(&m[12_000..14_400]) < 0.01 * rms(&m[..4_800]));
        // The noise floor sits at its level.
        let n = noise_floor(-40.0, SR, 0.5, 9);
        assert!(peak(std::slice::from_ref(&n)) <= 0.01 + 1e-6);
    }

    #[test]
    fn for_each_block_covers_every_frame_once() {
        for &(frames, block) in &[(0usize, 1usize), (1, 1), (10, 3), (4096, 4096), (5000, 4096)] {
            let mut covered = 0;
            let mut next = 0;
            for_each_block(frames, block, |_, start, len| {
                assert_eq!(start, next);
                assert!(len >= 1 && len <= block);
                next = start + len;
                covered += len;
            });
            assert_eq!(covered, frames);
        }
    }

    #[test]
    fn counting_allocator_sees_allocations() {
        let (_, none) = count_allocations(|| std::hint::black_box(1 + 1));
        assert_eq!(none, 0);
        let (v, some) = count_allocations(|| std::hint::black_box(vec![0u8; 64]));
        assert_eq!(v.len(), 64);
        assert!(some >= 1, "a Vec allocation was not counted");
    }
}
