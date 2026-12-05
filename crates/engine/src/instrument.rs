//! The instrument abstraction. An instrument is built on the control side
//! (`make`), handed to the audio thread through the command ring, and
//! dropped back on the control side after removal. Everything it does on the
//! audio thread (`render`, notes, the setters) must be allocation-free. An
//! instrument only makes sound: the sequencer plays it with notes from its
//! clip (RFC 0007).

use crate::poly::Poly;
use crate::sampler::Sampler;
use crate::tb303::Tb303;
use crate::tr808::Tr808;
use fours_protocol::{InstrumentType, KnobPage, OutputInfo, OutputWidth, ParamInfo};

/// Most frames rendered per call. The engine splits larger blocks.
pub const MAX_BLOCK: usize = 256;

/// Most outputs any instrument has (the 808: main + 8 direct outs).
pub const MAX_OUTPUTS: usize = 9;

/// Something an instrument played: a drum voice or a note.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Hit {
    pub voice: Option<u8>,
    pub note: Option<u8>,
    pub velocity: f32,
}

pub trait Instrument: Send {
    fn num_outputs(&self) -> usize;
    fn output_width(&self, output: usize) -> OutputWidth;

    /// Set parameter `index` (in `params()` order).
    fn set_param(&mut self, index: usize, value: f32);

    /// A routed direct out leaves the instrument's main mix.
    fn set_routed(&mut self, _output: usize, _routed: bool) {}

    /// Start a note: the one input every instrument takes (RFC 0007). With
    /// `gate_samples`, it releases by itself after that long; otherwise it
    /// holds until `note_off` for the same note. Returns what played, or
    /// `None` if the note means nothing to this instrument (a drum machine
    /// maps notes to voices).
    /// `at` is the session sample it starts on (RFC 0014): anything random
    /// in the note (noise) is seeded from it, the note, and the instrument's
    /// seed, so it sounds the same on any replica whatever played before.
    fn note_on(&mut self, note: u8, velocity: f32, gate_samples: Option<f64>, at: u64) -> Option<Hit>;

    /// The instrument's seed, from its id (`dsp::id_seed`), set on the
    /// control side before it is handed to the engine.
    fn set_seed(&mut self, _seed: u32) {}

    /// Release a held note.
    fn note_off(&mut self, _note: u8) {}

    /// Bend every note by `semitones` (from a pitch wheel); 0 is unbent.
    fn pitch_bend(&mut self, _semitones: f32) {}

    /// Render `frames` (<= MAX_BLOCK) frames into the output buffers.
    fn render(&mut self, frames: usize);

    /// Interleaved stereo buffer of the last `render` (mono outputs use the
    /// left lane only).
    fn output(&self, output: usize) -> &[f32];

    /// Jump parameter smoothers to their targets (before an offline render).
    fn snap(&mut self) {}

    /// Give pad `pad` a sample (a sampler; RFC 0010), handing back the one
    /// it replaces (or, an instrument without pads, the one given), to be
    /// dropped off the audio thread.
    fn set_sample(&mut self, _pad: usize, sample: Option<std::sync::Arc<[f32]>>) -> Option<std::sync::Arc<[f32]>> {
        sample
    }
}

/// An instrument of `kind` for the instance `id` (its noise is seeded from
/// the id, so every replica's sounds the same).
pub fn make(kind: InstrumentType, sample_rate: f32, id: &str) -> Box<dyn Instrument> {
    let mut i: Box<dyn Instrument> = match kind {
        InstrumentType::Tr808 => Box::new(Tr808::new(sample_rate)),
        InstrumentType::Tb303 => Box::new(Tb303::new(sample_rate)),
        InstrumentType::Sampler => Box::new(Sampler::new(sample_rate)),
        InstrumentType::Poly => Box::new(Poly::new(sample_rate)),
    };
    i.set_seed(crate::dsp::id_seed(id));
    i
}

/// Parameters of an instance with id `id`, in index order.
pub fn params(kind: InstrumentType, id: &str) -> Vec<ParamInfo> {
    match kind {
        InstrumentType::Tr808 => Tr808::params(id),
        InstrumentType::Tb303 => Tb303::params(id),
        InstrumentType::Sampler => crate::sampler::params(id),
        InstrumentType::Poly => crate::poly::params(id),
    }
}

/// Knob pages of an instance with id `id` (RFC 0007).
pub fn knob_pages(kind: InstrumentType, id: &str) -> Vec<KnobPage> {
    match kind {
        InstrumentType::Tr808 => Tr808::knob_pages(id),
        InstrumentType::Tb303 => Tb303::knob_pages(id),
        InstrumentType::Sampler => crate::sampler::knob_pages(id),
        InstrumentType::Poly => crate::poly::knob_pages(id),
    }
}

/// Outputs of an instance with id `id`, main first.
pub fn outputs(kind: InstrumentType, id: &str, name: &str) -> Vec<OutputInfo> {
    match kind {
        InstrumentType::Tr808 => Tr808::outputs(id, name),
        InstrumentType::Tb303 => vec![OutputInfo { source: id.to_string(), label: name.to_string(), width: OutputWidth::Mono }],
        InstrumentType::Sampler | InstrumentType::Poly => vec![OutputInfo { source: id.to_string(), label: name.to_string(), width: OutputWidth::Stereo }],
    }
}
