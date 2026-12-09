#![allow(dead_code)]
use std::collections::VecDeque;
use uphonor_core::*;

pub const C: Port = Port::Control;
pub const I: Port = Port::Instrument;

/// Small numbers keep the arithmetic in the tests readable.
pub fn cfg() -> Config {
    Config {
        sample_rate: 1000,
        channels: 1,
        slots: 8,
        scenes: 4,
        pool_frames: 100_000,
        block_frames: 256,
        history_frames: 40_000,
        midi_events: 64,
    }
}

/// Deterministic input, exact in f32 and far below the limiter knee.
pub fn x(t: u64) -> f32 {
    ((t * 7919) % 4096) as f32 / 16384.0
}

/// Test map: note-on toggles slot `note`; CCs drive the other actions with slot/scene = value.
pub struct Ctl;
impl Controller for Ctl {
    fn on_midi(&mut self, e: &MidiEvent, act: &mut dyn FnMut(Action), _out: &mut dyn FnMut(Port, &[u8])) {
        let [s, a, v] = e.data;
        match (s & 0xF0, a) {
            (0x90, n) if v > 0 => act(Action::Toggle(n as u16)),
            (0xB0, 1) => act(Action::Overdub(v as u16)),
            (0xB0, 2) => act(Action::Erase(v as u16)),
            (0xB0, 3) => act(Action::RecKind(if v > 0 { Kind::Midi } else { Kind::Audio })),
            (0xB0, 4) => act(Action::Stop(v as u16)),
            (0xB0, 5) => act(Action::Play(v as u16)),
            (0xB0, 6) => act(Action::Sync(v > 0)),
            (0xB0, 7) => act(Action::Scene(v)),
            (0xB0, 8) => act(Action::Tap),
            _ => {}
        }
    }
}

#[derive(Default)]
pub struct TestIo {
    pub cmds: VecDeque<Command>,
    pub events: Vec<Event>,
}
impl Io for TestIo {
    fn command(&mut self) -> Option<Command> {
        self.cmds.pop_front()
    }
    fn event(&mut self, e: Event) {
        self.events.push(e);
    }
}

pub type Out = (u64, Port, [u8; 3], u8);

struct Sink<'a> {
    base: u64,
    out: &'a mut Vec<Out>,
}
impl MidiSink for Sink<'_> {
    fn send(&mut self, port: Port, frame: u32, b: &[u8]) {
        let mut d = [0; 3];
        let n = b.len().min(3);
        d[..n].copy_from_slice(&b[..n]);
        self.out.push((self.base + frame as u64, port, d, n as u8));
    }
}

pub struct Host {
    pub eng: Engine,
    pub ctl: Ctl,
    pub io: TestIo,
    pub t: u64,
    pub out: Vec<f32>,
    pub midi_out: Vec<Out>,
    si: usize,
    inb: Vec<f32>,
    outb: Vec<f32>,
    midi: Vec<MidiEvent>,
}

impl Host {
    /// `capacity` frames of output are preallocated, so `run` itself never allocates.
    pub fn new(cfg: Config, capacity: usize) -> Self {
        Host {
            eng: Engine::new(cfg),
            ctl: Ctl,
            io: TestIo { cmds: VecDeque::with_capacity(64), events: Vec::with_capacity(100_000) },
            t: 0,
            out: Vec::with_capacity(capacity),
            midi_out: Vec::with_capacity(100_000),
            si: 0,
            inb: vec![0.0; 4096],
            outb: vec![0.0; 4096],
            midi: Vec::with_capacity(256),
        }
    }

    /// Run `frames` in blocks of `block`, feeding `x(t)` and the script's events (absolute frames).
    pub fn run(&mut self, frames: usize, block: usize, x: fn(u64) -> f32, script: &[(u64, Port, [u8; 3])]) {
        let end = self.t + frames as u64;
        while self.t < end {
            let n = block.min((end - self.t) as usize);
            for (i, s) in self.inb[..n].iter_mut().enumerate() {
                *s = x(self.t + i as u64);
            }
            self.midi.clear();
            while let Some(&(f, p, d)) = script.get(self.si) {
                if f >= self.t + n as u64 {
                    break;
                }
                self.midi.push(MidiEvent::new((f - self.t) as u32, p, &d).unwrap());
                self.si += 1;
            }
            let input = [&self.inb[..n]];
            let mut output = [&mut self.outb[..n]];
            let mut sink = Sink { base: self.t, out: &mut self.midi_out };
            let b = Block { input: &input, output: &mut output, midi_in: &self.midi, midi_out: &mut sink };
            self.eng.process(b, &mut self.ctl, &mut self.io);
            self.out.extend_from_slice(&self.outb[..n]);
            self.t += n as u64;
        }
    }

    /// Handle queued commands without advancing time.
    pub fn flush(&mut self) {
        let mut sink = Sink { base: self.t, out: &mut self.midi_out };
        let b = Block { input: &[], output: &mut [], midi_in: &[], midi_out: &mut sink };
        self.eng.process(b, &mut self.ctl, &mut self.io);
    }

    pub fn act(&mut self, a: Action) {
        self.io.cmds.push_back(Command::Act(a));
        self.flush();
    }

    /// Latest (state, len) reported for `slot`.
    pub fn slot(&self, slot: u16) -> (LoopState, u64, bool) {
        self.io
            .events
            .iter()
            .rev()
            .find_map(|e| match *e {
                Event::Loop { slot: s, state, len, pending, .. } if s == slot => Some((state, len, pending)),
                _ => None,
            })
            .unwrap()
    }

    pub fn pulse(&self) -> u64 {
        self.io.events.iter().rev().find_map(|e| if let Event::Pulse { len } = *e { Some(len) } else { None }).unwrap()
    }
}

pub fn note(t: u64, n: u8) -> (u64, Port, [u8; 3]) {
    (t, C, [0x90, n, 127])
}
pub fn cc(t: u64, c: u8, v: u8) -> (u64, Port, [u8; 3]) {
    (t, C, [0xB0, c, v])
}
pub fn inst(t: u64, s: u8, n: u8, v: u8) -> (u64, Port, [u8; 3]) {
    (t, I, [s, n, v])
}
