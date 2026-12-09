//! Plain ALSA: cpal for audio, midir virtual sequencer ports for MIDI. Capture and playback
//! are separate streams joined by a ring; the playback callback runs the engine.
use crate::rt::{MAX_CHANNELS, Rt};
use crate::{Backend, Opts};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{BufferSize, Device, DeviceId, FromSample, HostId, SampleFormat, SizedSample, Stream, StreamConfig};
use midir::os::unix::{VirtualInput, VirtualOutput};
use midir::{MidiInput, MidiInputConnection, MidiOutput};
use rtrb::{Consumer, Producer, RingBuffer};
use std::io::Read;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::thread::JoinHandle;
use std::time::Duration;
use uphonor_core::Port;

/// Engine block size; longer device periods are processed in pieces.
const BLOCK: usize = 1024;
const RING_FRAMES: usize = 16384;

pub struct Alsa {
    _streams: [Stream; 2],
    _midi_in: Vec<MidiInputConnection<()>>,
    midi_out: Option<JoinHandle<()>>,
    stop: Arc<AtomicBool>,
    latency: Arc<AtomicU32>,
    /// Running mean of the sampled latency, and the value last reported.
    mean: f64,
    reported: u32,
}

/// What the playback callback owns.
struct Play {
    rt: Rt,
    channels: usize,
    audio_in: Consumer<f32>,
    in_channels: usize,
    /// Frames per capture period, to tell normal ring fill from runaway.
    in_period: Arc<AtomicU32>,
    in_delay: Arc<AtomicU32>,
    latency: Arc<AtomicU32>,
    midi_in: Vec<(Consumer<[u8; 4]>, Port)>,
    midi_out: Producer<u8>,
    rate: f64,
    ins: Vec<Vec<f32>>,
    outs: Vec<Vec<f32>>,
}

/// Calls `$f` with `$t` bound to the Rust sample type of an ALSA sample format.
macro_rules! sample_format {
    ($fmt:expr, $t:ident => $f:expr) => {
        match $fmt {
            SampleFormat::F32 => {
                type $t = f32;
                $f
            }
            SampleFormat::I16 => {
                type $t = i16;
                $f
            }
            SampleFormat::I32 => {
                type $t = i32;
                $f
            }
            SampleFormat::I24 => {
                type $t = cpal::I24;
                $f
            }
            f => Err(format!("unsupported sample format {f}")),
        }
    };
}

pub fn start(o: &Opts, build: &mut dyn FnMut(u32) -> Rt) -> Result<Box<dyn Backend>, String> {
    let host = cpal::host_from_id(HostId::Alsa).map_err(|e| e.to_string())?;
    let (input, output) = match &o.device {
        Some(id) => {
            let d = host.device_by_id(&DeviceId::new(HostId::Alsa, id));
            let d = d.ok_or_else(|| format!("no ALSA device {id}; try one of:\n{}", list(&host)))?;
            (d.clone(), d)
        }
        None => (
            host.default_input_device().ok_or("no default ALSA input")?,
            host.default_output_device().ok_or("no default ALSA output")?,
        ),
    };
    let e = |e: cpal::Error| e.to_string();
    let out_cfg = output.default_output_config().map_err(e)?;
    let in_cfg = input.default_input_config().map_err(e)?;
    let rate = out_cfg.sample_rate();
    let buffer_size = o.frames.map_or(BufferSize::Default, BufferSize::Fixed);
    let config = |c: &cpal::SupportedStreamConfig| StreamConfig { sample_rate: rate, buffer_size, ..c.config() };

    let (in_tx, in_rx) = RingBuffer::new(RING_FRAMES * in_cfg.channels() as usize);
    let (mout_tx, mout_rx) = RingBuffer::new(64 * 1024);
    let (in_period, in_delay, latency) = (Arc::default(), Arc::default(), Arc::new(AtomicU32::new(u32::MAX)));
    let mut midi_in = Vec::new();
    let mut conns = Vec::new();
    for (name, port) in [("control_in", Port::Control), ("instrument_in", Port::Instrument)] {
        let (mut tx, rx) = RingBuffer::<[u8; 4]>::new(1024);
        let mi = MidiInput::new(&o.name).map_err(|e| e.to_string())?;
        let cb = move |_: u64, b: &[u8], _: &mut ()| {
            // shortcut: events land at the start of the next block (jitter up to one period);
            // map the timestamps to frames if that is audible.
            if (1..=3).contains(&b.len()) {
                let mut m = [b.len() as u8, 0, 0, 0];
                m[1..=b.len()].copy_from_slice(b);
                let _ = tx.push(m);
            }
        };
        conns.push(mi.create_virtual(name, cb, ()).map_err(|e| e.to_string())?);
        midi_in.push((rx, port));
    }
    let mut outs = Vec::new();
    for name in ["control_out", "instrument_out"] {
        let mo = MidiOutput::new(&o.name).map_err(|e| e.to_string())?;
        outs.push(mo.create_virtual(name).map_err(|e| e.to_string())?);
    }

    let play = Play {
        rt: build(rate),
        channels: o.channels,
        audio_in: in_rx,
        in_channels: in_cfg.channels() as usize,
        in_period: Arc::clone(&in_period),
        in_delay: Arc::clone(&in_delay),
        latency: Arc::clone(&latency),
        midi_in,
        midi_out: mout_tx,
        rate: rate as f64,
        ins: vec![vec![0.0; BLOCK]; o.channels],
        outs: vec![vec![0.0; BLOCK]; o.channels],
    };
    let capture = Capture { tx: in_tx, period: in_period, delay: in_delay, rate: rate as f64 };
    let in_stream = sample_format!(in_cfg.sample_format(), T => capture.build::<T>(&input, &config(&in_cfg)))?;
    let out_stream = sample_format!(out_cfg.sample_format(), T => play.build::<T>(&output, &config(&out_cfg)))?;
    in_stream.play().map_err(e)?;
    out_stream.play().map_err(e)?;

    let stop = Arc::new(AtomicBool::new(false));
    let s = Arc::clone(&stop);
    let midi_out = std::thread::spawn(move || send_midi(mout_rx, outs, &s));
    let name = |d: &Device| d.id().map(|i| i.to_string()).unwrap_or_default();
    eprintln!(
        "alsa: {rate} Hz, in {} ({} ch {}), out {} ({} ch {})",
        name(&input),
        in_cfg.channels(),
        in_cfg.sample_format(),
        name(&output),
        out_cfg.channels(),
        out_cfg.sample_format()
    );
    Ok(Box::new(Alsa {
        _streams: [in_stream, out_stream],
        _midi_in: conns,
        midi_out: Some(midi_out),
        stop,
        latency,
        mean: 0.0,
        reported: u32::MAX,
    }))
}

fn list(host: &cpal::Host) -> String {
    let Ok(devices) = host.devices() else { return String::new() };
    let line = |d: Device| Some(format!("  {}  {}", d.id().ok()?.id(), d.description().ok()?.name()));
    devices.filter_map(line).collect::<Vec<_>>().join("\n")
}

struct Capture {
    tx: Producer<f32>,
    period: Arc<AtomicU32>,
    delay: Arc<AtomicU32>,
    rate: f64,
}

impl Capture {
    fn build<T: SizedSample>(mut self, d: &Device, c: &StreamConfig) -> Result<Stream, String>
    where
        f32: FromSample<T>,
    {
        let ch = c.channels as usize;
        let cb = move |data: &[T], info: &cpal::InputCallbackInfo| {
            let t = info.timestamp();
            self.delay.store(((t.callback - t.capture).as_secs_f64() * self.rate) as u32, Ordering::Relaxed);
            self.period.store((data.len() / ch) as u32, Ordering::Relaxed);
            for &s in data.iter().take(self.tx.slots()) {
                let _ = self.tx.push(s.to_sample::<f32>());
            }
        };
        d.build_input_stream(*c, cb, |e| eprintln!("alsa capture: {e}"), None).map_err(|e| e.to_string())
    }
}

impl Play {
    fn build<T: SizedSample + FromSample<f32>>(mut self, d: &Device, c: &StreamConfig) -> Result<Stream, String> {
        let ch = c.channels as usize;
        let cb = move |data: &mut [T], info: &cpal::OutputCallbackInfo| {
            let t = info.timestamp();
            let n = data.len() / ch;
            let fill = self.audio_in.slots() / self.in_channels;
            // Capture can run ahead at startup (or drift on a second card): drop what a
            // normal period of slack can't explain, else the loop latency keeps growing.
            let in_period = self.in_period.load(Ordering::Relaxed) as usize;
            let slack = n + 2 * in_period;
            if fill > slack {
                let skip = (fill - n) * self.in_channels;
                self.audio_in.read_chunk(skip).map(|c| c.commit_all()).ok();
            }
            let fill = self.audio_in.slots() / self.in_channels;
            let out_delay = ((t.playback - t.callback).as_secs_f64() * self.rate) as u32;
            let rt = out_delay + fill as u32 + self.in_delay.load(Ordering::Relaxed);
            if in_period > 0 {
                self.latency.store(rt, Ordering::Relaxed);
            }
            for (rx, port) in &mut self.midi_in {
                while let Ok(m) = rx.pop() {
                    self.rt.push_midi(0, *port, &m[1..=m[0] as usize]);
                }
            }
            for frames in data.chunks_mut(BLOCK * ch) {
                self.block(frames, ch);
            }
        };
        d.build_output_stream(*c, cb, |e| eprintln!("alsa playback: {e}"), None).map_err(|e| e.to_string())
    }

    /// Run the engine over one piece of an interleaved playback period.
    fn block<T: SizedSample + FromSample<f32>>(&mut self, data: &mut [T], ch: usize) {
        let (n, ich) = (data.len() / ch, self.in_channels);
        let got = (self.audio_in.slots() / ich).min(n);
        for b in &mut self.ins {
            b[got..n].fill(0.0); // underrun: silence
        }
        if let Ok(chunk) = self.audio_in.read_chunk(got * ich) {
            let (a, b) = chunk.as_slices();
            for (i, s) in a.iter().chain(b).enumerate() {
                let (f, c) = (i / ich, i % ich);
                // Engine input c reads device channel c % ich, so mono capture feeds them all.
                for k in (c..self.channels).step_by(ich) {
                    self.ins[k][f] = *s;
                }
            }
            chunk.commit_all();
        }
        let mut ins: [&[f32]; MAX_CHANNELS] = Default::default();
        for (d, b) in ins.iter_mut().zip(&self.ins) {
            *d = &b[..n];
        }
        let mut outs: [&mut [f32]; MAX_CHANNELS] = Default::default();
        for (d, b) in outs.iter_mut().zip(self.outs.iter_mut()) {
            *d = &mut b[..n];
        }
        let c = self.channels;
        self.rt.process(&ins[..c], &mut outs[..c]);
        for (i, s) in data.iter_mut().enumerate() {
            *s = T::from_sample(self.outs[(i % ch) % c][i / ch]);
        }
        for (_, port, b) in self.rt.midi_out.iter() {
            // One chunk per message, so the reader never sees half of one.
            if let Ok(len) = u16::try_from(b.len())
                && let Ok(w) = self.midi_out.write_chunk_uninit(3 + b.len())
            {
                let [lo, hi] = len.to_le_bytes();
                w.fill_from_iter([port as u8, lo, hi].into_iter().chain(b.iter().copied()));
            }
        }
    }
}

/// Forward the playback thread's MIDI to the sequencer ports.
fn send_midi(mut rx: Consumer<u8>, mut outs: Vec<midir::MidiOutputConnection>, stop: &AtomicBool) {
    // shortcut: sent up to a period + 1 ms late (MIDI clock out jitters accordingly);
    // schedule with sequencer timestamps if that matters.
    let (mut h, mut msg) = ([0u8; 3], Vec::new());
    while !stop.load(Ordering::Relaxed) {
        while rx.read_exact(&mut h).is_ok() {
            msg.resize(u16::from_le_bytes([h[1], h[2]]) as usize, 0);
            if rx.read_exact(&mut msg).is_ok() {
                let _ = outs[(h[0] == Port::Instrument as u8) as usize].send(&msg);
            }
        }
        std::thread::sleep(Duration::from_millis(1));
    }
}

impl Backend for Alsa {
    fn round_trip(&mut self) -> Option<u32> {
        let l = self.latency.load(Ordering::Relaxed);
        if l == u32::MAX {
            return None;
        }
        // The ring fill saws by a period with the capture/playback phase: average it
        // (polled every few ms, so ~1/3 s) and only report real changes.
        self.mean += (l as f64 - self.mean) / if self.reported == u32::MAX { 1.0 } else { 64.0 };
        let m = self.mean.round() as u32;
        (m.abs_diff(self.reported) > 64).then(|| {
            self.reported = m;
            m
        })
    }
}

impl Drop for Alsa {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        self.midi_out.take().map(JoinHandle::join);
    }
}
