//! uPhonor looper engine.
//!
//! `no_std` + `alloc`. [`Engine::new`] is the only allocation point; [`Engine::process`]
//! never allocates, locks or makes syscalls. Hosts own threads, queues and files.
#![no_std]
extern crate alloc;
#[cfg(test)]
extern crate std;

mod engine;
mod pool;
pub mod session;

pub use engine::Engine;
pub use session::{Chunk, LoopEvent, LoopMeta, SceneMeta, SceneSlot, Snapshot};

use alloc::boxed::Box;
use serde::{Deserialize, Serialize};

/// Stored loop sample. `f32` by default, `i16` with the `i16` feature (ESP32).
#[cfg(not(feature = "i16"))]
pub type Sample = f32;
#[cfg(feature = "i16")]
pub type Sample = i16;

#[cfg(not(feature = "i16"))]
#[inline]
pub fn to_f32(s: Sample) -> f32 {
    s
}
#[cfg(not(feature = "i16"))]
#[inline]
pub fn from_f32(x: f32) -> Sample {
    x
}
#[cfg(feature = "i16")]
#[inline]
pub fn to_f32(s: Sample) -> f32 {
    s as f32 * (1.0 / 32768.0)
}
#[cfg(feature = "i16")]
#[inline]
pub fn from_f32(x: f32) -> Sample {
    (x * 32768.0) as i16 // `as` saturates
}

/// Static engine configuration. Everything is allocated from this in [`Engine::new`].
#[derive(Clone, Debug)]
pub struct Config {
    pub sample_rate: u32,
    /// Audio channels per loop (1 = mono).
    pub channels: usize,
    /// Number of loop slots.
    pub slots: usize,
    pub scenes: usize,
    /// Total loop memory in frames, shared by all slots.
    pub pool_frames: usize,
    /// Frames per pool block.
    pub block_frames: usize,
    /// Input history for backfill + latency compensation, in frames.
    pub history_frames: usize,
    /// MIDI events per MIDI loop.
    pub midi_events: usize,
}

impl Config {
    pub fn new(sample_rate: u32, channels: usize, slots: usize, pool_seconds: usize) -> Self {
        Config {
            sample_rate,
            channels,
            slots,
            scenes: 8,
            pool_frames: pool_seconds * sample_rate as usize,
            block_frames: 4096,
            history_frames: 8 * sample_rate as usize,
            midi_events: 1024,
        }
    }
}

impl Default for Config {
    fn default() -> Self {
        Config::new(48_000, 1, 64, 600)
    }
}

/// Runtime settings, saved with the session.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// Quantize record/play to the pulse.
    pub sync: bool,
    /// Fraction of a pulse after a boundary in which a play press still starts "at" that boundary.
    pub play_cutoff: f32,
    /// Same for record start/stop; a late record start is backfilled from input history.
    pub rec_cutoff: f32,
    pub master: f32,
    /// Round-trip (input + output) latency in frames; recordings are shifted back by this.
    pub latency: u32,
    /// What a new recording captures.
    pub rec_kind: Kind,
    /// Beats per pulse, for MIDI clock out and BPM.
    pub beats_per_pulse: u8,
    /// Send MIDI clock (24 ppqn) on the instrument port.
    pub clock_out: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            sync: true,
            play_cutoff: 0.5,
            rec_cutoff: 0.5,
            master: 1.0,
            latency: 0,
            rec_kind: Kind::Audio,
            beats_per_pulse: 4,
            clock_out: false,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    #[default]
    Audio,
    Midi,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LoopState {
    Empty,
    Recording,
    Playing,
    Stopped,
    Overdubbing,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SceneState {
    Empty,
    Stored,
    /// Last recalled scene.
    Current,
    /// Current and still being built; it is stored when you leave it.
    Pending,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Port {
    /// Controller (Launchpad, pads, …): mapped to [`Action`]s, receives LEDs.
    Control,
    /// Instrument: recorded into MIDI loops, receives MIDI loop playback and clock.
    Instrument,
}

/// A short MIDI message at a frame offset within the current block. Sysex input is ignored.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MidiEvent {
    pub frame: u32,
    pub port: Port,
    pub len: u8,
    pub data: [u8; 3],
}

impl MidiEvent {
    /// `None` for empty or longer-than-3-byte messages (sysex).
    pub fn new(frame: u32, port: Port, bytes: &[u8]) -> Option<Self> {
        if bytes.is_empty() || bytes.len() > 3 {
            return None;
        }
        let mut data = [0; 3];
        data[..bytes.len()].copy_from_slice(bytes);
        Some(MidiEvent { frame, port, len: bytes.len() as u8, data })
    }
    pub fn bytes(&self) -> &[u8] {
        &self.data[..self.len as usize]
    }
}

/// Frame-stamped MIDI output. Frames are not necessarily in order across calls: hosts whose
/// MIDI API needs order (JACK) sort per block.
pub trait MidiSink {
    fn send(&mut self, port: Port, frame: u32, bytes: &[u8]);
}

/// Maps controller MIDI to [`Action`]s and engine [`Event`]s to controller MIDI (LEDs).
pub trait Controller {
    fn on_midi(&mut self, e: &MidiEvent, act: &mut dyn FnMut(Action), out: &mut dyn FnMut(Port, &[u8]));
    fn on_event(&mut self, _e: &Event, _out: &mut dyn FnMut(Port, &[u8])) {}
    /// Sent once, at the start of the first block.
    fn init(&mut self, _out: &mut dyn FnMut(Port, &[u8])) {}
    /// Hosts call this on shutdown (inside a last process cycle where possible).
    fn exit(&mut self, _out: &mut dyn FnMut(Port, &[u8])) {}
}

/// The host side of the engine: a non-RT command source and an event sink, usually SPSC rings.
pub trait Io {
    fn command(&mut self) -> Option<Command> {
        None
    }
    /// Must not block. Events carrying a `Box` must not be dropped on the RT thread.
    fn event(&mut self, e: Event);
}

/// One audio cycle. Buffers are planar; every output channel has the same length.
pub struct Block<'a, 'b> {
    pub input: &'a [&'b [f32]],
    pub output: &'a mut [&'b mut [f32]],
    /// Sorted by frame.
    pub midi_in: &'a [MidiEvent],
    pub midi_out: &'a mut dyn MidiSink,
}

/// What a controller or UI asks for. Slots are `u16` indices.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Action {
    /// The one-button looper press: empty → record, recording → play, playing → stop,
    /// stopped → play, overdubbing → play. A pending action is cancelled instead.
    Toggle(u16),
    /// Trigger-mode release: recording → play, playing → stop.
    Release(u16),
    Record(u16),
    /// Play, or retrigger from the start if already playing.
    Play(u16),
    Stop(u16),
    /// playing ⇄ overdubbing.
    Overdub(u16),
    Erase(u16),
    Volume(u16, f32),
    Mute(u16, bool),
    StopAll,
    /// Two taps set the pulse (only while every slot is empty).
    Tap,
    SetBpm(f32),
    /// Erase every loop and scene, and forget the pulse.
    ClearPulse,
    Master(f32),
    Sync(bool),
    PlayCutoff(f32),
    RecCutoff(f32),
    RecKind(Kind),
    Latency(u32),
    ClockOut(bool),
    /// Holophonor scene press: empty → start building it (stored when you leave), stored → recall.
    Scene(u8),
    SceneErase(u8),
    /// Ask the host to save ([`Event::SaveRequested`]).
    Save,
    /// Re-emit every state event (e.g. after a controller reconnects).
    Refresh,
}

/// Non-RT → RT. Boxes are allocated on the non-RT side and always come back in an [`Event`].
pub enum Command {
    Act(Action),
    /// Start a save: filled and returned as [`Event::Snapshot`].
    Export(Box<Snapshot>),
    /// An empty buffer for export data, returned as [`Event::Exported`]. `frames == 0` and no
    /// MIDI events means the export is finished.
    Buffer(Box<Chunk>),
    /// Replace the whole session. Returned as [`Event::Imported`]. Loops stay silent until
    /// [`Command::ImportDone`].
    Import(Box<Snapshot>),
    /// Loop data for an import, returned as [`Event::Recycled`].
    Chunk(Box<Chunk>),
    /// All chunks sent: restore the pulse and every loop's phase, starting now.
    ImportDone,
}

/// RT → non-RT (and to the [`Controller`]).
#[derive(Debug)]
pub enum Event {
    Loop {
        slot: u16,
        state: LoopState,
        kind: Kind,
        volume: f32,
        muted: bool,
        pending: bool,
        len: u64,
    },
    /// Pulse length in frames; 0 = no pulse.
    Pulse {
        len: u64,
    },
    Scene {
        scene: u8,
        state: SceneState,
    },
    Settings(Settings),
    SaveRequested,
    /// A recording ran out of pool memory and was closed early (or dropped).
    PoolFull {
        slot: u16,
    },
    Snapshot(Box<Snapshot>),
    Exported(Box<Chunk>),
    Imported(Box<Snapshot>),
    Recycled(Box<Chunk>),
}

/// Stateless soft clipper: identity below the knee, approaches ±1 above it.
#[inline]
pub fn soft_clip(x: f32) -> f32 {
    const K: f32 = 0.75;
    let a = if x < 0.0 { -x } else { x };
    if a <= K {
        return x;
    }
    let over = a - K;
    let y = K + over / (1.0 + over / (1.0 - K));
    if x < 0.0 { -y } else { y }
}
