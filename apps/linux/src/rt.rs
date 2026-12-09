//! The real-time half shared by every backend: engine + controller + lock-free queues.
use rtrb::{Consumer, Producer, RingBuffer};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use uphonor_core::*;

pub const MAX_CHANNELS: usize = 8;

/// One block of MIDI output, kept sorted by frame (the engine emits per slot, not in order).
pub struct MidiOut {
    ev: Vec<(u32, Port, usize, usize)>,
    bytes: Vec<u8>,
}

impl MidiOut {
    fn new() -> Self {
        MidiOut { ev: Vec::with_capacity(2048), bytes: Vec::with_capacity(32 * 1024) }
    }
    pub fn iter(&self) -> impl Iterator<Item = (u32, Port, &[u8])> {
        self.ev.iter().map(|&(f, p, a, n)| (f, p, &self.bytes[a..a + n]))
    }
    fn clear(&mut self) {
        self.ev.clear();
        self.bytes.clear();
    }
}

impl MidiSink for MidiOut {
    fn send(&mut self, port: Port, frame: u32, b: &[u8]) {
        if self.ev.len() == self.ev.capacity() || self.bytes.len() + b.len() > self.bytes.capacity() {
            return; // full: drop rather than allocate
        }
        let i = self.ev.partition_point(|e| e.0 <= frame);
        self.ev.insert(i, (frame, port, self.bytes.len(), b.len()));
        self.bytes.extend_from_slice(b);
    }
}

struct Queues {
    cmd: Consumer<Command>,
    ev: Producer<Event>,
}

impl Io for Queues {
    fn command(&mut self) -> Option<Command> {
        self.cmd.pop().ok()
    }
    fn event(&mut self, e: Event) {
        // shortcut: a full queue drops the event (and frees any Box on this thread); the
        // queue is sized so this only happens if the control thread stalls for seconds.
        let _ = self.ev.push(e);
    }
}

pub struct Rt {
    eng: Engine,
    ctl: Box<dyn Controller + Send>,
    io: Queues,
    midi_in: Vec<MidiEvent>,
    pub midi_out: MidiOut,
    quit: Arc<AtomicBool>,
    exited: Arc<AtomicBool>,
}

/// The control-thread end.
pub struct Remote {
    pub cmd: Producer<Command>,
    pub ev: Consumer<Event>,
    pub exited: Arc<AtomicBool>,
}

pub fn new(cfg: Config, ctl: Box<dyn Controller + Send>, quit: Arc<AtomicBool>) -> (Rt, Remote) {
    let (cmd_tx, cmd_rx) = RingBuffer::new(256);
    let (ev_tx, ev_rx) = RingBuffer::new(8192);
    let exited = Arc::new(AtomicBool::new(false));
    let rt = Rt {
        eng: Engine::new(cfg),
        ctl,
        io: Queues { cmd: cmd_rx, ev: ev_tx },
        midi_in: Vec::with_capacity(1024),
        midi_out: MidiOut::new(),
        quit,
        exited: exited.clone(),
    };
    (rt, Remote { cmd: cmd_tx, ev: ev_rx, exited })
}

impl Rt {
    /// Queue an incoming message for the next [`Rt::process`], stable-sorted by frame.
    pub fn push_midi(&mut self, frame: u32, port: Port, b: &[u8]) {
        if let Some(e) = MidiEvent::new(frame, port, b)
            && self.midi_in.len() < self.midi_in.capacity()
        {
            let i = self.midi_in.partition_point(|x| x.frame <= frame);
            self.midi_in.insert(i, e);
        }
    }

    /// Run one block; the backend then sends [`Rt::midi_out`]. Once quit is requested the
    /// controller gets its exit messages (LEDs off) and the output goes silent.
    pub fn process<'b>(&mut self, input: &[&'b [f32]], output: &mut [&'b mut [f32]]) {
        self.midi_out.clear();
        if self.quit.load(Ordering::Relaxed) {
            if !self.exited.load(Ordering::Relaxed) {
                let out = &mut self.midi_out;
                self.ctl.exit(&mut |p, b| out.send(p, 0, b));
                self.exited.store(true, Ordering::Release);
            }
            output.iter_mut().for_each(|o| o.fill(0.0));
        } else {
            let b = Block { input, output, midi_in: &self.midi_in, midi_out: &mut self.midi_out };
            self.eng.process(b, &mut *self.ctl, &mut self.io);
        }
        self.midi_in.clear();
    }
}
