//! Session model and the non-RT save/load path: `<dir>/session.json`, `<dir>/loops/NN.wav`,
//! `<dir>/loops/NN.mid`. Files go through [`Storage`]; data moves to and from the engine in
//! [`Chunk`]s (see [`crate::Command`]).
use crate::{Config, Kind, Sample, Settings};
use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use serde::{Deserialize, Serialize};

/// One MIDI message at a frame offset within a MIDI loop.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct LoopEvent {
    pub offset: u32,
    pub len: u8,
    pub data: [u8; 3],
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LoopMeta {
    pub slot: u16,
    pub kind: Kind,
    /// Frames.
    pub len: u64,
    /// Loop position at the pulse boundary the session was saved on.
    pub phase: u64,
    pub volume: f32,
    pub muted: bool,
    pub playing: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Default, Serialize, Deserialize)]
pub struct SceneSlot {
    pub playing: bool,
    pub volume: f32,
    pub muted: bool,
}

#[derive(Clone, Debug, PartialEq, Default, Serialize, Deserialize)]
pub struct SceneMeta {
    pub stored: bool,
    /// One entry per slot.
    pub slots: Vec<SceneSlot>,
}

/// `session.json`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Snapshot {
    pub version: u32,
    pub sample_rate: u32,
    pub channels: u16,
    /// Pulse length in frames.
    pub pulse: Option<u64>,
    pub settings: Settings,
    pub loops: Vec<LoopMeta>,
    pub scenes: Vec<SceneMeta>,
}

impl Snapshot {
    /// Preallocated so the RT side can fill it without allocating.
    pub fn new(cfg: &Config) -> Self {
        Snapshot {
            version: 1,
            sample_rate: cfg.sample_rate,
            channels: cfg.channels as u16,
            pulse: None,
            settings: Settings::default(),
            loops: Vec::with_capacity(cfg.slots),
            scenes: vec![SceneMeta { stored: false, slots: vec![SceneSlot::default(); cfg.slots] }; cfg.scenes],
        }
    }
}

/// A piece of one loop's data. Audio is planar: `channels × capacity` with `frames` used.
#[derive(Debug)]
pub struct Chunk {
    pub slot: u16,
    /// Frame offset (audio) or event index (MIDI) within the loop.
    pub offset: u64,
    pub frames: usize,
    pub audio: Vec<f32>,
    pub midi: Vec<LoopEvent>,
    cap: usize,
}

impl Chunk {
    pub fn new(cfg: &Config) -> Self {
        let cap = cfg.block_frames;
        Chunk {
            slot: 0,
            offset: 0,
            frames: 0,
            audio: vec![0.0; cfg.channels * cap],
            midi: Vec::with_capacity(256),
            cap,
        }
    }
    /// Frames per channel this chunk can hold.
    pub fn capacity(&self) -> usize {
        self.cap
    }
    pub fn channels(&self) -> usize {
        self.audio.len() / self.cap.max(1)
    }
    pub fn channel(&self, c: usize) -> &[f32] {
        &self.audio[c * self.cap..][..self.frames]
    }
    /// An exported chunk with no data marks the end of the export.
    pub fn is_end(&self) -> bool {
        self.frames == 0 && self.midi.is_empty()
    }
}

/// File access by path. `std::fs` on Linux, FAT on SD on ESP32, OPFS/in-memory on web.
pub trait Storage {
    type Error: core::fmt::Debug;
    /// Create (or truncate) a file, creating parent directories as needed.
    fn create(&mut self, path: &str) -> Result<(), Self::Error>;
    fn append(&mut self, path: &str, data: &[u8]) -> Result<(), Self::Error>;
    /// Read into `buf` from `offset`; returns the bytes read (0 at end of file).
    fn read_at(&mut self, path: &str, offset: u64, buf: &mut [u8]) -> Result<usize, Self::Error>;

    fn read_all(&mut self, path: &str) -> Result<Vec<u8>, Self::Error> {
        let mut out = Vec::new();
        let mut buf = [0u8; 4096];
        loop {
            let n = self.read_at(path, out.len() as u64, &mut buf)?;
            if n == 0 {
                return Ok(out);
            }
            out.extend_from_slice(&buf[..n]);
        }
    }
    fn write_all(&mut self, path: &str, data: &[u8]) -> Result<(), Self::Error> {
        self.create(path)?;
        self.append(path, data)
    }
}

#[derive(Debug)]
pub enum Error<E> {
    Storage(E),
    Format(&'static str),
}

impl<E> From<E> for Error<E> {
    fn from(e: E) -> Self {
        Error::Storage(e)
    }
}

pub fn loop_path(dir: &str, slot: u16, kind: Kind) -> String {
    let ext = if kind == Kind::Midi { "mid" } else { "wav" };
    format!("{dir}/loops/{slot:02}.{ext}")
}

// ---- WAV --------------------------------------------------------------------------------

#[cfg(not(feature = "i16"))]
const WAV_BITS: u16 = 32;
#[cfg(feature = "i16")]
const WAV_BITS: u16 = 16;

/// 44-byte header in the storage sample format (32-bit float, or 16-bit PCM with `i16`).
pub fn wav_header(channels: u16, sample_rate: u32, frames: u64) -> [u8; 44] {
    let bytes = WAV_BITS as u32 / 8;
    let data = (frames as u32).saturating_mul(channels as u32 * bytes);
    let fmt: u16 = if WAV_BITS == 32 { 3 } else { 1 };
    let mut h = [0u8; 44];
    let mut w = 0;
    let mut put = |b: &[u8]| {
        h[w..w + b.len()].copy_from_slice(b);
        w += b.len();
    };
    put(b"RIFF");
    put(&(36 + data).to_le_bytes());
    put(b"WAVEfmt ");
    put(&16u32.to_le_bytes());
    put(&fmt.to_le_bytes());
    put(&channels.to_le_bytes());
    put(&sample_rate.to_le_bytes());
    put(&(sample_rate * channels as u32 * bytes).to_le_bytes());
    put(&(channels * bytes as u16).to_le_bytes());
    put(&WAV_BITS.to_le_bytes());
    put(b"data");
    put(&data.to_le_bytes());
    h
}

/// Interleave planar f32 into storage-format WAV bytes.
pub fn wav_encode(planar: &[&[f32]], out: &mut Vec<u8>) {
    let frames = planar.first().map_or(0, |c| c.len());
    for i in 0..frames {
        for c in planar {
            let s: Sample = crate::from_f32(c[i]);
            out.extend_from_slice(&s.to_le_bytes());
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WavInfo {
    pub channels: u16,
    pub sample_rate: u32,
    pub bits: u16,
    pub float: bool,
    pub data_offset: u64,
    pub frames: u64,
}

/// Parse a WAV header (16-bit PCM or 32-bit float). `h` must reach the start of the data chunk.
pub fn wav_parse(h: &[u8]) -> Option<WavInfo> {
    let u16_at = |i: usize| Some(u16::from_le_bytes(h.get(i..i + 2)?.try_into().ok()?));
    let u32_at = |i: usize| Some(u32::from_le_bytes(h.get(i..i + 4)?.try_into().ok()?));
    if h.get(0..4)? != b"RIFF" || h.get(8..12)? != b"WAVE" {
        return None;
    }
    let (mut i, mut fmt) = (12, None);
    while i + 8 <= h.len() {
        let (id, size) = (h.get(i..i + 4)?, u32_at(i + 4)? as usize);
        if id == b"fmt " {
            let tag = u16_at(i + 8)?;
            let tag = if tag == 0xFFFE { u16_at(i + 32)? } else { tag }; // WAVE_FORMAT_EXTENSIBLE
            fmt = Some((tag, u16_at(i + 10)?, u32_at(i + 12)?, u16_at(i + 22)?));
        } else if id == b"data" {
            let (tag, channels, sample_rate, bits) = fmt?;
            let float = match (tag, bits) {
                (1, 16) => false,
                (3, 32) => true,
                _ => return None,
            };
            let frames = (size / (channels as usize * bits as usize / 8)) as u64;
            return Some(WavInfo { channels, sample_rate, bits, float, data_offset: i as u64 + 8, frames });
        }
        i += 8 + size + (size & 1);
    }
    None
}

// ---- SMF --------------------------------------------------------------------------------

/// Ticks-per-beat and tempo that make one tick exactly one frame, so MIDI loops round-trip.
fn smf_timing(sample_rate: u32) -> (u16, u32) {
    (1..=64u32)
        .find(|d| 1_000_000u32.is_multiple_of(*d) && sample_rate.is_multiple_of(*d) && sample_rate / d <= 0x7FFF)
        .map_or((24_000, 500_000), |d| ((sample_rate / d) as u16, 1_000_000 / d))
}

pub fn smf_encode(events: &[LoopEvent], len: u64, sample_rate: u32) -> Vec<u8> {
    use midly::{num::*, *};
    let (tpb, tempo) = smf_timing(sample_rate);
    let mut track =
        vec![TrackEvent { delta: u28::new(0), kind: TrackEventKind::Meta(MetaMessage::Tempo(u24::new(tempo))) }];
    let mut last = 0u32;
    for e in events {
        if let Ok(live::LiveEvent::Midi { channel, message }) = live::LiveEvent::parse(&e.data[..e.len as usize]) {
            track
                .push(TrackEvent { delta: u28::new(e.offset - last), kind: TrackEventKind::Midi { channel, message } });
            last = e.offset;
        }
    }
    let end = (len as u32).saturating_sub(last);
    track.push(TrackEvent { delta: u28::new(end), kind: TrackEventKind::Meta(MetaMessage::EndOfTrack) });
    let mut smf = Smf::new(Header::new(Format::SingleTrack, Timing::Metrical(u15::new(tpb))));
    smf.tracks.push(track);
    let mut out = Vec::new();
    let _ = smf.write(&mut out); // writing to a Vec cannot fail
    out
}

pub fn smf_decode(bytes: &[u8], sample_rate: u32) -> Option<Vec<LoopEvent>> {
    use midly::*;
    let smf = Smf::parse(bytes).ok()?;
    let Timing::Metrical(tpb) = smf.header.timing else { return None };
    let (tpb, mut tempo) = (tpb.as_int() as u128, 500_000u128);
    let mut out = Vec::new();
    for track in &smf.tracks {
        let (mut ticks, mut frames) = (0u128, 0u128); // frames at the last tempo change, in ticks·µs
        for ev in track {
            ticks += ev.delta.as_int() as u128;
            frames += ev.delta.as_int() as u128 * tempo;
            match ev.kind {
                TrackEventKind::Meta(MetaMessage::Tempo(t)) => tempo = t.as_int() as u128,
                TrackEventKind::Midi { channel, message } => {
                    let mut data = Vec::with_capacity(3);
                    live::LiveEvent::Midi { channel, message }.write(&mut data).ok()?;
                    let mut e = LoopEvent {
                        offset: (frames * sample_rate as u128 / (tpb * 1_000_000)) as u32,
                        len: data.len().min(3) as u8,
                        data: [0; 3],
                    };
                    e.data[..e.len as usize].copy_from_slice(&data[..e.len as usize]);
                    out.push(e);
                }
                _ => {}
            }
        }
        let _ = ticks;
    }
    out.sort_by_key(|e| e.offset); // stable: keeps same-frame order
    Some(out)
}

// ---- save -------------------------------------------------------------------------------

/// Writes a session from export events: [`SessionWriter::snapshot`] for `Event::Snapshot`,
/// then [`SessionWriter::chunk`] for each `Event::Exported` until it returns `true`.
pub struct SessionWriter {
    dir: String,
    sample_rate: u32,
    loops: Vec<(u16, Kind, u64)>,
    midi: BTreeMap<u16, Vec<LoopEvent>>,
    buf: Vec<u8>,
}

impl SessionWriter {
    pub fn new(dir: &str) -> Self {
        SessionWriter {
            dir: dir.into(),
            sample_rate: 48_000,
            loops: Vec::new(),
            midi: BTreeMap::new(),
            buf: Vec::new(),
        }
    }

    pub fn snapshot<S: Storage>(&mut self, st: &mut S, snap: &Snapshot) -> Result<(), Error<S::Error>> {
        let json = serde_json::to_vec_pretty(snap).map_err(|_| Error::Format("json"))?;
        st.write_all(&format!("{}/session.json", self.dir), &json)?;
        self.sample_rate = snap.sample_rate;
        self.loops = snap.loops.iter().map(|l| (l.slot, l.kind, l.len)).collect();
        for l in &snap.loops {
            let path = loop_path(&self.dir, l.slot, l.kind);
            match l.kind {
                Kind::Audio => st.write_all(&path, &wav_header(snap.channels, snap.sample_rate, l.len))?,
                Kind::Midi => drop(self.midi.insert(l.slot, Vec::new())),
            }
        }
        Ok(())
    }

    /// Returns `Ok(true)` once the export is complete and every file is written.
    pub fn chunk<S: Storage>(&mut self, st: &mut S, c: &crate::Chunk) -> Result<bool, Error<S::Error>> {
        if c.is_end() {
            for (&slot, events) in &self.midi {
                let len = self.loops.iter().find(|l| l.0 == slot).map_or(0, |l| l.2);
                st.write_all(&loop_path(&self.dir, slot, Kind::Midi), &smf_encode(events, len, self.sample_rate))?;
            }
            return Ok(true);
        }
        if let Some(m) = self.midi.get_mut(&c.slot) {
            m.extend_from_slice(&c.midi);
        }
        if c.frames > 0 {
            let chans: Vec<&[f32]> = (0..c.channels()).map(|i| c.channel(i)).collect();
            self.buf.clear();
            wav_encode(&chans, &mut self.buf);
            st.append(&loop_path(&self.dir, c.slot, Kind::Audio), &self.buf)?;
        }
        Ok(false)
    }
}

// ---- load -------------------------------------------------------------------------------

/// Reads a session back as an import: send `Command::Import(snapshot)`, then a
/// `Command::Chunk` for every chunk [`SessionReader::next`] fills, then `Command::ImportDone`.
pub struct SessionReader {
    dir: String,
    loops: Vec<(u16, Kind, u64)>,
    sample_rate: u32,
    i: usize,
    off: u64,
    wav: Option<WavInfo>,
    midi: Vec<LoopEvent>,
    buf: Vec<u8>,
}

impl SessionReader {
    pub fn open<S: Storage>(st: &mut S, dir: &str, cfg: &Config) -> Result<(Self, Snapshot), Error<S::Error>> {
        let json = st.read_all(&format!("{dir}/session.json"))?;
        let mut snap: Snapshot = serde_json::from_slice(&json).map_err(|_| Error::Format("session.json"))?;
        // Fit the engine's shape: drop slots it does not have, pad or trim scenes.
        snap.loops.retain(|l| (l.slot as usize) < cfg.slots);
        snap.loops.truncate(cfg.slots);
        snap.scenes.resize(cfg.scenes, SceneMeta::default());
        for sc in &mut snap.scenes {
            sc.slots.resize(cfg.slots, SceneSlot::default());
        }
        let loops = snap.loops.iter().map(|l| (l.slot, l.kind, l.len)).collect();
        let r = SessionReader {
            dir: dir.into(),
            loops,
            sample_rate: snap.sample_rate,
            i: 0,
            off: 0,
            wav: None,
            midi: Vec::new(),
            buf: Vec::new(),
        };
        Ok((r, snap))
    }

    /// Fill `c` with the next piece of loop data. Returns `Ok(false)` when there is no more.
    pub fn next<S: Storage>(&mut self, st: &mut S, c: &mut crate::Chunk) -> Result<bool, Error<S::Error>> {
        c.frames = 0;
        c.midi.clear();
        while let Some(&(slot, kind, len)) = self.loops.get(self.i) {
            let path = loop_path(&self.dir, slot, kind);
            c.slot = slot;
            c.offset = self.off;
            if kind == Kind::Midi {
                if self.off == 0 {
                    let bytes = st.read_all(&path)?;
                    self.midi = smf_decode(&bytes, self.sample_rate).ok_or(Error::Format("midi"))?;
                }
                let from = self.off as usize;
                let n = (self.midi.len() - from).min(c.midi.capacity());
                c.midi.extend_from_slice(&self.midi[from..from + n]);
                self.off += n as u64;
                if self.off as usize >= self.midi.len() {
                    self.next_loop();
                }
                if n > 0 {
                    return Ok(true);
                }
                continue;
            }
            let wav = match self.wav {
                Some(w) => w,
                None => {
                    let mut h = [0u8; 512];
                    let n = st.read_at(&path, 0, &mut h)?;
                    let w = wav_parse(&h[..n]).ok_or(Error::Format("wav"))?;
                    self.wav = Some(w);
                    w
                }
            };
            let frames = (len.min(wav.frames) - self.off.min(len.min(wav.frames))).min(c.capacity() as u64) as usize;
            if frames == 0 {
                self.next_loop();
                continue;
            }
            let (wch, bps) = (wav.channels as usize, wav.bits as usize / 8);
            self.buf.resize(frames * wch * bps, 0);
            let at = wav.data_offset + self.off * (wch * bps) as u64;
            let mut got = 0;
            while got < self.buf.len() {
                let n = st.read_at(&path, at + got as u64, &mut self.buf[got..])?;
                if n == 0 {
                    return Err(Error::Format("wav truncated"));
                }
                got += n;
            }
            let cap = c.capacity();
            for ch in 0..c.channels() {
                let src = ch % wch;
                for f in 0..frames {
                    let i = (f * wch + src) * bps;
                    c.audio[ch * cap + f] = if wav.float {
                        f32::from_le_bytes(self.buf[i..i + 4].try_into().unwrap_or_default())
                    } else {
                        i16::from_le_bytes([self.buf[i], self.buf[i + 1]]) as f32 / 32768.0
                    };
                }
            }
            c.frames = frames;
            self.off += frames as u64;
            return Ok(true);
        }
        Ok(false)
    }

    fn next_loop(&mut self) {
        self.i += 1;
        self.off = 0;
        self.wav = None;
        self.midi.clear();
    }
}
