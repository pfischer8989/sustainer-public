//! Effect DSP: the sustain (decay stretcher) and the harmony (the diatonic
//! 3rd, 4th, 5th and 7th, with the pitch tracker and the key and scale logic
//! that drive them).

pub mod harmony;
pub mod key_scale;
pub mod pitch_tracker;
#[cfg(test)]
pub mod single_voice_reference;
pub mod sustain;
