//! Sustainer — guitar sustainer pedal (in progress): an audio-input effect on
//! AURA (CLAP).
//!
//! Signal flow: audio in (mono or stereo) → input gain → Sustain → Harmony
//! (the diatonic 3rd, 4th, 5th and 7th, each added at its level, all placed
//! together by Harmony Pan) → dry/wet mix → output gain. The dry side of the
//! mix is the guitar after input gain.
//!
//! The whole chain plays the guitar 2 ms late (the sustain's look-ahead,
//! `dsp::sustain::LookAhead`), so the sustain can take a ringing note's
//! boost away before a new pick arrives. `latency()` reports it.
//!
//! ```bash
//! cargo aura build --clap --release
//! cargo aura install --clap --release
//! ```

use std::sync::Arc;

use aura::prelude::*;

mod dsp;
mod editor;
mod first_frame;
#[cfg(test)]
mod test_support;

use crate::dsp::harmony::{pan_gains, slot, Harmony, VOICES};
use crate::dsp::key_scale::{Interval, Key, Scale};
use crate::dsp::sustain::{LookAhead, Sustain};

/// The tail the plugin reports beyond its latency: the dry path stops with
/// the input, so this only covers the 10 ms parameter smoothers and the
/// harmony's delay line (at most 32 ms), with margin.
const TAIL_SECONDS: f32 = 0.05;
/// Turning a harmony voice on or off fades it in or out over this long.
const HARMONY_SWITCH_SECONDS: f32 = 0.010;

// ---------------------------------------------------------------------------
// Params
// ---------------------------------------------------------------------------

/// IDs 1–13 (synth), 17 and 19 (granular tempo sync), 18 (Beats), 20–25
/// (buffer effect), 26–36 (granular engine), 37–40 (bitcrusher) and 41–46
/// (spectral processor) are retired for good and never reused. New controls
/// take the next free ID, starting at 61.
#[derive(Params)]
pub struct SustainerParams {
    // ── Global ─────────────────────────────────────────────────────
    #[param(
        id = 14,
        name = "Input",
        range = "linear(0, 2)",
        default = 1.0,
        smooth = "linear(10)"
    )]
    pub input_gain: FloatParam,
    #[param(
        id = 15,
        name = "Output",
        range = "linear(0, 2)",
        default = 1.0,
        smooth = "linear(10)"
    )]
    pub output_gain: FloatParam,
    #[param(
        id = 16,
        name = "Mix",
        range = "linear(0, 1)",
        default = 1.0,
        unit = "%",
        smooth = "linear(10)"
    )]
    pub mix: FloatParam,

    // ── Sustain ────────────────────────────────────────────────────
    #[param(id = 47, name = "Sustain", default = 1)]
    pub sustain_enabled: BoolParam,
    /// Maps to the stretch factor S = 8^amount (0% → ×1, 50% → ×2.8, 100% → ×8).
    #[param(
        id = 48,
        name = "Sustain Amount",
        range = "linear(0, 1)",
        default = 0.5,
        unit = "%",
        smooth = "linear(10)"
    )]
    pub sustain_amount: FloatParam,
    /// Where the sustain fades out: set it just above the rig's hiss and hum.
    #[param(
        id = 49,
        name = "Noise Floor",
        range = "linear(-90, -40)",
        default = -66.0,
        unit = "dB",
        smooth = "linear(10)"
    )]
    pub noise_floor: FloatParam,

    // ── Harmony ────────────────────────────────────────────────────
    #[param(id = 50, name = "Harmony", default = 0)]
    pub harmony_enabled: BoolParam,
    /// The fifth's level relative to the (sustained) guitar.
    #[param(
        id = 51,
        name = "Harmony Level",
        range = "linear(0, 1)",
        default = 0.5,
        unit = "%",
        smooth = "linear(10)"
    )]
    pub harmony_level: FloatParam,
    /// Places every harmony voice together, never the guitar: −100% (left)
    /// to +100% (right), constant power.
    #[param(
        id = 52,
        name = "Harmony Pan",
        range = "linear(-1, 1)",
        default = 0.0,
        unit = "%",
        smooth = "linear(10)"
    )]
    pub harmony_pan: FloatParam,
    /// The key every harmony voice stays in. Saved as the choice index.
    #[param(id = 53, name = "Key", default = 0)]
    pub key: EnumParam<Key>,
    /// The scale every harmony voice stays in. Saved as the choice index;
    /// later scales go at the end.
    #[param(id = 54, name = "Scale", default = 0)]
    pub scale: EnumParam<Scale>,

    // ── Harmony voices (Phase 1b) ──────────────────────────────────
    // 50 Harmony and 51 Harmony Level stay the fifth's on/off and level.
    #[param(id = 55, name = "Third", default = 0)]
    pub third_enabled: BoolParam,
    /// The 3rd's level relative to the (sustained) guitar.
    #[param(
        id = 56,
        name = "Third Level",
        range = "linear(0, 1)",
        default = 0.5,
        unit = "%",
        smooth = "linear(10)"
    )]
    pub third_level: FloatParam,
    #[param(id = 57, name = "Fourth", default = 0)]
    pub fourth_enabled: BoolParam,
    /// The 4th's level relative to the (sustained) guitar.
    #[param(
        id = 58,
        name = "Fourth Level",
        range = "linear(0, 1)",
        default = 0.5,
        unit = "%",
        smooth = "linear(10)"
    )]
    pub fourth_level: FloatParam,
    #[param(id = 59, name = "Seventh", default = 0)]
    pub seventh_enabled: BoolParam,
    /// The 7th's level relative to the (sustained) guitar.
    #[param(
        id = 60,
        name = "Seventh Level",
        range = "linear(0, 1)",
        default = 0.5,
        unit = "%",
        smooth = "linear(10)"
    )]
    pub seventh_level: FloatParam,
}

impl SustainerParams {
    /// Each harmony voice's on/off, by voice slot (`harmony::slot`).
    fn voices_on(&self) -> [bool; VOICES] {
        let mut on = [false; VOICES];
        on[slot(Interval::Third)] = self.third_enabled.value();
        on[slot(Interval::Fourth)] = self.fourth_enabled.value();
        on[slot(Interval::Fifth)] = self.harmony_enabled.value();
        on[slot(Interval::Seventh)] = self.seventh_enabled.value();
        on
    }

    /// Each harmony voice's level for this sample, by voice slot. Reads
    /// every level's smoother, so each stays current while its voice is off.
    fn read_voice_levels(&self) -> [f32; VOICES] {
        let mut level = [0.0; VOICES];
        level[slot(Interval::Third)] = self.third_level.read();
        level[slot(Interval::Fourth)] = self.fourth_level.read();
        level[slot(Interval::Fifth)] = self.harmony_level.read();
        level[slot(Interval::Seventh)] = self.seventh_level.read();
        level
    }
}

// ---------------------------------------------------------------------------
// Plugin
// ---------------------------------------------------------------------------

pub struct Sustainer;

pub struct DspState {
    sustain: Sustain,
    /// The sustain's look-ahead: the gain for the guitar played
    /// `look_ahead.latency()` samples late.
    look_ahead: LookAhead,
    /// The guitar after input gain, `look_ahead.latency()` samples late,
    /// per channel: a ring, `delay_pos` its oldest sample. Everything after
    /// the sustain's detector hears this late guitar.
    delay: [Vec<f32>; 2],
    delay_pos: usize,
    /// Whether the last block ran the sustain. Turning it off forgets the
    /// note, so turning it back on starts from the next onset.
    sustain_was_on: bool,
    harmony: Harmony,
    /// Each voice's on/off fade, 0 to 1, by voice slot, and the step per
    /// sample. A voice runs while it is on or still fading out; once off and
    /// silent it is skipped. While no voice runs, the whole harmony stage is
    /// skipped, so the guitar passes untouched.
    voice_gain: [f32; VOICES],
    harmony_step: f32,
    /// Whether each voice ran in the last sample. A voice that starts again
    /// starts afresh; the harmony stage starting again from all-off forgets
    /// the old note.
    voice_running: [bool; VOICES],
    sr: f32,
}

impl PluginLogic for Sustainer {
    type Params = SustainerParams;
    type DspState = DspState;

    fn info() -> PluginInfo {
        let mut info = PluginInfo::new(
            "Sustainer",
            "cListen4",
            env!("CARGO_PKG_VERSION"),
            "sustainer-aura",
        );
        info.clap_id = "net.clisten4.sustainer";
        info.category = PluginCategory::Effect;
        info
    }

    fn bus_layouts() -> Vec<BusLayout> {
        BusLayout::stereo_and_mono()
    }

    fn init(_params: &Self::Params, sample_rate: f64) -> Self::DspState {
        #[allow(clippy::cast_possible_truncation)]
        let sr = sample_rate as f32;
        let look_ahead = LookAhead::new(sr);
        let delay = [vec![0.0; look_ahead.latency()], vec![0.0; look_ahead.latency()]];
        DspState {
            sustain: Sustain::new(sr),
            look_ahead,
            delay,
            delay_pos: 0,
            sustain_was_on: false,
            harmony: Harmony::new(sr),
            voice_gain: [0.0; VOICES],
            harmony_step: harmony_step(sr),
            voice_running: [false; VOICES],
            sr,
        }
    }

    fn reset(state: &mut Self::DspState, _params: &Self::Params, config: &AudioConfig) {
        #[allow(clippy::cast_possible_truncation)]
        let sr = config.sample_rate as f32;
        state.sr = sr;
        state.sustain.set_sample_rate(sr);
        state.look_ahead.set_sample_rate(sr);
        let latency = state.look_ahead.latency();
        for line in &mut state.delay {
            line.clear();
            line.resize(latency, 0.0);
        }
        state.delay_pos = 0;
        state.sustain_was_on = false;
        state.harmony.set_sample_rate(sr);
        state.voice_gain = [0.0; VOICES];
        state.harmony_step = harmony_step(sr);
        state.voice_running = [false; VOICES];
    }

    fn process(
        state: &mut Self::DspState,
        params: &Self::Params,
        buffer: &mut AudioBuffer<'_, f32>,
        _context: &mut ProcessContext,
    ) -> ProcessStatus {
        let sustain_on = params.sustain_enabled.value();
        if state.sustain_was_on && !sustain_on {
            state.sustain.reset();
            state.look_ahead.reset();
        }
        state.sustain_was_on = sustain_on;
        let key = params.key.value();
        let scale = params.scale.value();
        let voices_on = params.voices_on();
        // The harmony starting from all-off forgets the old note (but not
        // the guitar its line has heard); a voice joining voices that
        // already run starts at the current note.
        if voices_on.contains(&true) && !state.voice_running.contains(&true) {
            state.harmony.forget_note();
        }
        for (v, interval) in Interval::ALL.into_iter().enumerate() {
            if voices_on[v] && !state.voice_running[v] {
                state.harmony.start_voice(interval, key, scale);
                state.voice_gain[v] = 0.0;
            }
        }

        let n = buffer.num_samples();
        let ins = buffer.num_inputs();
        let outs = buffer.num_outputs();
        let num_channels = outs.min(2);
        // Any output beyond the two channels the chain handles stays silent.
        for c in num_channels..outs {
            buffer.output(c).fill(0.0);
        }

        for s in 0..n {
            let input_gain = params.input_gain.read();
            let mut now = [0.0f32; 2];
            for (c, sample) in now.iter_mut().enumerate().take(num_channels) {
                let x = if c < ins { buffer.input(c)[s] } else { 0.0 };
                *sample = x * input_gain;
            }
            // The guitar the chain plays: the input, the look-ahead late.
            let mut samples = [0.0f32; 2];
            for (c, sample) in samples.iter_mut().enumerate().take(num_channels) {
                let line = &mut state.delay[c];
                *sample = line[state.delay_pos];
                line[state.delay_pos] = now[c];
            }
            state.delay_pos += 1;
            if state.delay_pos == state.delay[0].len() {
                state.delay_pos = 0;
            }
            let dry = samples;

            // Read every sample so the smoothers stay current while off.
            let sustain_amount = params.sustain_amount.read();
            let noise_floor = params.noise_floor.read();
            if sustain_on {
                // One gain from the mono sum, shared by every channel. The
                // law hears the guitar as it arrives; the look-ahead gives
                // the gain for the late guitar.
                let mono = if num_channels == 2 {
                    0.5 * (now[0] + now[1])
                } else {
                    now[0]
                };
                let _ = state.sustain.next_gain(mono, sustain_amount, noise_floor);
                let gain = state.look_ahead.next_gain(state.sustain.gain_db());
                for sample in samples.iter_mut().take(num_channels) {
                    *sample *= gain;
                }
            }

            // The voices: tracked from the guitar before sustain, shifted
            // from the guitar after it, each at its level, summed, placed
            // by Harmony Pan and added to the sustained guitar.
            let levels = params.read_voice_levels();
            let harmony_pan = params.harmony_pan.read();
            for ((running, &on), &gain) in state.voice_running.iter_mut().zip(&voices_on).zip(&state.voice_gain) {
                *running = on || gain > 0.0;
            }
            if state.voice_running.contains(&true) && num_channels > 0 {
                let (detect, input) = if num_channels == 2 {
                    (0.5 * (dry[0] + dry[1]), 0.5 * (samples[0] + samples[1]))
                } else {
                    (dry[0], samples[0])
                };
                state.harmony.advance(detect, input);
                // −0.0 is the exact identity of `+`, so the fifth alone sums
                // to itself bit for bit.
                let mut harmony = -0.0f32;
                for (v, interval) in Interval::ALL.into_iter().enumerate() {
                    if !state.voice_running[v] {
                        continue;
                    }
                    state.voice_gain[v] = if voices_on[v] {
                        (state.voice_gain[v] + state.harmony_step).min(1.0)
                    } else {
                        (state.voice_gain[v] - state.harmony_step).max(0.0)
                    };
                    harmony += state.harmony.voice(interval, key, scale) * levels[v] * state.voice_gain[v];
                }
                if num_channels == 2 {
                    let (left, right) = pan_gains(harmony_pan);
                    samples[0] += harmony * left;
                    samples[1] += harmony * right;
                } else {
                    samples[0] += harmony;
                }
            } else if num_channels > 0 {
                // Keep the voices' line full of the guitar, so a voice that
                // starts never sweeps from silence into it (a click).
                let input = if num_channels == 2 { 0.5 * (samples[0] + samples[1]) } else { samples[0] };
                state.harmony.listen(input);
            }

            let mix = params.mix.read();
            let output_gain = params.output_gain.read();
            for c in 0..num_channels {
                let out = dry[c] * (1.0 - mix) + samples[c] * mix;
                buffer.output(c)[s] = out * output_gain;
            }
        }

        ProcessStatus::Continue
    }

    fn latency(state: &Self::DspState) -> u32 {
        #[allow(clippy::cast_possible_truncation)]
        let samples = state.look_ahead.latency() as u32;
        samples
    }

    fn tail_length(state: &Self::DspState) -> u32 {
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let samples = (state.sr * TAIL_SECONDS).ceil() as u32;
        samples + Self::latency(state)
    }

    fn editor(params: Arc<Self::Params>) -> Option<Box<dyn Editor>> {
        editor::create_editor(params)
    }
}

/// The harmony on/off fade's step per sample.
fn harmony_step(sample_rate: f32) -> f32 {
    1.0 / (HARMONY_SWITCH_SECONDS * sample_rate).max(1.0)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dsp::single_voice_reference::SingleVoiceHarmony;
    use crate::test_support::{
        assert_finite, bend, count_allocations, decaying_harmonic, karplus_strong, noise_floor, open_chord,
        peak, render_plugin, rms, sine, strongest_line,
    };

    /// The layouts the plugin declares, by index: 0 = stereo, 1 = mono.
    const STEREO: usize = 0;
    const MONO: usize = 1;

    fn channels_of(layout: usize) -> usize {
        Sustainer::bus_layouts()[layout].main_input_channels() as usize
    }

    /// The latency the plugin reports at `sample_rate`, in samples: the
    /// sustain's 2 ms look-ahead.
    fn latency_at(sample_rate: f64) -> usize {
        let state = Sustainer::init(&SustainerParams::default(), sample_rate);
        Sustainer::latency(&state) as usize
    }

    /// Whether `out` is `input` exactly, `latency` samples late (silence
    /// before it).
    fn is_late_copy(out: &[f32], input: &[f32], latency: usize) -> bool {
        out.len() == input.len()
            && out[..latency].iter().all(|&s| s == 0.0)
            && out[latency..] == input[..input.len() - latency]
    }

    /// A distinct, deterministic test signal per input channel.
    fn guitar_input(channels: usize, sample_rate: f32, seconds: f32) -> Vec<Vec<f32>> {
        (0..channels)
            .map(|c| karplus_strong(110.0 * (c + 1) as f32, 0.8, sample_rate, seconds, 11 + c as u32))
            .collect()
    }

    /// One plucked guitar on every channel, quieter on each later channel:
    /// a guitar into a stereo rig. Different notes on the two channels would
    /// beat in the mono sum the sustain listens to.
    fn one_guitar_input(channels: usize, sample_rate: f32, seconds: f32) -> Vec<Vec<f32>> {
        let pluck = karplus_strong(110.0, 0.8, sample_rate, seconds, 11);
        (0..channels)
            .map(|c| {
                #[allow(clippy::cast_precision_loss)]
                let level = 1.0 - 0.4 * c as f32;
                pluck.iter().map(|s| s * level).collect()
            })
            .collect()
    }

    // ── Effect contract ────────────────────────────────────────────

    #[test]
    fn info_is_audio_effect_without_midi() {
        aura_test::assert_valid_info::<Sustainer>();
        let info = Sustainer::info();
        assert_eq!(info.category, PluginCategory::Effect);
        assert!(!info.accepts_midi_in, "an audio effect takes no MIDI in");
        assert!(!info.emits_midi);
        assert_eq!(info.voice_count, 0, "an audio effect advertises no voices");
        assert_eq!(info.voice_capacity, 0);
        // The plugin's published identity; must not change.
        assert_eq!(info.clap_id, "net.clisten4.sustainer");
        assert_eq!(info.name, "Sustainer");
        assert_eq!(info.bundle_id, "sustainer-aura");
        assert_eq!(info.vendor, "cListen4");
        // Stereo in/out (the host default) plus mono in/out.
        assert_eq!(Sustainer::bus_layouts(), BusLayout::stereo_and_mono());
        assert_eq!(channels_of(STEREO), 2);
        assert_eq!(channels_of(MONO), 1);
    }

    #[test]
    fn neutral_settings_pass_input_through() {
        for layout in [STEREO, MONO] {
            for block in [1usize, 64, 512, 4096] {
                // Neutral: sustain off, and the defaults for the rest:
                // harmony off, Mix 100%, Input and Output gain 1.
                let params = SustainerParams::default();
                params.sustain_enabled.set_value(false);
                assert!(!params.harmony_enabled.value());
                let input = guitar_input(channels_of(layout), 48_000.0, 0.5);
                let frames = input[0].len();
                let out = render_plugin::<Sustainer>(&params, 48_000.0, block, layout, &input, frames, |_, _, _, _| {});
                assert_eq!(out.len(), input.len());
                let latency = latency_at(48_000.0);
                for (c, (o, i)) in out.iter().zip(&input).enumerate() {
                    assert!(
                        is_late_copy(o, i, latency),
                        "layout {layout} block {block} ch {c}: output is not the bit-exact input, {latency} samples late"
                    );
                }
            }
        }
    }

    #[test]
    fn latency_is_the_reported_look_ahead() {
        // The dry path and the chain are both exactly the 2 ms look-ahead
        // late, and `latency()` reports it, at every rate.
        for (sr, want) in [(44_100.0, 88), (48_000.0, 96), (96_000.0, 192), (192_000.0, 384)] {
            assert_eq!(latency_at(sr), want, "sr={sr}: latency()");
        }
        for layout in [STEREO, MONO] {
            let params = SustainerParams::default();
            let latency = latency_at(48_000.0);

            let frames = 1024;
            let at = 300;
            let mut impulse = vec![0.0f32; frames];
            impulse[at] = 1.0;
            let input = vec![impulse; channels_of(layout)];
            // Mix 0% hears only the dry path; 100% the chain.
            for mix in [0.0, 1.0] {
                params.mix.set_value(mix);
                let out = render_plugin::<Sustainer>(&params, 48_000.0, 64, layout, &input, frames, |_, _, _, _| {});
                for (c, ch) in out.iter().enumerate() {
                    let loudest = ch
                        .iter()
                        .enumerate()
                        .fold((0, 0.0f32), |m, (i, s)| if s.abs() > m.1 { (i, s.abs()) } else { m });
                    assert_eq!(loudest.0, at + latency, "layout {layout} mix {mix} ch {c}: the impulse is not the latency late");
                    assert!((loudest.1 - 1.0).abs() < 1e-6, "layout {layout} mix {mix} ch {c}: impulse level {}", loudest.1);
                }
            }
        }
    }

    #[test]
    fn silence_in_silence_out() {
        for layout in [STEREO, MONO] {
            for harmony in [false, true] {
                let params = SustainerParams::default();
                params.harmony_enabled.set_value(harmony);
                params.third_enabled.set_value(harmony);
                params.fourth_enabled.set_value(harmony);
                params.seventh_enabled.set_value(harmony);
                params.mix.set_value(0.5);
                let out = render_plugin::<Sustainer>(&params, 44_100.0, 256, layout, &[], 44_100, |_, _, _, _| {});
                assert!(
                    out.iter().flatten().all(|&s| s == 0.0),
                    "layout {layout} harmony {harmony}: silence in did not give silence out"
                );
            }
        }
    }

    #[test]
    fn tail_is_short() {
        let params = SustainerParams::default();
        let block = 512;
        let input = guitar_input(2, 48_000.0, block as f32 / 48_000.0);

        let run = |sustain: bool, harmony: bool| {
            params.sustain_enabled.set_value(sustain);
            params.harmony_enabled.set_value(harmony);
            params.set_sample_rate(48_000.0);
            let mut state = Sustainer::init(&params, 48_000.0);
            let config = AudioConfig::new(48_000.0, block).with_channels(2, 2);
            Sustainer::reset(&mut state, &params, &config);
            let in_refs: Vec<&[f32]> = input.iter().map(|c| &c[..block]).collect();
            let mut out = vec![vec![0.0f32; block]; 2];
            let mut out_refs: Vec<&mut [f32]> = out.iter_mut().map(Vec::as_mut_slice).collect();
            let mut buffer = AudioBuffer::from_slices_checked(&in_refs, &mut out_refs, block);
            let mut ctx = ProcessContext::new(48_000.0, block);
            let _ = Sustainer::process(&mut state, &params, &mut buffer, &mut ctx);
            Sustainer::tail_length(&state)
        };

        let short = run(false, false);
        assert!(short > 0 && short <= 48_000 / 10, "tail {short} is not short");
        assert_eq!(run(true, false), short);
        assert_eq!(run(false, true), short);
        assert_eq!(run(true, true), short);
    }

    #[test]
    fn plugin_process_does_not_allocate() {
        for layout in [STEREO, MONO] {
            let channels = channels_of(layout);
            let block = 512;
            let sr = 48_000.0;
            let params = SustainerParams::default();
            params.set_sample_rate(sr);
            let mut state = Sustainer::init(&params, sr);
            let config = AudioConfig::new(sr, block).with_channels(channels as u32, channels as u32);
            Sustainer::reset(&mut state, &params, &config);

            let input = guitar_input(channels, sr as f32, block as f32 / sr as f32);
            let in_refs: Vec<&[f32]> = input.iter().map(|c| &c[..block]).collect();
            let mut out = vec![vec![0.0f32; block]; channels];
            let mut out_refs: Vec<&mut [f32]> = out.iter_mut().map(Vec::as_mut_slice).collect();
            let mut buffer = AudioBuffer::from_slices_checked(&in_refs, &mut out_refs, block);
            let mut ctx = ProcessContext::new(sr, block);

            for i in 0..64 {
                params.mix.set_value(if i % 2 == 0 { 0.3 } else { 0.9 });
                params.input_gain.set_value(if i % 3 == 0 { 1.5 } else { 0.5 });
                params.sustain_enabled.set_value(i % 7 != 3);
                params.sustain_amount.set_value(if i % 2 == 0 { 1.0 } else { 0.0 });
                params.noise_floor.set_value(if i % 5 == 0 { -90.0 } else { -40.0 });
                params.harmony_enabled.set_value(i % 11 != 5);
                params.harmony_level.set_value(if i % 2 == 0 { 1.0 } else { 0.2 });
                params.third_enabled.set_value(i % 3 != 1);
                params.third_level.set_value(if i % 2 == 0 { 0.1 } else { 1.0 });
                params.fourth_enabled.set_value(i % 5 < 3);
                params.fourth_level.set_value(if i % 3 == 0 { 1.0 } else { 0.4 });
                params.seventh_enabled.set_value(i % 4 != 2);
                params.seventh_level.set_value(if i % 2 == 0 { 0.7 } else { 0.0 });
                params.harmony_pan.set_value(if i % 3 == 0 { -1.0 } else { 0.6 });
                params.key.set_value(Key::from_index(i % 12));
                params.scale.set_value(Scale::from_index(i % 2));
                let (_, allocations) =
                    count_allocations(|| Sustainer::process(&mut state, &params, &mut buffer, &mut ctx));
                assert_eq!(allocations, 0, "layout {layout} block {i}: process allocated");
            }
        }
    }

    #[test]
    fn plugin_renders_across_sample_rates_and_block_sizes() {
        for sr in [44_100.0, 48_000.0, 96_000.0, 192_000.0] {
            for block in [1usize, 64, 512, 4096] {
                for layout in [STEREO, MONO] {
                    let params = SustainerParams::default();
                    #[allow(clippy::cast_possible_truncation)]
                    let input = guitar_input(channels_of(layout), sr as f32, 0.25);
                    let frames = input[0].len();
                    let input_peak = peak(&input);
                    let out = render_plugin::<Sustainer>(&params, sr, block, layout, &input, frames, |_, start, p, _| {
                        // Harmony on for the second half.
                        p.harmony_enabled.set_value(start >= frames / 2);
                    });
                    let what = format!("sr={sr} block={block} layout={layout}");
                    assert_finite(&out, &what);
                    let p = peak(&out);
                    assert!(p > 1e-3, "{what}: a plucked note is silent (peak {p})");
                    assert!(p < 16.0 * input_peak, "{what}: output peak {p} is out of bounds");
                }
            }
        }
    }

    #[test]
    fn param_extremes_and_fast_automation_stay_finite_and_bounded() {
        for layout in [STEREO, MONO] {
            let sr = 48_000.0;
            let channels = channels_of(layout);
            let mut input: Vec<Vec<f32>> = (0..channels)
                .map(|c| sine(220.0 * (c + 1) as f32, 0.9, sr, 1.0))
                .collect();
            for (c, ch) in input.iter_mut().enumerate() {
                for (s, n) in ch.iter_mut().zip(noise_floor(-40.0, sr, 1.0, 5 + c as u32)) {
                    *s += n;
                }
            }
            let frames = input[0].len();
            let params = SustainerParams::default();
            let out = render_plugin::<Sustainer>(&params, f64::from(sr), 32, layout, &input, frames, |index, _, p, _| {
                let hi = index % 2 == 0;
                p.input_gain.set_value(if hi { 2.0 } else { 0.0 });
                p.output_gain.set_value(if index % 3 == 0 { 2.0 } else { 0.0 });
                p.mix.set_value(if hi { 1.0 } else { 0.0 });
                p.sustain_enabled.set_value(index % 7 != 0);
                p.sustain_amount.set_value(if index % 3 == 1 { 1.0 } else { 0.0 });
                p.noise_floor.set_value(if hi { -90.0 } else { -40.0 });
            });
            let what = format!("layout={layout}");
            assert_finite(&out, &what);
            let p = peak(&out);
            // Input ≤ 2 × 1.0, the sustain's gain ≤ its 30 dB cap (this
            // automation is hostile, so the cap is the bound, not the note's
            // peak), output ≤ 2.
            let max_boost = 10f32.powf(crate::dsp::sustain::MAX_BOOST_DB / 20.0);
            assert!(p <= 2.0 * 1.0 * max_boost * 2.0, "{what}: output peak {p} is out of bounds");
        }
    }

    // ── Sustain in the chain ───────────────────────────────────────

    #[test]
    fn defaults_are_sustain_on_at_50() {
        let params = SustainerParams::default();
        assert!(params.sustain_enabled.value(), "a fresh instance has sustain on");
        assert!((params.sustain_amount.value() - 0.5).abs() < 1e-6, "Sustain Amount defaults to 50%");
        assert!((params.noise_floor.value() + 66.0).abs() < 1e-6, "Noise Floor defaults to -66 dB");
        assert!(!params.harmony_enabled.value());

        // And it sustains: a pluck rings louder late in its decay than the input.
        let sr = 48_000.0;
        let input = guitar_input(1, sr, 2.0);
        let frames = input[0].len();
        let out = render_plugin::<Sustainer>(&params, f64::from(sr), 512, MONO, &input, frames, |_, _, _, _| {});
        let late = frames - 4_800..frames;
        let boost = rms(&out[0][late.clone()]) / rms(&input[0][late]);
        assert!(boost > 2.0, "default sustain barely lifted the decay (×{boost})");
    }

    #[test]
    fn sustain_off_or_zero_amount_is_bit_exact() {
        for layout in [STEREO, MONO] {
            for block in [1usize, 64, 4096] {
                for (enabled, amount) in [(false, 0.5), (false, 1.0), (true, 0.0)] {
                    let params = SustainerParams::default();
                    params.sustain_enabled.set_value(enabled);
                    params.sustain_amount.set_value(amount);
                    params.snap_smoothers();
                    let input = guitar_input(channels_of(layout), 48_000.0, 1.0);
                    let frames = input[0].len();
                    let out = render_plugin::<Sustainer>(&params, 48_000.0, block, layout, &input, frames, |_, _, _, _| {});
                    let latency = latency_at(48_000.0);
                    for (c, (o, i)) in out.iter().zip(&input).enumerate() {
                        assert!(
                            is_late_copy(o, i, latency),
                            "layout {layout} block {block} sustain {enabled} amount {amount} ch {c}: not bit-exact"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn stereo_channels_share_gain() {
        let sr = 48_000.0;
        let params = SustainerParams::default();
        params.sustain_amount.set_value(1.0);
        params.snap_smoothers();
        // Two different plucks of the same note, at different levels.
        let input = vec![
            karplus_strong(110.0, 0.8, sr, 2.0, 21),
            karplus_strong(110.0, 0.5, sr, 2.0, 22),
        ];
        let frames = input[0].len();
        let out = render_plugin::<Sustainer>(&params, f64::from(sr), 256, STEREO, &input, frames, |_, _, _, _| {});
        let latency = latency_at(f64::from(sr));
        let mut compared = 0;
        let mut boosted = 0;
        for i in 0..frames - latency {
            let (l, r) = (input[0][i], input[1][i]);
            if l.abs() < 1e-3 || r.abs() < 1e-3 {
                continue;
            }
            let gl = out[0][i + latency] / l;
            let gr = out[1][i + latency] / r;
            assert!((gl - gr).abs() <= 1e-5 * gl.abs(), "sample {i}: gains differ ({gl} vs {gr})");
            compared += 1;
            if gl > 1.5 {
                boosted += 1;
            }
        }
        assert!(compared > frames / 4, "too few samples compared ({compared})");
        assert!(boosted > 0, "the sustain never boosted, so nothing was shared");
    }

    #[test]
    fn sustain_renders_across_sample_rates_and_block_sizes() {
        for sr in [44_100.0, 48_000.0, 96_000.0, 192_000.0] {
            for layout in [STEREO, MONO] {
                #[allow(clippy::cast_possible_truncation)]
                let input = one_guitar_input(channels_of(layout), sr as f32, 1.0);
                let frames = input[0].len();
                let input_peak = peak(&input);
                let mut reference: Option<Vec<Vec<f32>>> = None;
                for block in [1usize, 64, 512, 4096] {
                    let params = SustainerParams::default();
                    params.sustain_amount.set_value(1.0);
                    params.noise_floor.set_value(-90.0);
                    params.snap_smoothers();
                    let out = render_plugin::<Sustainer>(&params, sr, block, layout, &input, frames, |_, _, _, _| {});
                    let what = format!("sr={sr} block={block} layout={layout}");
                    assert_finite(&out, &what);
                    let p = peak(&out);
                    assert!(p <= input_peak * (1.0 + 1e-5), "{what}: output peak {p} over input peak {input_peak}");
                    let late = frames - frames / 10..frames;
                    assert!(
                        rms(&out[0][late.clone()]) > 1.5 * rms(&input[0][late]),
                        "{what}: no sustain late in the note"
                    );
                    // The sustain runs per sample, so the block size never matters.
                    match &reference {
                        None => reference = Some(out),
                        Some(r) => assert!(*r == out, "{what}: output depends on the block size"),
                    }
                }
            }
        }
    }

    #[test]
    fn sustain_amount_automation_stays_bounded() {
        for layout in [STEREO, MONO] {
            let sr = 48_000.0;
            let input = one_guitar_input(channels_of(layout), sr, 2.0);
            let frames = input[0].len();
            let input_peak = peak(&input);
            let params = SustainerParams::default();
            let out = render_plugin::<Sustainer>(&params, f64::from(sr), 32, layout, &input, frames, |index, _, p, _| {
                // Sweep Amount end to end every 64 blocks, jump it every 5th
                // block, flick the floor and the switch now and then.
                #[allow(clippy::cast_precision_loss)]
                let sweep = (index % 64) as f32 / 63.0;
                p.sustain_amount.set_value(if index % 5 == 0 { 1.0 - f64::from(sweep) } else { f64::from(sweep) });
                p.noise_floor.set_value(if index % 11 == 0 { -40.0 } else { -90.0 });
                p.sustain_enabled.set_value(index % 97 != 50);
            });
            let what = format!("layout={layout}");
            assert_finite(&out, &what);
            let p = peak(&out);
            assert!(p <= input_peak * (1.0 + 1e-5), "{what}: output peak {p} over input peak {input_peak}");
        }
    }

    /// `x` through a 4th-order high-pass at `freq` Hz (two RBJ biquads,
    /// Q = 1/√2), in `f64`.
    fn high_pass(x: &[f32], sample_rate: f32, freq: f32) -> Vec<f64> {
        let w = std::f64::consts::TAU * f64::from(freq) / f64::from(sample_rate);
        let (sin, cos) = w.sin_cos();
        let alpha = sin / std::f64::consts::SQRT_2;
        let a0 = 1.0 + alpha;
        let (b0, b1, b2) = ((1.0 + cos) / 2.0 / a0, -(1.0 + cos) / a0, (1.0 + cos) / 2.0 / a0);
        let (a1, a2) = (-2.0 * cos / a0, (1.0 - alpha) / a0);
        let mut y: Vec<f64> = x.iter().map(|&v| f64::from(v)).collect();
        for _ in 0..2 {
            let (mut x1, mut x2, mut y1, mut y2) = (0.0, 0.0, 0.0, 0.0);
            for v in &mut y {
                let o = b0 * *v + b1 * x1 + b2 * x2 - a1 * y1 - a2 * y2;
                x2 = x1;
                x1 = *v;
                y2 = y1;
                y1 = o;
                *v = o;
            }
        }
        y
    }

    /// Regression (listening report, 2026-11-23: still "a
    /// crackle/static click right at the start of a picked note" after the
    /// re-pick fix). A pick over a note the sustain is boosting took the
    /// boost away within the pick's first millisecond, in steps that follow
    /// the pick's waveform, and the output gained a burst above 2 kHz that
    /// the guitar never played: 19 to 25 dB more, relative to the output's
    /// peak, than the input holds there (an offline model of main). The
    /// look-ahead brings that fall forward and spreads it over 2 ms.
    ///
    /// Pure tones, so the guitar's own energy all sits below 500 Hz: a
    /// ringing note the sustain boosts and a new pick with a 1 ms onset.
    /// Above 2 kHz the input holds only the pick's onset; anything more the
    /// output holds there comes from how the gain moves.
    #[test]
    #[allow(clippy::cast_precision_loss, clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    fn repick_over_a_sustained_note_does_not_crackle() {
        use std::f32::consts::{PI, TAU};
        let peak_of = |x: &[f32]| x.iter().fold(0.0f32, |m, s| m.max(s.abs()));
        for sr in [44_100.0f32, 48_000.0] {
            let latency = latency_at(f64::from(sr));
            let (at, window, frames) = ((1.5 * sr) as usize, (0.03 * sr) as usize, (1.6 * sr) as usize);
            // Both notes fall 60 dB over 4 s.
            let decay = 1000.0f32.ln() / 4.0;
            // The output's energy above 2 kHz in the 30 ms from `from`, in
            // dB under its peak there.
            let hf_share = |y: &[f32], from: usize| {
                let hf = high_pass(y, sr, 2_000.0);
                let hf_peak = hf[from..from + window].iter().fold(0.0f64, |m, s| m.max(s.abs()));
                20.0 * (hf_peak / f64::from(peak_of(&y[from..from + window]))).log10()
            };
            for (ringing, picked) in [(110.0f32, 165.0f32), (82.41, 123.47), (196.0, 146.83), (330.0, 440.0)] {
                for level in [0.8f32, 0.3] {
                    let mut x: Vec<f32> = (0..frames)
                        .map(|i| {
                            let t = i as f32 / sr;
                            0.8 * (-decay * t).exp() * (TAU * ringing * t).sin()
                        })
                        .collect();
                    for (k, v) in x[at..].iter_mut().enumerate() {
                        let t = k as f32 / sr;
                        let onset = 0.5 - 0.5 * (PI * (t / 0.001).min(1.0)).cos();
                        *v += level * onset * (-decay * t).exp() * (TAU * picked * t).sin();
                    }
                    let bypass = hf_share(&x, at);
                    for amount in [0.5, 1.0] {
                        let what = format!("sr={sr} {ringing} Hz ringing, {picked} Hz picked at {level}, amount={amount}");
                        let params = SustainerParams::default();
                        params.sustain_amount.set_value(amount);
                        params.snap_smoothers();
                        let out = render_plugin::<Sustainer>(&params, f64::from(sr), 256, MONO, &[x.clone()], frames, |_, _, _, _| {});
                        let before = at - window..at;
                        let boost = rms(&out[0][before.start + latency..before.end + latency]) / rms(&x[before]);
                        assert!(boost > 2.0, "{what}: the ringing note was barely sustained (×{boost})");
                        let excess = hf_share(&out[0], at + latency) - bypass;
                        assert!(
                            excess <= 18.0,
                            "{what}: the output holds {excess:.1} dB more energy above 2 kHz after the pick than the guitar (a crackle)"
                        );
                    }
                }
            }
        }
    }

    // ── Harmony in the chain ───────────────────────────────────────

    /// A held G3 on every channel: one guitar into the rig.
    fn held_note(channels: usize, sample_rate: f32, seconds: f32) -> Vec<Vec<f32>> {
        vec![sine(196.0, 0.5, sample_rate, seconds); channels]
    }

    /// Sustain off and harmony on at full level, snapped.
    fn harmony_on_params() -> SustainerParams {
        let params = SustainerParams::default();
        params.sustain_enabled.set_value(false);
        params.harmony_enabled.set_value(true);
        params.harmony_level.set_value(1.0);
        params.snap_smoothers();
        params
    }

    fn render(params: &SustainerParams, sample_rate: f32, layout: usize, input: &[Vec<f32>]) -> Vec<Vec<f32>> {
        let frames = input[0].len();
        render_plugin::<Sustainer>(params, f64::from(sample_rate), 256, layout, input, frames, |_, _, _, _| {})
    }

    /// The fifth alone: `with` minus the same render with harmony off.
    fn fifth_only(with: &[Vec<f32>], without: &[Vec<f32>]) -> Vec<Vec<f32>> {
        with.iter()
            .zip(without)
            .map(|(a, b)| a.iter().zip(b).map(|(x, y)| x - y).collect())
            .collect()
    }

    fn energy(x: &[f32]) -> f64 {
        x.iter().map(|&v| f64::from(v) * f64::from(v)).sum()
    }

    #[test]
    fn harmony_off_by_default() {
        let params = SustainerParams::default();
        assert!(!params.harmony_enabled.value(), "a fresh instance has harmony off");
        assert!((params.harmony_level.value() - 0.5).abs() < 1e-6, "Harmony Level defaults to 50%");
        assert!(params.harmony_pan.value().abs() < 1e-6, "Harmony Pan defaults to the centre");
        assert_eq!(params.key.value(), Key::C);
        assert_eq!(params.scale.value(), Scale::Major);
        // Every voice is off in a fresh instance, at 50% Level.
        for (name, on, level) in [
            ("Third", &params.third_enabled, &params.third_level),
            ("Fourth", &params.fourth_enabled, &params.fourth_level),
            ("Seventh", &params.seventh_enabled, &params.seventh_level),
        ] {
            assert!(!on.value(), "{name} is on in a fresh instance");
            assert!((level.value() - 0.5).abs() < 1e-6, "{name} Level defaults to 50%");
        }
        // Off means untouched, whatever the other harmony controls say.
        for layout in [STEREO, MONO] {
            let input = one_guitar_input(channels_of(layout), 48_000.0, 1.0);
            let reference = render(&SustainerParams::default(), 48_000.0, layout, &input);
            let params = SustainerParams::default();
            params.third_level.set_value(1.0);
            params.fourth_level.set_value(1.0);
            params.seventh_level.set_value(1.0);
            params.harmony_level.set_value(1.0);
            params.harmony_pan.set_value(1.0);
            params.key.set_value(Key::B);
            params.scale.set_value(Scale::NaturalMinor);
            let out = render(&params, 48_000.0, layout, &input);
            assert!(out == reference, "layout {layout}: harmony off changed the sound");
        }
    }

    #[test]
    fn harmony_adds_the_fifth_to_the_guitar() {
        let sr = 48_000.0;
        for layout in [STEREO, MONO] {
            let input = held_note(channels_of(layout), sr, 1.0);
            let params = harmony_on_params();
            let on = render(&params, sr, layout, &input);
            params.harmony_enabled.set_value(false);
            let off = render(&params, sr, layout, &input);
            for (c, h) in fifth_only(&on, &off).iter().enumerate() {
                let from = 12_000;
                let line = strongest_line(&h[from..], sr, 250.0, 330.0);
                let want = 196.0 * 2.0f32.powf(7.0 / 12.0);
                let cents = 1200.0 * (line / want).log2();
                assert!(cents.abs() <= 5.0, "layout {layout} ch {c}: the fifth is at {line} Hz, want {want}");
                // At 100% Level the fifth is as loud as the guitar.
                let ratio = rms(&h[from..]) / rms(&input[c][from..]);
                assert!((0.9..=1.1).contains(&ratio), "layout {layout} ch {c}: level ×{ratio}");
            }
        }
    }

    #[test]
    fn harmony_level_zero_is_exactly_no_harmony() {
        for layout in [STEREO, MONO] {
            for block in [1usize, 64, 4096] {
                let input = one_guitar_input(channels_of(layout), 48_000.0, 1.0);
                let frames = input[0].len();
                // Sustain on (the default), so the fifth would be sustained.
                let params = SustainerParams::default();
                let off = render_plugin::<Sustainer>(&params, 48_000.0, block, layout, &input, frames, |_, _, _, _| {});
                params.harmony_enabled.set_value(true);
                params.harmony_level.set_value(0.0);
                params.harmony_pan.set_value(0.4);
                params.snap_smoothers();
                let out = render_plugin::<Sustainer>(&params, 48_000.0, block, layout, &input, frames, |_, _, _, _| {});
                assert!(out == off, "layout {layout} block {block}: Level 0 is not exactly no harmony");
            }
        }
    }

    #[test]
    fn harmony_pan_centre_is_unity() {
        // A guitar centred in a stereo rig hears the fifth at Harmony Level
        // on both sides, exactly as the mono layout sums it.
        let sr = 48_000.0;
        let params = harmony_on_params();
        let stereo_on = render(&params, sr, STEREO, &held_note(2, sr, 0.6));
        let mono_on = render(&params, sr, MONO, &held_note(1, sr, 0.6));
        params.harmony_enabled.set_value(false);
        let stereo = fifth_only(&stereo_on, &render(&params, sr, STEREO, &held_note(2, sr, 0.6)));
        let mono = fifth_only(&mono_on, &render(&params, sr, MONO, &held_note(1, sr, 0.6)));
        assert!(energy(&mono[0]) > 1.0, "no fifth");
        for (c, side) in stereo.iter().enumerate() {
            for (i, (s, m)) in side.iter().zip(&mono[0]).enumerate() {
                assert!((s - m).abs() <= 1e-6, "ch {c} sample {i}: {s} at the centre vs {m} in mono");
            }
        }
    }

    /// The fifth alone on each stereo channel at Harmony Pan `pan`.
    fn panned_fifth(pan: f64, sample_rate: f32, input: &[Vec<f32>]) -> Vec<Vec<f32>> {
        let params = harmony_on_params();
        params.harmony_pan.set_value(pan);
        params.snap_smoothers();
        let on = render(&params, sample_rate, STEREO, input);
        params.harmony_enabled.set_value(false);
        fifth_only(&on, &render(&params, sample_rate, STEREO, input))
    }

    #[test]
    fn harmony_pan_constant_power() {
        let sr = 48_000.0;
        let input = held_note(2, sr, 0.6);
        let centre = panned_fifth(0.0, sr, &input);
        let power = energy(&centre[0]) + energy(&centre[1]);
        let mut last_left = f64::INFINITY;
        for pan in [-1.0, -0.6, -0.2, 0.0, 0.35, 0.8, 1.0] {
            let h = panned_fifth(pan, sr, &input);
            let (l, r) = (energy(&h[0]), energy(&h[1]));
            assert!(((l + r) / power - 1.0).abs() < 1e-4, "pan {pan}: L²+R² is {} of the centre's", (l + r) / power);
            assert!(l <= last_left * (1.0 + 1e-9), "pan {pan}: the fifth moved left as pan rose");
            last_left = l;
            if pan == -1.0 {
                assert_eq!(r, 0.0, "hard left leaves the right side without the fifth");
            }
            if pan == 1.0 {
                assert_eq!(l, 0.0, "hard right leaves the left side without the fifth");
            }
        }
    }

    #[test]
    fn harmony_pan_moves_only_the_fifth() {
        let sr = 48_000.0;
        // A different part on each side, so a moved guitar would show.
        let input = guitar_input(2, sr, 0.6);
        let params = harmony_on_params();
        params.harmony_enabled.set_value(false);
        let off = render(&params, sr, STEREO, &input);
        params.mix.set_value(0.0);
        params.snap_smoothers();
        let dry_off = render(&params, sr, STEREO, &input);
        let centre = panned_fifth(0.0, sr, &input);
        for pan in [-1.0, -0.5, 0.0, 0.5, 1.0] {
            // Fully dry: the guitar is bit-identical at any pan.
            params.harmony_enabled.set_value(true);
            params.harmony_pan.set_value(pan);
            params.mix.set_value(0.0);
            params.snap_smoothers();
            assert!(render(&params, sr, STEREO, &input) == dry_off, "pan {pan}: the dry guitar changed");
            // Fully wet: the guitar is where it was, and only the fifth moved.
            params.mix.set_value(1.0);
            params.snap_smoothers();
            let on = render(&params, sr, STEREO, &input);
            #[allow(clippy::cast_possible_truncation)]
            let (gl, gr) = pan_gains(pan as f32);
            for (c, g) in [(0, gl), (1, gr)] {
                for i in 0..on[c].len() {
                    let expected = off[c][i] + g * centre[c][i];
                    assert!(
                        (on[c][i] - expected).abs() <= 1e-5,
                        "pan {pan} ch {c} sample {i}: {} vs guitar + panned fifth {expected}",
                        on[c][i]
                    );
                }
            }
        }
    }

    #[test]
    fn mono_layout_ignores_pan() {
        let sr = 48_000.0;
        let input = held_note(1, sr, 0.6);
        let params = harmony_on_params();
        let centre = render(&params, sr, MONO, &input);
        for pan in [-1.0, -0.3, 0.7, 1.0] {
            params.harmony_pan.set_value(pan);
            params.snap_smoothers();
            assert!(render(&params, sr, MONO, &input) == centre, "pan {pan} changed the mono output");
        }
    }

    #[test]
    fn dry_path_still_only_the_look_ahead_late() {
        for layout in [STEREO, MONO] {
            let params = harmony_on_params();
            let latency = latency_at(48_000.0);
            let frames = 2048;
            let at = 300;
            let mut impulse = vec![0.0f32; frames];
            impulse[at] = 1.0;
            let input = vec![impulse; channels_of(layout)];
            for mix in [0.0, 1.0] {
                params.mix.set_value(mix);
                params.snap_smoothers();
                let out = render_plugin::<Sustainer>(&params, 48_000.0, 64, layout, &input, frames, |_, _, _, _| {});
                let at = at + latency;
                for (c, ch) in out.iter().enumerate() {
                    assert!(ch[..at].iter().all(|&s| s == 0.0), "layout {layout} mix {mix} ch {c}: output before the impulse");
                    assert!((ch[at] - 1.0).abs() < 1e-6, "layout {layout} mix {mix} ch {c}: impulse level {}", ch[at]);
                    let later = ch[at + 1..].iter().fold(0.0f32, |m, s| m.max(s.abs()));
                    assert!(later < 1.0, "layout {layout} mix {mix} ch {c}: a louder copy came later ({later})");
                }
            }
        }
    }

    #[test]
    fn harmony_bounded() {
        // Peak ≤ (1 + √2·Level) × input peak × Output, with sustain on at
        // full amount: one plucked guitar, then a held note, into the rig.
        let sr = 48_000.0;
        let mut input = one_guitar_input(2, sr, 1.5);
        for (c, ch) in input.iter_mut().enumerate() {
            #[allow(clippy::cast_precision_loss)]
            let level = 1.0 - 0.4 * c as f32;
            ch.extend(sine(146.83, 0.9 * level, sr, 0.5));
        }
        let input_peak = peak(&input);
        for level in [0.5, 1.0] {
            for pan in [-1.0, 0.0, 0.4, 1.0] {
                for layout in [STEREO, MONO] {
                    let params = SustainerParams::default();
                    params.harmony_enabled.set_value(true);
                    params.harmony_level.set_value(level);
                    params.harmony_pan.set_value(pan);
                    params.output_gain.set_value(2.0);
                    params.sustain_amount.set_value(1.0);
                    params.snap_smoothers();
                    let out = render(&params, sr, layout, &input[..channels_of(layout)]);
                    let what = format!("level {level} pan {pan} layout {layout}");
                    assert_finite(&out, &what);
                    #[allow(clippy::cast_possible_truncation)]
                    let bound = (1.0 + std::f32::consts::SQRT_2 * level as f32) * input_peak * 2.0;
                    let p = peak(&out);
                    assert!(p <= bound * (1.0 + 1e-5), "{what}: peak {p} over {bound}");
                }
            }
        }
    }

    #[test]
    fn harmony_renders_across_sample_rates_and_block_sizes() {
        for sr in [44_100.0, 48_000.0, 96_000.0, 192_000.0] {
            for layout in [STEREO, MONO] {
                #[allow(clippy::cast_possible_truncation)]
                let input = one_guitar_input(channels_of(layout), sr as f32, 0.5);
                let frames = input[0].len();
                let input_peak = peak(&input);
                let mut reference: Option<Vec<Vec<f32>>> = None;
                for block in [1usize, 64, 512, 4096] {
                    let params = SustainerParams::default();
                    params.harmony_enabled.set_value(true);
                    params.harmony_pan.set_value(0.3);
                    params.key.set_value(Key::A);
                    params.snap_smoothers();
                    let out = render_plugin::<Sustainer>(&params, sr, block, layout, &input, frames, |_, _, _, _| {});
                    let what = format!("sr={sr} block={block} layout={layout}");
                    assert_finite(&out, &what);
                    let p = peak(&out);
                    let bound = (1.0 + std::f32::consts::SQRT_2 * 0.5) * input_peak;
                    assert!(p <= bound * (1.0 + 1e-5), "{what}: output peak {p} over {bound}");
                    // The harmony runs per sample, so the block size never matters.
                    match &reference {
                        None => reference = Some(out),
                        Some(r) => assert!(*r == out, "{what}: output depends on the block size"),
                    }
                }
                // And the fifth is there.
                params_off_differs(sr, layout, &input, reference.as_ref().unwrap());
            }
        }
    }

    fn params_off_differs(sample_rate: f64, layout: usize, input: &[Vec<f32>], on: &[Vec<f32>]) {
        let frames = input[0].len();
        let off = render_plugin::<Sustainer>(&SustainerParams::default(), sample_rate, 512, layout, input, frames, |_, _, _, _| {});
        let h = fifth_only(on, &off);
        assert!(rms(&h[0]) > 0.1 * rms(&input[0]), "sr={sample_rate} layout {layout}: no fifth");
    }

    #[test]
    fn harmony_fast_automation_stays_finite_and_bounded() {
        for layout in [STEREO, MONO] {
            let sr = 48_000.0;
            let channels = channels_of(layout);
            let mut input = one_guitar_input(channels, sr, 1.5);
            for (c, ch) in input.iter_mut().enumerate() {
                for (s, n) in ch.iter_mut().zip(noise_floor(-40.0, sr, 1.5, 7 + c as u32)) {
                    *s += n;
                }
            }
            let frames = input[0].len();
            let input_peak = peak(&input);
            let params = SustainerParams::default();
            let out = render_plugin::<Sustainer>(&params, f64::from(sr), 32, layout, &input, frames, |index, _, p, _| {
                // Switch, jump and sweep every harmony control, block by block.
                p.harmony_enabled.set_value(index % 13 != 6);
                p.harmony_level.set_value(if index % 2 == 0 { 1.0 } else { 0.0 });
                #[allow(clippy::cast_precision_loss)]
                let sweep = (index % 40) as f64 / 19.5 - 1.0;
                p.harmony_pan.set_value(if index % 5 == 0 { -sweep } else { sweep });
                p.key.set_value(Key::from_index(index % 12));
                p.scale.set_value(Scale::from_index(index / 3 % 2));
                p.sustain_enabled.set_value(index % 17 != 0);
                p.sustain_amount.set_value(if index % 3 == 1 { 1.0 } else { 0.3 });
            });
            let what = format!("layout={layout}");
            assert_finite(&out, &what);
            let p = peak(&out);
            let bound = (1.0 + std::f32::consts::SQRT_2) * input_peak;
            assert!(p <= bound * (1.0 + 1e-5), "{what}: output peak {p} over {bound}");
        }
    }

    #[test]
    fn harmony_switch_fades_in_and_out() {
        // Turning Harmony on or off mid-note fades the fifth over 10 ms, so
        // the switch never clicks, at whatever phase of the note it lands.
        // (A voice that started on a silent line swept from silence into the
        // guitar and clicked at some phases only.)
        let sr = 48_000.0;
        let input = held_note(1, sr, 1.0);
        let frames = input[0].len();
        let params = harmony_on_params();
        let switch = |on: bool, at: usize| {
            render_plugin::<Sustainer>(&params, f64::from(sr), 64, MONO, &input, frames, |_, start, p, _| {
                p.harmony_enabled.set_value(if start < at { on } else { !on });
            })
        };
        let steady_step = std::f32::consts::TAU * 293.66 * 0.5 / sr + std::f32::consts::TAU * 196.0 * 0.5 / sr;
        // Eight switch points a block apart span two periods of the 196 Hz note.
        for at in (0..8).map(|k| 24_000 + 64 * k) {
            for on_first in [true, false] {
                let out = switch(on_first, at);
                let step = out[0][4_800..].windows(2).fold(0.0f32, |m, w| m.max((w[1] - w[0]).abs()));
                assert!(step <= 1.2 * steady_step, "at {at} on first {on_first}: step {step} vs {steady_step}");
            }
        }
        // Once off, the guitar is untouched again (the look-ahead late).
        let out = switch(true, 24_000);
        let latency = latency_at(f64::from(sr));
        let tail = 24_000 + 960..frames;
        assert!(
            out[0][tail.clone()] == input[0][tail.start - latency..tail.end - latency],
            "the guitar is not untouched after switching off"
        );
    }

    // ── Harmony voices in the chain (Phase 1b) ─────────────────────

    /// `interval`'s on/off and level parameters.
    fn voice_params(params: &SustainerParams, interval: Interval) -> (&BoolParam, &FloatParam) {
        match interval {
            Interval::Third => (&params.third_enabled, &params.third_level),
            Interval::Fourth => (&params.fourth_enabled, &params.fourth_level),
            Interval::Fifth => (&params.harmony_enabled, &params.harmony_level),
            Interval::Seventh => (&params.seventh_enabled, &params.seventh_level),
        }
    }

    /// Sustain off and every voice on at `level`, snapped.
    fn all_voices_params(level: f64) -> SustainerParams {
        let params = SustainerParams::default();
        params.sustain_enabled.set_value(false);
        for interval in Interval::ALL {
            let (on, lvl) = voice_params(&params, interval);
            on.set_value(true);
            lvl.set_value(level);
        }
        params.snap_smoothers();
        params
    }

    #[test]
    fn voice_params_are_in_voice_slots() {
        // The plugin's on/off and level of each slot are that voice's.
        let params = SustainerParams::default();
        for interval in Interval::ALL {
            let (on, level) = voice_params(&params, interval);
            on.set_value(true);
            level.set_value(0.25);
            params.snap_smoothers();
            let mut want_on = [false; VOICES];
            want_on[slot(interval)] = true;
            assert_eq!(params.voices_on(), want_on, "{interval:?}");
            let levels = params.read_voice_levels();
            assert!((levels[slot(interval)] - 0.25).abs() < 1e-6, "{interval:?}: {levels:?}");
            on.set_value(false);
            level.set_value(0.5);
            params.snap_smoothers();
        }
    }

    /// PR A's chain with Harmony on: the chain as it was before the voices,
    /// verbatim but for its harmony stage, which is PR A's own
    /// (`SingleVoiceHarmony`), and the sustain's look-ahead, added since.
    /// `params` is read exactly as the plugin reads it, from its own
    /// smoothers, with no automation.
    fn single_voice_chain(params: &SustainerParams, sample_rate: f32, input: &[Vec<f32>]) -> Vec<Vec<f32>> {
        let channels = input.len();
        let frames = input[0].len();
        params.set_sample_rate(f64::from(sample_rate));
        let mut sustain = Sustain::new(sample_rate);
        sustain.set_sample_rate(sample_rate);
        let mut look_ahead = LookAhead::new(sample_rate);
        let latency = look_ahead.latency();
        let mut delay = vec![vec![0.0f32; latency]; 2];
        let mut pos = 0;
        let mut fifth = SingleVoiceHarmony::new(sample_rate);
        fifth.set_sample_rate(sample_rate);
        fifth.reset();
        let step = harmony_step(sample_rate);
        let mut gain = 0.0f32;
        let sustain_on = params.sustain_enabled.value();
        let key = params.key.value();
        let scale = params.scale.value();
        let mut out = vec![vec![0.0f32; frames]; channels];
        for s in 0..frames {
            let input_gain = params.input_gain.read();
            let mut now = [0.0f32; 2];
            for (c, sample) in now.iter_mut().enumerate().take(channels) {
                *sample = input[c][s] * input_gain;
            }
            let mut samples = [0.0f32; 2];
            for (c, sample) in samples.iter_mut().enumerate().take(channels) {
                *sample = delay[c][pos];
                delay[c][pos] = now[c];
            }
            pos = (pos + 1) % latency;
            let dry = samples;
            let sustain_amount = params.sustain_amount.read();
            let noise_floor = params.noise_floor.read();
            if sustain_on {
                let mono = if channels == 2 {
                    0.5 * (now[0] + now[1])
                } else {
                    now[0]
                };
                let _ = sustain.next_gain(mono, sustain_amount, noise_floor);
                let g = look_ahead.next_gain(sustain.gain_db());
                for sample in samples.iter_mut().take(channels) {
                    *sample *= g;
                }
            }
            let harmony_level = params.harmony_level.read();
            let harmony_pan = params.harmony_pan.read();
            gain = (gain + step).min(1.0);
            let (detect, x) = if channels == 2 {
                (0.5 * (dry[0] + dry[1]), 0.5 * (samples[0] + samples[1]))
            } else {
                (dry[0], samples[0])
            };
            let f = fifth.process(detect, x, key, scale) * harmony_level * gain;
            if channels == 2 {
                let (left, right) = pan_gains(harmony_pan);
                samples[0] += f * left;
                samples[1] += f * right;
            } else {
                samples[0] += f;
            }
            let mix = params.mix.read();
            let output_gain = params.output_gain.read();
            for c in 0..channels {
                let o = dry[c] * (1.0 - mix) + samples[c] * mix;
                out[c][s] = o * output_gain;
            }
        }
        out
    }

    #[test]
    fn only_the_fifth_on_is_the_single_voice_chain() {
        // With only the fifth on, Sustainer gives PR A's output sample for
        // sample: plucks across the neck, a bend, a chord and a re-pick over
        // a ringing note, with sustain on and off, in both layouts.
        let sr = 48_000.0f32;
        let mut guitar = Vec::new();
        for (f, seed) in [(82.41, 1), (146.83, 2), (246.94, 3)] {
            guitar.extend(karplus_strong(f, 0.8, sr, 0.5, seed));
        }
        guitar.extend(bend(196.0, 220.0, 0.6, sr, 0.8, 0.2, 0.2));
        guitar.extend(open_chord(0.8, sr, 0.5, 4));
        let mut repick = decaying_harmonic(261.63, 0.2, 3, 3.0, sr, 0.8);
        let picked = decaying_harmonic(246.94, 0.8, 3, 3.0, sr, 0.5);
        for (r, &v) in repick[16_800..].iter_mut().zip(&picked) {
            *r += v;
        }
        guitar.extend(repick);
        let make = |sustain: bool, pan: f64, level: f64| {
            let p = SustainerParams::default();
            p.sustain_enabled.set_value(sustain);
            p.harmony_enabled.set_value(true);
            p.harmony_level.set_value(level);
            p.harmony_pan.set_value(pan);
            p.key.set_value(Key::A);
            p.scale.set_value(Scale::NaturalMinor);
            p.input_gain.set_value(1.1);
            p.mix.set_value(0.8);
            p.output_gain.set_value(1.3);
            p.snap_smoothers();
            p
        };
        for layout in [STEREO, MONO] {
            #[allow(clippy::cast_precision_loss)]
            let input: Vec<Vec<f32>> = (0..channels_of(layout))
                .map(|c| {
                    let level = 1.0 - 0.4 * c as f32;
                    guitar.iter().map(|s| s * level).collect()
                })
                .collect();
            let frames = input[0].len();
            for (sustain, pan, level) in [(true, 0.0, 0.5), (true, 0.4, 1.0), (false, -0.7, 0.8)] {
                let want = single_voice_chain(&make(sustain, pan, level), sr, &input);
                for block in [64usize, 256] {
                    let params = make(sustain, pan, level);
                    let out = render_plugin::<Sustainer>(&params, f64::from(sr), block, layout, &input, frames, |_, _, _, _| {});
                    for (c, (o, w)) in out.iter().zip(&want).enumerate() {
                        if let Some(i) = o.iter().zip(w).position(|(a, b)| a != b) {
                            panic!(
                                "layout {layout} sustain {sustain} pan {pan} level {level} block {block} ch {c} sample {i}: {} vs PR A's {}",
                                o[i], w[i]
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn each_voice_level_zero_is_exactly_no_harmony() {
        for interval in [Interval::Third, Interval::Fourth, Interval::Seventh] {
            for layout in [STEREO, MONO] {
                let input = one_guitar_input(channels_of(layout), 48_000.0, 1.0);
                // Sustain on (the default), so the voice would be sustained.
                let params = SustainerParams::default();
                let off = render(&params, 48_000.0, layout, &input);
                let (on, level) = voice_params(&params, interval);
                on.set_value(true);
                level.set_value(0.0);
                params.harmony_pan.set_value(0.4);
                params.snap_smoothers();
                assert!(render(&params, 48_000.0, layout, &input) == off, "{interval:?} layout {layout}: Level 0 is not exactly no harmony");
                // Beside the fifth, a voice at Level 0 leaves the fifth alone.
                params.harmony_enabled.set_value(true);
                params.harmony_level.set_value(1.0);
                params.snap_smoothers();
                let with = render(&params, 48_000.0, layout, &input);
                on.set_value(false);
                let fifth_alone = render(&params, 48_000.0, layout, &input);
                assert!(with == fifth_alone, "{interval:?} layout {layout}: Level 0 changed the fifth");
            }
        }
    }

    #[test]
    fn each_voice_adds_its_interval_to_the_guitar() {
        // A held G3 in C major: the 3rd is B3 (+4), the 4th C4 (+5) and the
        // 7th F4 (+10), each as loud as the guitar at 100% Level.
        let sr = 48_000.0;
        for (interval, semis) in [(Interval::Third, 4.0f32), (Interval::Fourth, 5.0), (Interval::Seventh, 10.0)] {
            for layout in [STEREO, MONO] {
                let input = held_note(channels_of(layout), sr, 1.0);
                let params = SustainerParams::default();
                params.sustain_enabled.set_value(false);
                let off = render(&params, sr, layout, &input);
                let (on, level) = voice_params(&params, interval);
                on.set_value(true);
                level.set_value(1.0);
                params.snap_smoothers();
                let with = render(&params, sr, layout, &input);
                let want = 196.0 * (semis / 12.0).exp2();
                for (c, h) in fifth_only(&with, &off).iter().enumerate() {
                    let from = 12_000;
                    let line = strongest_line(&h[from..], sr, 0.9 * want, 1.1 * want);
                    let cents = 1200.0 * (line / want).log2();
                    assert!(cents.abs() <= 5.0, "{interval:?} layout {layout} ch {c}: {line} Hz, want {want}");
                    let ratio = rms(&h[from..]) / rms(&input[c][from..]);
                    assert!((0.9..=1.1).contains(&ratio), "{interval:?} layout {layout} ch {c}: level ×{ratio}");
                }
            }
        }
    }

    #[test]
    fn voice_switch_fades_in_and_out() {
        // With the fifth on throughout, turning a voice on or off mid-note
        // fades it over 10 ms, so the switch never clicks; a voice joining
        // the running fifth starts at the note; and once a voice is off, the
        // fifth is exactly what it is alone.
        let sr = 48_000.0;
        let input = held_note(1, sr, 1.0);
        let frames = input[0].len();
        let alone = render(&harmony_on_params(), sr, MONO, &input);
        for (interval, f) in [(Interval::Third, 246.94f32), (Interval::Fourth, 261.63), (Interval::Seventh, 349.23)] {
            let params = harmony_on_params();
            voice_params(&params, interval).1.set_value(1.0);
            params.snap_smoothers();
            let switch = |on: bool| {
                render_plugin::<Sustainer>(&params, f64::from(sr), 64, MONO, &input, frames, |_, start, p, _| {
                    voice_params(p, interval).0.set_value(if start < 24_000 { on } else { !on });
                })
            };
            let steady_step = std::f32::consts::TAU * (f + 293.66 + 196.0) * 0.5 / sr;
            for on_first in [true, false] {
                let out = switch(on_first);
                let step = out[0][4_800..].windows(2).fold(0.0f32, |m, w| m.max((w[1] - w[0]).abs()));
                assert!(step <= 1.2 * steady_step, "{interval:?} on first {on_first}: step {step} vs {steady_step}");
            }
            // Joining: the voice sounds at its interval.
            let joined = switch(false);
            let voice: Vec<f32> = joined[0].iter().zip(&alone[0]).map(|(a, b)| a - b).collect();
            let line = strongest_line(&voice[28_800..], sr, 0.9 * f, 1.1 * f);
            assert!((1200.0 * (line / f).log2()).abs() <= 5.0, "{interval:?}: joined at {line} Hz, want {f}");
            assert!(voice[..24_000].iter().all(|&v| v == 0.0), "{interval:?}: the voice sounded before it was on");
            // Leaving: the fifth alone again.
            let out = switch(true);
            let tail = 24_000 + 960..frames;
            assert!(out[0][tail.clone()] == alone[0][tail], "{interval:?}: the fifth is not itself after the voice left");
        }
    }

    #[test]
    fn harmony_pan_places_every_voice() {
        // All four voices are summed and placed together: at any pan each
        // side is the guitar plus that side's pan gain times the centred
        // voices, and the voices' L² + R² stays the centre's.
        let sr = 48_000.0;
        let input = guitar_input(2, sr, 0.6);
        let params = all_voices_params(0.6);
        let off = {
            let p = all_voices_params(0.6);
            for interval in Interval::ALL {
                voice_params(&p, interval).0.set_value(false);
            }
            render(&p, sr, STEREO, &input)
        };
        let centre = fifth_only(&render(&params, sr, STEREO, &input), &off);
        let power = energy(&centre[0]) + energy(&centre[1]);
        assert!(power > 1.0, "no voices");
        for pan in [-1.0, -0.4, 0.3, 1.0] {
            params.harmony_pan.set_value(pan);
            params.snap_smoothers();
            let on = render(&params, sr, STEREO, &input);
            #[allow(clippy::cast_possible_truncation)]
            let (gl, gr) = pan_gains(pan as f32);
            for (c, g) in [(0, gl), (1, gr)] {
                for i in 0..on[c].len() {
                    let expected = off[c][i] + g * centre[c][i];
                    assert!(
                        (on[c][i] - expected).abs() <= 1e-5,
                        "pan {pan} ch {c} sample {i}: {} vs guitar + panned voices {expected}",
                        on[c][i]
                    );
                }
            }
            let h = fifth_only(&on, &off);
            let ratio = (energy(&h[0]) + energy(&h[1])) / power;
            assert!((ratio - 1.0).abs() < 1e-3, "pan {pan}: L²+R² is {ratio} of the centre's");
        }
    }

    #[test]
    fn all_voices_render_across_sample_rates_and_block_sizes() {
        // All four on at 50%: finite, bounded by the sum of the levels, and
        // the same at every block size.
        for sr in [44_100.0, 48_000.0, 96_000.0, 192_000.0] {
            for layout in [STEREO, MONO] {
                #[allow(clippy::cast_possible_truncation)]
                let input = one_guitar_input(channels_of(layout), sr as f32, 0.5);
                let frames = input[0].len();
                let input_peak = peak(&input);
                let mut reference: Option<Vec<Vec<f32>>> = None;
                for block in [1usize, 64, 512, 4096] {
                    let params = SustainerParams::default();
                    for interval in Interval::ALL {
                        voice_params(&params, interval).0.set_value(true);
                    }
                    params.harmony_pan.set_value(-0.3);
                    params.key.set_value(Key::A);
                    params.snap_smoothers();
                    let out = render_plugin::<Sustainer>(&params, sr, block, layout, &input, frames, |_, _, _, _| {});
                    let what = format!("sr={sr} block={block} layout={layout}");
                    assert_finite(&out, &what);
                    let bound = (1.0 + std::f32::consts::SQRT_2 * 4.0 * 0.5) * input_peak;
                    let p = peak(&out);
                    assert!(p <= bound * (1.0 + 1e-5), "{what}: output peak {p} over {bound}");
                    match &reference {
                        None => reference = Some(out),
                        Some(r) => assert!(*r == out, "{what}: output depends on the block size"),
                    }
                }
            }
        }
    }

    #[test]
    fn voices_fast_automation_stays_finite_and_bounded() {
        for layout in [STEREO, MONO] {
            let sr = 48_000.0;
            let channels = channels_of(layout);
            let mut input = one_guitar_input(channels, sr, 1.5);
            for (c, ch) in input.iter_mut().enumerate() {
                for (s, n) in ch.iter_mut().zip(noise_floor(-40.0, sr, 1.5, 9 + c as u32)) {
                    *s += n;
                }
            }
            let frames = input[0].len();
            let input_peak = peak(&input);
            let params = SustainerParams::default();
            let out = render_plugin::<Sustainer>(&params, f64::from(sr), 32, layout, &input, frames, |index, _, p, _| {
                // Switch and jump every voice, block by block, out of step.
                for (v, interval) in Interval::ALL.into_iter().enumerate() {
                    let (on, level) = voice_params(p, interval);
                    on.set_value((index + 3 * v) % (7 + v) != 0);
                    level.set_value(if (index + v) % 2 == 0 { 1.0 } else { 0.0 });
                }
                #[allow(clippy::cast_precision_loss)]
                let sweep = (index % 40) as f64 / 19.5 - 1.0;
                p.harmony_pan.set_value(if index % 5 == 0 { -sweep } else { sweep });
                p.key.set_value(Key::from_index(index % 12));
                p.scale.set_value(Scale::from_index(index / 3 % 2));
                p.sustain_enabled.set_value(index % 17 != 0);
                p.sustain_amount.set_value(if index % 3 == 1 { 1.0 } else { 0.3 });
            });
            let what = format!("layout={layout}");
            assert_finite(&out, &what);
            let p = peak(&out);
            let bound = (1.0 + std::f32::consts::SQRT_2 * 4.0) * input_peak;
            assert!(p <= bound * (1.0 + 1e-5), "{what}: output peak {p} over {bound}");
        }
    }

    /// Samples the pitch tracker heard while `voices` were on for a second of
    /// guitar, run block by block as a host would.
    fn tracker_work(voices: &[Interval]) -> (u64, usize) {
        let sr = 48_000.0f64;
        let block = 256;
        let params = SustainerParams::default();
        for &interval in voices {
            voice_params(&params, interval).0.set_value(true);
        }
        params.set_sample_rate(sr);
        let mut state = Sustainer::init(&params, sr);
        let config = AudioConfig::new(sr, block).with_channels(2, 2);
        Sustainer::reset(&mut state, &params, &config);
        #[allow(clippy::cast_possible_truncation)]
        let input = guitar_input(2, sr as f32, 1.0);
        let frames = input[0].len();
        let mut out = vec![vec![0.0f32; frames]; 2];
        let mut start = 0;
        while start < frames {
            let len = block.min(frames - start);
            let in_refs: Vec<&[f32]> = input.iter().map(|c| &c[start..start + len]).collect();
            let mut out_refs: Vec<&mut [f32]> = out.iter_mut().map(|c| &mut c[start..start + len]).collect();
            let mut buffer = AudioBuffer::from_slices_checked(&in_refs, &mut out_refs, len);
            let mut ctx = ProcessContext::new(sr, len);
            let _ = Sustainer::process(&mut state, &params, &mut buffer, &mut ctx);
            start += len;
        }
        (state.harmony.tracker_samples(), frames)
    }

    #[test]
    fn tracker_work_with_four_voices_equals_one() {
        let (one, frames) = tracker_work(&[Interval::Fifth]);
        assert_eq!(one, frames as u64, "the tracker hears each sample once");
        let (four, _) = tracker_work(&Interval::ALL);
        assert_eq!(four, one, "four voices did more tracker work than one");
        let (third, _) = tracker_work(&[Interval::Third]);
        assert_eq!(third, one, "the 3rd alone did different tracker work");
        let (none, _) = tracker_work(&[]);
        assert_eq!(none, 0, "the tracker ran with every voice off");
    }

    // ── Plugin contract (aura_test) ────────────────────────────────

    #[test]
    fn plugin_state_round_trip() {
        aura_test::assert_state_round_trip::<Sustainer>();
    }

    #[test]
    fn plugin_corrupt_state_no_crash() {
        aura_test::assert_corrupt_state_no_crash::<Sustainer>();
    }

    #[test]
    fn plugin_empty_state_no_crash() {
        aura_test::assert_empty_state_no_crash::<Sustainer>();
    }

    #[test]
    fn plugin_no_duplicate_param_ids() {
        aura_test::assert_no_duplicate_param_ids::<Sustainer>();
    }

    #[test]
    fn plugin_param_defaults_match() {
        aura_test::assert_param_defaults_match::<Sustainer>();
    }

    // ── Parameter-ID contract ──────────────────────────────────────

    /// The shape of a parameter as saved projects and automation see it.
    #[derive(Debug, PartialEq)]
    enum Shape {
        Linear(f64, f64),
        Log(f64, f64),
        Int(i64, i64),
        Bool,
        Choice(&'static [&'static str]),
    }

    use Shape::{Bool, Choice, Int, Linear, Log};

    /// Every current parameter: (id, name, shape, default). Saved projects
    /// and automation lanes depend on this table. Changing a row, or
    /// reusing a retired ID, must not happen without a reviewed decision.
    /// Changes that retire IDs move them from here to `RETIRED_PARAM_IDS`.
    const PARAM_ID_CONTRACT: &[(u32, &str, Shape, f64)] = &[
        (14, "Input", Linear(0.0, 2.0), 1.0),
        (15, "Output", Linear(0.0, 2.0), 1.0),
        (16, "Mix", Linear(0.0, 1.0), 1.0),
        (47, "Sustain", Bool, 1.0),
        (48, "Sustain Amount", Linear(0.0, 1.0), 0.5),
        (49, "Noise Floor", Linear(-90.0, -40.0), -66.0),
        (50, "Harmony", Bool, 0.0),
        (51, "Harmony Level", Linear(0.0, 1.0), 0.5),
        (52, "Harmony Pan", Linear(-1.0, 1.0), 0.0),
        (
            53,
            "Key",
            Choice(&["C", "C♯/D♭", "D", "E♭", "E", "F", "F♯/G♭", "G", "A♭", "A", "B♭", "B"]),
            0.0,
        ),
        (54, "Scale", Choice(&["Major", "Natural Minor"]), 0.0),
        (55, "Third", Bool, 0.0),
        (56, "Third Level", Linear(0.0, 1.0), 0.5),
        (57, "Fourth", Bool, 0.0),
        (58, "Fourth Level", Linear(0.0, 1.0), 0.5),
        (59, "Seventh", Bool, 0.0),
        (60, "Seventh Level", Linear(0.0, 1.0), 0.5),
    ];

    /// IDs that are retired for good: they must never come back, so an old
    /// project can never set a new control to a stale value.
    ///
    /// - 1–13: synth (Waveform, Level, Octave, Tune, Attack, Release, Cutoff,
    ///   Resonance, Env Amount, Filter Attack/Decay/Sustain/Release)
    /// - 17, 19: Sync, Division (the granular engine's tempo sync)
    /// - 18: Beats (read only by the buffer effect)
    /// - 20–25: buffer effect
    /// - 26–36: granular engine (Granular Engine, Freeze, Grain Size,
    ///   Density, Position, LFO Rate, LFO Depth, LFO Direction, Pitch,
    ///   Pitch Random, Pan Spread)
    /// - 37–40: bitcrusher
    /// - 41–46: spectral processor
    const RETIRED_PARAM_IDS: &[u32] = &[
        1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 17, 18, 19, 20, 21, 22, 23, 24, 25, 26, 27, 28,
        29, 30, 31, 32, 33, 34, 35, 36, 37, 38, 39, 40, 41, 42, 43, 44, 45, 46,
    ];

    /// Option names, in saved order, of the choice parameter with this ID.
    fn choice_names(id: u32) -> &'static [&'static str] {
        match id {
            53 => <Key as ParamEnum>::variant_names(),
            54 => <Scale as ParamEnum>::variant_names(),
            _ => panic!("param {id} is a choice the contract test does not know; add it to choice_names"),
        }
    }

    fn shape_of(info: &ParamInfo) -> Shape {
        match (info.kind, info.range) {
            (ParamValueKind::Bool, ParamRange::Discrete { min: 0, max: 1 }) => Bool,
            (ParamValueKind::Enum, ParamRange::Enum { count }) => {
                let names = choice_names(info.id);
                assert_eq!(
                    names.len(),
                    count,
                    "param {} ({}): option count does not match its range",
                    info.id,
                    info.name
                );
                Choice(names)
            }
            (ParamValueKind::Int, ParamRange::Discrete { min, max }) => Int(min, max),
            (ParamValueKind::Float, ParamRange::Linear { min, max }) => Linear(min, max),
            (ParamValueKind::Float, ParamRange::Logarithmic { min, max }) => Log(min, max),
            (kind, range) => panic!(
                "param {} ({}): kind {kind:?} with range {range:?} is not covered by the contract test",
                info.id, info.name
            ),
        }
    }

    #[test]
    fn param_id_contract() {
        let infos = SustainerParams::default().param_infos();

        let mut actual_ids: Vec<u32> = infos.iter().map(|pi| pi.id).collect();
        actual_ids.sort_unstable();
        let mut contract_ids: Vec<u32> = PARAM_ID_CONTRACT.iter().map(|row| row.0).collect();
        contract_ids.sort_unstable();
        assert_eq!(
            actual_ids, contract_ids,
            "the plugin's parameter IDs differ from the contract table"
        );

        for (id, name, shape, default) in PARAM_ID_CONTRACT {
            let info = infos
                .iter()
                .find(|pi| pi.id == *id)
                .unwrap_or_else(|| panic!("param {id} ({name}) is missing"));
            assert_eq!(info.name, *name, "param {id}: name changed");
            assert_eq!(shape_of(info), *shape, "param {id} ({name}): range or options changed");
            assert!(
                (info.default_plain - default).abs() < 1e-9,
                "param {id} ({name}): default changed from {default} to {}",
                info.default_plain
            );
        }

        for id in RETIRED_PARAM_IDS {
            assert!(
                infos.iter().all(|pi| pi.id != *id),
                "retired param ID {id} is back; retired IDs are never reused"
            );
            assert!(
                PARAM_ID_CONTRACT.iter().all(|row| row.0 != *id),
                "retired param ID {id} is still listed in the contract table"
            );
        }
    }

    /// A v2 state blob (`aura-core` `state.rs`) holding these (id, plain value) pairs.
    fn state_blob(values: &[(u32, f64)]) -> Vec<u8> {
        let mut payload = Vec::new();
        payload.extend_from_slice(&u32::try_from(values.len()).unwrap().to_le_bytes());
        for (id, v) in values {
            payload.extend_from_slice(&id.to_le_bytes());
            payload.extend_from_slice(&v.to_bits().to_le_bytes());
        }
        let mut blob = b"AURA".to_vec();
        blob.extend_from_slice(&2u32.to_le_bytes());
        blob.extend_from_slice(&u32::try_from(payload.len()).unwrap().to_le_bytes());
        blob.extend_from_slice(&payload);
        blob.extend_from_slice(&0u32.to_le_bytes()); // empty persist payload
        blob
    }

    /// Kept params with non-default values, as an old project would save them.
    const KEPT_VALUES: &[(u32, f64)] = &[(14, 1.4), (15, 0.6), (16, 0.25)];

    /// The retired granular engine and its tempo sync, on and frozen with
    /// non-default values, as a project saved before its removal holds them.
    const GRANULAR_VALUES: &[(u32, f64)] = &[
        (17, 1.0),
        (19, 0.0),
        (26, 1.0),
        (27, 1.0),
        (28, 120.0),
        (29, 0.75),
        (30, 0.2),
        (31, 2.5),
        (32, 0.1),
        (33, 2.0),
        (34, -5.0),
        (35, 0.4),
        (36, 0.9),
    ];

    /// Loads `kept` + `retired` and checks the kept values restore and the
    /// retired IDs stay absent. Returns the restored params.
    fn assert_old_state_loads(kept: &[(u32, f64)], retired: &[(u32, f64)]) -> SustainerParams {
        let mut values = kept.to_vec();
        values.extend_from_slice(retired);
        values.sort_unstable_by_key(|v| v.0);

        let params = SustainerParams::default();
        assert!(
            decode_state(&params, &state_blob(&values)),
            "an old state blob with retired IDs was rejected"
        );
        for (id, v) in kept {
            let got = params.get_plain(*id).unwrap_or_else(|| panic!("kept param {id} is missing"));
            assert!((got - v).abs() < 1e-9, "kept param {id}: restored {got}, saved {v}");
        }
        for (id, _) in retired {
            assert!(params.get_plain(*id).is_none(), "retired param {id} was restored");
        }
        params
    }

    /// A project saved before those IDs were retired still loads: the kept
    /// params restore and the retired buffer effect, bitcrusher, spectral and
    /// Beats IDs are ignored.
    #[test]
    fn old_state_with_retired_ids_loads() {
        let kept: Vec<(u32, f64)> = KEPT_VALUES.iter().copied().filter(|v| v.0 != 14).collect();
        let mut retired: Vec<(u32, f64)> = GRANULAR_VALUES.to_vec();
        retired.extend_from_slice(&[
            (18, 1.0),
            (20, 1.0),
            (21, 1.0),
            (22, 500.0),
            (23, 4.0),
            (24, 1.0),
            (25, 0.5),
            (37, 1.0),
            (38, 8.0),
            (39, 4.0),
            (40, 0.6),
            (41, 1.0),
            (42, 1.0),
            (43, 0.5),
            (44, 0.5),
            (45, 12.0),
            (46, 0.3),
        ]);
        let params = assert_old_state_loads(&kept, &retired);
        // Params the old blob did not mention keep their defaults.
        assert!((params.get_plain(14).unwrap() - 1.0).abs() < 1e-9);
    }

    /// A project saved while the granular engine was in the chain still
    /// loads: the kept params (Input, Output, Mix, sustain and harmony)
    /// restore and the granular IDs 17, 19 and 26–36 are ignored.
    #[test]
    fn granular_era_state_loads() {
        let mut kept = KEPT_VALUES.to_vec();
        kept.extend_from_slice(&[
            (47, 0.0),
            (48, 0.8),
            (49, -70.0),
            (50, 1.0),
            (51, 0.3),
            (52, -0.5),
            (53, 9.0),
            (54, 1.0),
        ]);
        let params = assert_old_state_loads(&kept, GRANULAR_VALUES);
        assert!(params.harmony_enabled.value(), "a project with the fifth on keeps it on");
        assert_eq!(params.key.value(), Key::A);
        assert_eq!(params.scale.value(), Scale::NaturalMinor);
    }

    /// A project saved before the 3rd, 4th and 7th (Phase 1b, PR C) with the
    /// fifth on loads with the fifth on at its level, and with 55–60 at
    /// their defaults: every new voice off, at 50% Level.
    #[test]
    fn pre_voices_state_loads() {
        let mut kept = KEPT_VALUES.to_vec();
        kept.extend_from_slice(&[
            (47, 1.0),
            (48, 0.7),
            (49, -60.0),
            (50, 1.0),
            (51, 0.8),
            (52, 0.3),
            (53, 7.0),
            (54, 0.0),
        ]);
        let params = assert_old_state_loads(&kept, &[]);
        assert!(params.harmony_enabled.value(), "a project with the fifth on keeps it on");
        assert!((params.harmony_level.value() - 0.8).abs() < 1e-6, "the fifth's level changed");
        let mut fifth_only = [false; VOICES];
        fifth_only[slot(Interval::Fifth)] = true;
        assert_eq!(params.voices_on(), fifth_only, "a voice other than the fifth came on");
        for (id, default) in [(55, 0.0), (56, 0.5), (57, 0.0), (58, 0.5), (59, 0.0), (60, 0.5)] {
            let got = params.get_plain(id).unwrap_or_else(|| panic!("param {id} is missing"));
            assert!((got - default).abs() < 1e-9, "param {id}: {got}, want its default {default}");
        }
    }

    /// AURA saves a choice (`EnumParam`) as its index, not a normalised
    /// value, so a later scale can be
    /// appended without moving saved choices. Every Key restores to its pitch
    /// class, and an index past the end clamps to the last choice.
    #[test]
    fn key_and_scale_save_as_choice_index() {
        for i in 0..12usize {
            let key = Key::from_index(i);
            assert_eq!(usize::from(key.pitch_class()), i, "Key index {i} is not pitch class {i}");
            let params = SustainerParams::default();
            params.key.set_value(key);
            params.scale.set_value(Scale::NaturalMinor);
            #[allow(clippy::cast_precision_loss)]
            let index = i as f64;
            assert_eq!(params.get_plain(53), Some(index), "Key {key:?} is not saved as its index");
            assert_eq!(params.get_plain(54), Some(1.0), "Natural Minor is not saved as index 1");

            let restored = SustainerParams::default();
            assert!(decode_state(&restored, &state_blob(&[(53, index), (54, 1.0)])));
            assert_eq!(restored.key.value(), key);
            assert_eq!(restored.scale.value(), Scale::NaturalMinor);
        }
        let restored = SustainerParams::default();
        assert!(decode_state(&restored, &state_blob(&[(53, 40.0), (54, 7.0)])));
        assert_eq!(restored.key.value(), Key::B, "an index past the end clamps to the last key");
        assert_eq!(restored.scale.value(), Scale::NaturalMinor, "an index past the end clamps to the last scale");
    }

    /// A project saved by the earlier synth-instrument build still loads:
    /// the kept params restore and the synth IDs 1–13 and the granular IDs
    /// are ignored.
    #[test]
    fn synth_era_state_loads() {
        let synth: &[(u32, f64)] = &[
            (1, 3.0),
            (2, 0.3),
            (3, 1.0),
            (4, 25.0),
            (5, 40.0),
            (6, 800.0),
            (7, 900.0),
            (8, 0.7),
            (9, -0.5),
            (10, 12.0),
            (11, 600.0),
            (12, 0.2),
            (13, 300.0),
        ];
        let mut retired = synth.to_vec();
        retired.extend_from_slice(GRANULAR_VALUES);
        let _ = assert_old_state_loads(KEPT_VALUES, &retired);
    }
}

#[cfg(feature = "clap")]
aura::export!(Sustainer);

#[cfg(feature = "vst3")]
aura::export_vst3!(Sustainer);

#[cfg(feature = "lv2")]
aura::export_lv2!(Sustainer);
