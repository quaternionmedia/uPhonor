//! uPhonor in an AudioWorklet: a plain cdylib with C-ABI exports (no wasm-bindgen), so the
//! worklet instantiates it synchronously. Everything runs on the audio thread; saves and
//! loads go through an in-memory file list that the page mirrors to OPFS.
//!
//! Events for the page are 8 `u32` words each:
//! `[1, slot, state, kind, pending | muted << 1, volume bits, len lo, len hi]` loop,
//! `[2, len lo, len hi]` pulse, `[3, scene, state]` scene, `[4, sync, latency, rec kind]`
//! settings, `[5, slot]` pool full, `[6, ok]` save done, `[7, ok]` load done.
//! MIDI out is `[port, len lo, len hi, bytes…]` per message.
use std::collections::VecDeque;
use uphonor_control::{Generic, Launchpad, Model};
use uphonor_core::session::{SessionReader, SessionWriter, Storage};
use uphonor_core::*;

const MAX_FRAMES: usize = 4096;
const MAX_CHANNELS: usize = 8;
const DIR: &str = "session";
/// Chunks in flight per block while saving or loading.
const CHUNKS: usize = 8;

pub struct Web {
    eng: Engine,
    ctl: Box<dyn Controller>,
    io: Queues,
    cfg: Config,
    ins: Vec<Vec<f32>>,
    outs: Vec<Vec<f32>>,
    midi_in: Vec<MidiEvent>,
    midi_out: MidiOut,
    events: Vec<u32>,
    files: Files,
    /// A finished save waiting in `files` for the page.
    saved: bool,
    /// (writer, snapshot received)
    save: Option<(SessionWriter, bool)>,
    load: Option<SessionReader>,
    #[allow(clippy::vec_box)] // the boxes go back to the engine as they are
    spare: Vec<Box<Chunk>>,
    scratch: Vec<u8>,
}

struct Queues {
    cmd: VecDeque<Command>,
    ev: Vec<Event>,
}

impl Io for Queues {
    fn command(&mut self) -> Option<Command> {
        self.cmd.pop_front()
    }
    fn event(&mut self, e: Event) {
        self.ev.push(e);
    }
}

struct MidiOut(Vec<u8>);

impl MidiSink for MidiOut {
    fn send(&mut self, port: Port, _frame: u32, b: &[u8]) {
        // shortcut: sent when the block is posted, not at its frame (≤ 3 ms off); pass the
        // frame on and use MIDIOutput.send timestamps if MIDI clock jitter matters.
        if let Ok(len) = u16::try_from(b.len()) {
            self.0.extend([port as u8].into_iter().chain(len.to_le_bytes()).chain(b.iter().copied()));
        }
    }
}

/// Session files by path.
#[derive(Default)]
struct Files(Vec<(String, Vec<u8>)>);

impl Storage for Files {
    type Error = &'static str;
    fn create(&mut self, path: &str) -> Result<(), Self::Error> {
        self.0.retain(|f| f.0 != path);
        self.0.push((path.into(), Vec::new()));
        Ok(())
    }
    fn append(&mut self, path: &str, data: &[u8]) -> Result<(), Self::Error> {
        let f = self.0.iter_mut().find(|f| f.0 == path).ok_or("no such file")?;
        f.1.extend_from_slice(data);
        Ok(())
    }
    fn read_at(&mut self, path: &str, offset: u64, buf: &mut [u8]) -> Result<usize, Self::Error> {
        let f = self.0.iter().find(|f| f.0 == path).ok_or("no such file")?;
        let rest = f.1.get(offset as usize..).unwrap_or_default();
        let n = rest.len().min(buf.len());
        buf[..n].copy_from_slice(&rest[..n]);
        Ok(n)
    }
}

/// `controller`: 0 generic, 1 Launchpad X, 2 Launchpad MK2, 3 Launchpad S.
#[unsafe(no_mangle)]
pub extern "C" fn init(
    sample_rate: u32,
    channels: usize,
    slots: usize,
    seconds: usize,
    controller: u32,
) -> &'static mut Web {
    let channels = channels.clamp(1, MAX_CHANNELS);
    let cfg = Config::new(sample_rate, channels, slots.max(1), seconds.max(1));
    let ctl: Box<dyn Controller> = match controller {
        1 => Box::new(Launchpad::new(Model::X)),
        2 => Box::new(Launchpad::new(Model::Mk2)),
        3 => Box::new(Launchpad::new(Model::S)),
        _ => Box::new(Generic::default()),
    };
    Box::leak(Box::new(Web {
        eng: Engine::new(cfg.clone()),
        ctl,
        io: Queues { cmd: VecDeque::with_capacity(256), ev: Vec::with_capacity(8192) },
        cfg,
        ins: vec![vec![0.0; MAX_FRAMES]; channels],
        outs: vec![vec![0.0; MAX_FRAMES]; channels],
        midi_in: Vec::with_capacity(1024),
        midi_out: MidiOut(Vec::with_capacity(32 * 1024)),
        events: Vec::with_capacity(8192),
        files: Files::default(),
        saved: false,
        save: None,
        load: None,
        spare: Vec::new(),
        scratch: Vec::new(),
    }))
}

/// Input buffer of channel `ch`, `MAX_FRAMES` long: fill it before [`process`].
#[unsafe(no_mangle)]
pub extern "C" fn input(w: &mut Web, ch: usize) -> *mut f32 {
    w.ins[ch].as_mut_ptr()
}

#[unsafe(no_mangle)]
pub extern "C" fn output(w: &mut Web, ch: usize) -> *const f32 {
    w.outs[ch].as_ptr()
}

/// Queue a MIDI message (`port` 0 control, 1 instrument) for the next block.
#[unsafe(no_mangle)]
pub extern "C" fn midi(w: &mut Web, port: u32, b0: u8, b1: u8, b2: u8, len: usize) {
    let port = if port == 0 { Port::Control } else { Port::Instrument };
    // shortcut: lands at the block start (≤ 3 ms jitter); map event timestamps to frames
    // if that is audible.
    if let Some(e) = MidiEvent::new(0, port, &[b0, b1, b2][..len.min(3)])
        && w.midi_in.len() < w.midi_in.capacity()
    {
        w.midi_in.push(e);
    }
}

fn action(code: u32, a: u32) -> Option<Action> {
    Some(match code {
        0 => Action::Toggle(a as u16),
        1 => Action::Erase(a as u16),
        2 => Action::StopAll,
        3 => Action::Tap,
        4 => Action::ClearPulse,
        5 => Action::Save,
        6 => Action::Latency(a),
        7 => Action::Sync(a != 0),
        8 => Action::Scene(a as u8),
        9 => Action::SceneErase(a as u8),
        10 => Action::RecKind(if a == 0 { Kind::Audio } else { Kind::Midi }),
        11 => Action::Refresh,
        _ => return None,
    })
}

/// A UI action: see [`action`] for the codes.
#[unsafe(no_mangle)]
pub extern "C" fn act(w: &mut Web, code: u32, a: u32) {
    if let Some(a) = action(code, a) {
        w.io.cmd.push_back(Command::Act(a));
    }
}

/// Run `n` frames. Afterwards the page reads [`events`], [`midi_out`] and [`saved_files`].
#[unsafe(no_mangle)]
pub extern "C" fn process(w: &mut Web, n: usize) {
    let n = n.min(MAX_FRAMES);
    w.midi_out.0.clear();
    w.events.clear();
    w.feed_load();
    let mut ins: [&[f32]; MAX_CHANNELS] = Default::default();
    for (d, b) in ins.iter_mut().zip(&w.ins) {
        *d = &b[..n];
    }
    let mut outs: [&mut [f32]; MAX_CHANNELS] = Default::default();
    for (d, b) in outs.iter_mut().zip(w.outs.iter_mut()) {
        *d = &mut b[..n];
    }
    let c = w.cfg.channels;
    let b = Block { input: &ins[..c], output: &mut outs[..c], midi_in: &w.midi_in, midi_out: &mut w.midi_out };
    w.eng.process(b, &mut *w.ctl, &mut w.io);
    w.midi_in.clear();
    let mut ev = std::mem::take(&mut w.io.ev);
    for e in ev.drain(..) {
        w.event(e);
    }
    w.io.ev = ev;
}

#[unsafe(no_mangle)]
pub extern "C" fn events(w: &mut Web) -> *const u32 {
    w.events.as_ptr()
}
#[unsafe(no_mangle)]
pub extern "C" fn events_len(w: &mut Web) -> usize {
    w.events.len()
}
#[unsafe(no_mangle)]
pub extern "C" fn midi_out(w: &mut Web) -> *const u8 {
    w.midi_out.0.as_ptr()
}
#[unsafe(no_mangle)]
pub extern "C" fn midi_out_len(w: &mut Web) -> usize {
    w.midi_out.0.len()
}

/// Number of files of a save that just finished (0 otherwise); call [`files_clear`] once
/// they are copied out.
#[unsafe(no_mangle)]
pub extern "C" fn saved_files(w: &mut Web) -> usize {
    if w.saved { w.files.0.len() } else { 0 }
}
#[unsafe(no_mangle)]
pub extern "C" fn file_path(w: &mut Web, i: usize) -> *const u8 {
    w.files.0[i].0.as_ptr()
}
#[unsafe(no_mangle)]
pub extern "C" fn file_path_len(w: &mut Web, i: usize) -> usize {
    w.files.0[i].0.len()
}
#[unsafe(no_mangle)]
pub extern "C" fn file_data(w: &mut Web, i: usize) -> *const u8 {
    w.files.0[i].1.as_ptr()
}
#[unsafe(no_mangle)]
pub extern "C" fn file_data_len(w: &mut Web, i: usize) -> usize {
    w.files.0[i].1.len()
}
#[unsafe(no_mangle)]
pub extern "C" fn files_clear(w: &mut Web) {
    w.files.0 = Vec::new();
    w.saved = false;
}

/// A buffer of `n` bytes for [`file_put`].
#[unsafe(no_mangle)]
pub extern "C" fn scratch(w: &mut Web, n: usize) -> *mut u8 {
    w.scratch.resize(n, 0);
    w.scratch.as_mut_ptr()
}

/// Add a session file for [`load`]: the scratch buffer holds its path (`path_len` bytes),
/// then its data.
#[unsafe(no_mangle)]
pub extern "C" fn file_put(w: &mut Web, path_len: usize) {
    let data = w.scratch.split_off(path_len.min(w.scratch.len()));
    let path = String::from_utf8_lossy(&std::mem::take(&mut w.scratch)).into_owned();
    w.files.0.retain(|f| f.0 != path);
    w.files.0.push((path, data));
}

/// Load the session from the files given with [`file_put`]; reports `[7, ok]` when done.
#[unsafe(no_mangle)]
pub extern "C" fn load(w: &mut Web) -> bool {
    if w.save.is_some() || w.load.is_some() {
        return false;
    }
    match SessionReader::open(&mut w.files, DIR, &w.cfg) {
        Ok((r, snap)) => {
            w.io.cmd.push_back(Command::Import(Box::new(snap)));
            w.load = Some(r);
            true
        }
        Err(_) => {
            w.files.0.clear();
            false
        }
    }
}

impl Web {
    fn event(&mut self, e: Event) {
        let mut put = |w: &[u32]| {
            self.events.extend(w);
            self.events.resize(self.events.len().next_multiple_of(8), 0);
        };
        match e {
            Event::Loop { slot, state, kind, volume, muted, pending, len } => put(&[
                1,
                slot as u32,
                state as u32,
                kind as u32,
                pending as u32 | (muted as u32) << 1,
                volume.to_bits(),
                len as u32,
                (len >> 32) as u32,
            ]),
            Event::Pulse { len } => put(&[2, len as u32, (len >> 32) as u32]),
            Event::Scene { scene, state } => put(&[3, scene as u32, state as u32]),
            Event::Settings(s) => put(&[4, s.sync as u32, s.latency, s.rec_kind as u32]),
            Event::PoolFull { slot } => put(&[5, slot as u32]),
            Event::SaveRequested => self.start_save(),
            Event::Snapshot(s) => {
                if let Some((wr, started)) = &mut self.save {
                    *started = true;
                    if wr.snapshot(&mut self.files, &s).is_err() {
                        self.save_done(false);
                    }
                }
            }
            Event::Exported(c) => {
                let Some((wr, true)) = &mut self.save else { return };
                match wr.chunk(&mut self.files, &c) {
                    Ok(false) => self.io.cmd.push_back(Command::Buffer(c)),
                    Ok(true) => self.save_done(true),
                    Err(_) => self.save_done(false),
                }
            }
            Event::Recycled(c) => self.spare.push(c),
            Event::Imported(_) => {}
        }
    }

    fn chunk(&mut self) -> Box<Chunk> {
        self.spare.pop().unwrap_or_else(|| Box::new(Chunk::new(&self.cfg)))
    }

    fn start_save(&mut self) {
        if self.save.is_some() || self.load.is_some() {
            return;
        }
        // shortcut: the save is encoded on the audio thread and the page copies it out in
        // one go; move this to a worker if big sessions glitch while saving.
        self.files.0.clear();
        self.saved = false;
        self.save = Some((SessionWriter::new(DIR), false));
        self.io.cmd.push_back(Command::Export(Box::new(Snapshot::new(&self.cfg))));
        for _ in 0..CHUNKS {
            let c = self.chunk();
            self.io.cmd.push_back(Command::Buffer(c));
        }
    }

    fn save_done(&mut self, ok: bool) {
        self.save = None;
        self.saved = ok;
        if !ok {
            self.files.0.clear();
        }
        self.events.extend([6, ok as u32, 0, 0, 0, 0, 0, 0]);
    }

    fn feed_load(&mut self) {
        for _ in 0..CHUNKS {
            if self.load.is_none() {
                return;
            }
            let mut c = self.chunk();
            let Some(r) = &mut self.load else { return };
            match r.next(&mut self.files, &mut c) {
                Ok(true) => self.io.cmd.push_back(Command::Chunk(c)),
                done => {
                    // On a broken file, keep what was loaded so far.
                    self.spare.push(c);
                    self.io.cmd.push_back(Command::ImportDone);
                    self.load = None;
                    self.files.0 = Vec::new();
                    self.events.extend([7, done.is_ok() as u32, 0, 0, 0, 0, 0, 0]);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Run `blocks` blocks of a 0.25 sine, returning every event.
    fn run(w: &mut Web, blocks: usize) -> Vec<[u32; 8]> {
        let mut ev = Vec::new();
        for _ in 0..blocks {
            for (i, s) in w.ins[0][..128].iter_mut().enumerate() {
                *s = 0.25 * (i as f32 * 0.1).sin();
            }
            process(w, 128);
            ev.extend(w.events.as_chunks::<8>().0.iter().copied());
        }
        ev
    }

    fn state(ev: &[[u32; 8]], slot: u32) -> Option<u32> {
        ev.iter().rev().find(|e| e[0] == 1 && e[1] == slot).map(|e| e[2])
    }

    #[test]
    fn record_save_load() {
        let w = init(48_000, 1, 4, 10, 0);
        act(w, 0, 0);
        assert_eq!(state(&run(w, 100), 0), Some(LoopState::Recording as u32));
        act(w, 0, 0);
        let ev = run(w, 10);
        assert_eq!(state(&ev, 0), Some(LoopState::Playing as u32));
        let len = ev.iter().rev().find(|e| e[0] == 2).map(|e| e[1]).unwrap();
        assert!(len > 12_000, "{len}");

        act(w, 5, 0);
        let ev = run(w, 20);
        assert!(ev.contains(&[6, 1, 0, 0, 0, 0, 0, 0]));
        assert_eq!(saved_files(w), 2, "session.json + loops/00.wav");
        let files = std::mem::take(&mut w.files.0);
        files_clear(w);

        act(w, 4, 0);
        assert_eq!(state(&run(w, 2), 0), Some(LoopState::Empty as u32));
        for (p, d) in &files {
            let s = scratch(w, p.len() + d.len());
            // SAFETY: scratch returned a buffer of that many bytes.
            let s = unsafe { std::slice::from_raw_parts_mut(s, p.len() + d.len()) };
            s[..p.len()].copy_from_slice(p.as_bytes());
            s[p.len()..].copy_from_slice(d);
            file_put(w, p.len());
        }
        assert!(load(w));
        let ev = run(w, 10);
        assert!(ev.contains(&[7, 1, 0, 0, 0, 0, 0, 0]));
        assert_eq!(state(&ev, 0), Some(LoopState::Playing as u32));
        assert!(ev.contains(&[2, len, 0, 0, 0, 0, 0, 0]));
        assert!(w.outs[0][..128].iter().any(|s| *s != 0.0));
    }

    #[test]
    fn midi_out_framing() {
        let mut m = MidiOut(Vec::new());
        m.send(Port::Instrument, 5, &[0x90, 60, 100]);
        assert_eq!(m.0, [1, 3, 0, 0x90, 60, 100]);
    }
}
