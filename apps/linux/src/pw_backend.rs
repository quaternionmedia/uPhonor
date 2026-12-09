//! Native PipeWire backend: one `pw_filter` node with audio and MIDI ports, processed on
//! PipeWire's real-time data thread. The safe `pipewire` API has no filter, so this uses `-sys`.
use crate::rt::{MAX_CHANNELS, Rt};
use crate::{Backend, Opts};
use pipewire::properties::{PropertiesBox, properties};
use pipewire::spa::sys as spa;
use pipewire::sys as pw;
use std::cell::UnsafeCell;
use std::ffi::{CStr, CString, c_void};
use std::ptr::{null, null_mut};
use std::slice;
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use uphonor_core::Port;

const MAX_FRAMES: usize = 8192;
const SEQUENCE: u32 = spa::SPA_TYPE_Sequence;
const BYTES: u32 = spa::SPA_TYPE_Bytes;

/// A PipeWire latency range `[min, max]`: quantum multiples + frames + nanoseconds.
#[derive(Clone, Copy, Default, Debug, PartialEq)]
struct Latency {
    quantum: [f32; 2],
    rate: [i32; 2],
    ns: [i64; 2],
}

impl Latency {
    fn combine(self, o: Latency) -> Latency {
        Latency {
            quantum: [self.quantum[0].min(o.quantum[0]), self.quantum[1].max(o.quantum[1])],
            rate: [self.rate[0].min(o.rate[0]), self.rate[1].max(o.rate[1])],
            ns: [self.ns[0].min(o.ns[0]), self.ns[1].max(o.ns[1])],
        }
    }
}

#[derive(Default)]
struct Shared {
    rate: AtomicU32,
    quantum: AtomicU32,
    /// The engine, handed to the data thread once the graph rate is known.
    rt: AtomicPtr<Rt>,
    /// Capture latency of in_1 and playback latency of out_1.
    latency: Mutex<[Latency; 2]>,
    changed: AtomicBool,
}

#[derive(Default)]
struct Ports {
    audio_in: Vec<*mut c_void>,
    audio_out: Vec<*mut c_void>,
    midi_in: Vec<(*mut c_void, Port)>,
    midi_out: Vec<(*mut c_void, Port)>,
}

impl Ports {
    /// Every port with its direction: inputs first, so in_1 is 0.
    fn all(&self) -> impl Iterator<Item = (*mut c_void, u32)> + '_ {
        let (i, o) = (spa::SPA_DIRECTION_INPUT, spa::SPA_DIRECTION_OUTPUT);
        let ins = self.audio_in.iter().copied().chain(self.midi_in.iter().map(|p| p.0));
        let outs = self.audio_out.iter().copied().chain(self.midi_out.iter().map(|p| p.0));
        ins.map(move |p| (p, i)).chain(outs.map(move |p| (p, o)))
    }
}

/// Owned by the data thread.
struct Dsp {
    rt: Option<Box<Rt>>,
    zero: Vec<f32>,
    scratch: Vec<Vec<f32>>,
}

struct Ctx {
    shared: Arc<Shared>,
    /// PipeWire 1.4 carries MIDI as UMP; older versions as MIDI 1.0 bytes.
    ump: bool,
    filter: *mut pw::pw_filter,
    ports: Ports,
    /// Latency per port (as [`Ports::all`]) and direction, as reported by the graph.
    latency: Mutex<Vec<[Latency; 2]>>,
    dsp: UnsafeCell<Dsp>,
}

pub struct PipeWire {
    tl: *mut pw::pw_thread_loop,
    filter: *mut pw::pw_filter,
    ctx: *mut Ctx,
    shared: Arc<Shared>,
}

static EVENTS: pw::pw_filter_events = pw::pw_filter_events {
    version: pw::PW_VERSION_FILTER_EVENTS,
    destroy: None,
    state_changed: None,
    io_changed: None,
    param_changed: Some(on_param),
    add_buffer: None,
    remove_buffer: None,
    process: Some(on_process),
    drained: None,
    command: None,
};

pub fn start(o: &Opts, build: &mut dyn FnMut(u32) -> Rt) -> Result<Box<dyn Backend>, String> {
    pipewire::init();
    let shared = Arc::new(Shared::default());
    let dsp = Dsp { rt: None, zero: vec![0.0; MAX_FRAMES], scratch: vec![vec![0.0; MAX_FRAMES]; o.channels] };
    // SAFETY: pw_get_library_version returns a static C string.
    let version = unsafe { CStr::from_ptr(pw::pw_get_library_version()) }.to_string_lossy().into_owned();
    let mut v = version.split('.').map(|x| x.parse::<u32>().unwrap_or(0));
    let ump = (v.next().unwrap_or(0), v.next().unwrap_or(0)) >= (1, 4);
    let ports = Ports::default();
    let ctx =
        Ctx { shared: shared.clone(), ump, filter: null_mut(), ports, latency: Mutex::default(), dsp: dsp.into() };
    let ctx = Box::into_raw(Box::new(ctx));
    let name = CString::new(o.name.as_str()).map_err(|e| e.to_string())?;
    // SAFETY: plain libpipewire calls; the thread loop is not running until everything is set up.
    unsafe {
        let tl = pw::pw_thread_loop_new(name.as_ptr(), null());
        if tl.is_null() {
            drop(Box::from_raw(ctx));
            return Err("cannot create a PipeWire loop".into());
        }
        let props = properties! {
            *pipewire::keys::MEDIA_TYPE => "Audio",
            *pipewire::keys::MEDIA_CATEGORY => "Filter",
            *pipewire::keys::MEDIA_ROLE => "DSP",
            *pipewire::keys::NODE_NAME => o.name.as_str(),
            *pipewire::keys::NODE_DESCRIPTION => "uPhonor looper",
            *pipewire::keys::NODE_ALWAYS_PROCESS => "true",
        };
        let loop_ = pw::pw_thread_loop_get_loop(tl);
        let filter = pw::pw_filter_new_simple(loop_, name.as_ptr(), props.into_raw(), &EVENTS, ctx.cast());
        let b = PipeWire { tl, filter, ctx, shared };
        if filter.is_null() {
            return Err("cannot create the PipeWire filter (is PipeWire running?)".into());
        }
        let port = |dir, name: &str, dsp: &str| {
            let p: PropertiesBox = properties! {
                *pipewire::keys::FORMAT_DSP => dsp,
                *pipewire::keys::PORT_NAME => name,
            };
            let flags = pw::pw_filter_port_flags_PW_FILTER_PORT_FLAG_MAP_BUFFERS;
            pw::pw_filter_add_port(filter, dir, flags, 8, p.into_raw(), null_mut(), 0)
        };
        let (input, output) = (spa::SPA_DIRECTION_INPUT, spa::SPA_DIRECTION_OUTPUT);
        let (audio, midi) = ("32 bit float mono audio", if ump { "32 bit raw UMP" } else { "8 bit raw midi" });
        let ports = Ports {
            audio_in: (1..=o.channels).map(|i| port(input, &format!("in_{i}"), audio)).collect(),
            audio_out: (1..=o.channels).map(|i| port(output, &format!("out_{i}"), audio)).collect(),
            midi_in: vec![
                (port(input, "control_in", midi), Port::Control),
                (port(input, "instrument_in", midi), Port::Instrument),
            ],
            midi_out: vec![
                (port(output, "control_out", midi), Port::Control),
                (port(output, "instrument_out", midi), Port::Instrument),
            ],
        };
        let all = ports.audio_in.iter().chain(&ports.audio_out);
        if all.chain(ports.midi_in.iter().chain(&ports.midi_out).map(|p| &p.0)).any(|p| p.is_null()) {
            return Err("cannot add PipeWire ports".into());
        }
        (*ctx).latency = Mutex::new(vec![[Latency::default(); 2]; ports.all().count()]);
        (*ctx).ports = ports;
        (*ctx).filter = filter;
        // Custom latency: the default algorithm doesn't tell us the numbers, so on_param redoes it.
        let flags = pw::pw_filter_flags_PW_FILTER_FLAG_RT_PROCESS | pw::pw_filter_flags_PW_FILTER_FLAG_CUSTOM_LATENCY;
        if pw::pw_filter_connect(filter, flags, null_mut(), 0) < 0 {
            return Err("cannot connect the PipeWire filter".into());
        }
        if pw::pw_thread_loop_start(tl) < 0 {
            return Err("cannot start the PipeWire loop".into());
        }
        // The graph rate is only known once the node runs.
        let t = Instant::now();
        while b.shared.rate.load(Ordering::Acquire) == 0 {
            if t.elapsed() > Duration::from_secs(5) {
                return Err("the PipeWire node was never scheduled".into());
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let rate = b.shared.rate.load(Ordering::Acquire);
        b.shared.rt.store(Box::into_raw(Box::new(build(rate))), Ordering::Release);
        eprintln!("pipewire {version}: {rate} Hz, {} frames", b.shared.quantum.load(Ordering::Relaxed));
        b.shared.changed.store(true, Ordering::Relaxed);
        Ok(Box::new(b))
    }
}

impl Backend for PipeWire {
    fn round_trip(&mut self) -> Option<u32> {
        let s = &self.shared;
        if !s.changed.swap(false, Ordering::Relaxed) {
            return None;
        }
        let (q, r) = (s.quantum.load(Ordering::Relaxed) as f32, s.rate.load(Ordering::Relaxed) as i64);
        let l = *s.latency.lock().unwrap();
        let frames = |l: &Latency| (l.quantum[1] * q) as i64 + l.rate[1] as i64 + l.ns[1] * r / 1_000_000_000;
        Some(l.iter().map(frames).sum::<i64>().max(0) as u32)
    }
}

impl Drop for PipeWire {
    fn drop(&mut self) {
        // SAFETY: the filter is destroyed under the loop lock before the loop and context go.
        unsafe {
            pw::pw_thread_loop_lock(self.tl);
            if !self.filter.is_null() {
                pw::pw_filter_destroy(self.filter);
            }
            pw::pw_thread_loop_unlock(self.tl);
            pw::pw_thread_loop_stop(self.tl);
            pw::pw_thread_loop_destroy(self.tl);
            drop(Box::from_raw(self.ctx));
            let rt = self.shared.rt.swap(null_mut(), Ordering::Acquire);
            if !rt.is_null() {
                drop(Box::from_raw(rt));
            }
        }
    }
}

unsafe extern "C" fn on_process(data: *mut c_void, pos: *mut spa::spa_io_position) {
    // SAFETY: data is our Ctx, alive until the filter is destroyed; Dsp is only touched here.
    let (ctx, pos) = unsafe { (&*(data as *const Ctx), pos.as_ref()) };
    let Some(pos) = pos else { return };
    let Dsp { rt, zero, scratch } = unsafe { &mut *ctx.dsp.get() };
    let n = (pos.clock.duration as usize).min(MAX_FRAMES);
    ctx.shared.quantum.store(n as u32, Ordering::Relaxed);
    ctx.shared.rate.store(pos.clock.rate.denom, Ordering::Release);
    // shortcut: the engine keeps the rate it started at; a graph rate change would detune loops.
    if rt.is_none() {
        let p = ctx.shared.rt.swap(null_mut(), Ordering::Acquire);
        if !p.is_null() {
            *rt = Some(unsafe { Box::from_raw(p) });
        }
    }
    unsafe {
        for &(port, kind) in &ctx.ports.midi_in {
            let b = pw::pw_filter_dequeue_buffer(port);
            if b.is_null() {
                continue;
            }
            if let (Some(rt), Some(d)) = (rt.as_deref_mut(), data_of(b)) {
                let c = &*d.chunk;
                let off = c.offset as usize % d.maxsize.max(1) as usize;
                let len = (c.size as usize).min(d.maxsize as usize - off);
                let bytes = slice::from_raw_parts((d.data as *const u8).add(off), len);
                read_sequence(bytes, &mut |f, m| rt.push_midi(f, kind, m));
            }
            pw::pw_filter_queue_buffer(port, b);
        }
        let mut ins: [&[f32]; MAX_CHANNELS] = Default::default();
        for (d, &p) in ins.iter_mut().zip(&ctx.ports.audio_in) {
            let b = pw::pw_filter_get_dsp_buffer(p, n as u32) as *const f32;
            *d = if b.is_null() { &zero[..n] } else { slice::from_raw_parts(b, n) };
        }
        let mut outs: [&mut [f32]; MAX_CHANNELS] = Default::default();
        for ((d, &p), s) in outs.iter_mut().zip(&ctx.ports.audio_out).zip(scratch.iter_mut()) {
            let b = pw::pw_filter_get_dsp_buffer(p, n as u32) as *mut f32;
            *d = if b.is_null() { &mut s[..n] } else { slice::from_raw_parts_mut(b, n) };
        }
        let (ni, no) = (ctx.ports.audio_in.len(), ctx.ports.audio_out.len());
        match rt.as_deref_mut() {
            Some(rt) => rt.process(&ins[..ni], &mut outs[..no]),
            None => outs.iter_mut().for_each(|o| o.fill(0.0)),
        }
        for &(port, kind) in &ctx.ports.midi_out {
            let b = pw::pw_filter_dequeue_buffer(port);
            if b.is_null() {
                continue;
            }
            if let Some(d) = data_of(b) {
                let out = slice::from_raw_parts_mut(d.data as *mut u8, d.maxsize as usize);
                let last = n.saturating_sub(1) as u32;
                let ev = rt.iter().flat_map(|rt| rt.midi_out.iter()).filter(|e| e.1 == kind);
                let c = &mut *d.chunk;
                (c.offset, c.stride) = (0, 1);
                c.size = write_sequence(out, ctx.ump, ev.map(|(f, _, m)| (f.min(last), m))) as u32;
            }
            pw::pw_filter_queue_buffer(port, b);
        }
    }
}

/// The first data plane of a buffer, if it is mapped.
unsafe fn data_of<'a>(b: *mut pw::pw_buffer) -> Option<&'a mut spa::spa_data> {
    // SAFETY: b came from pw_filter_dequeue_buffer.
    unsafe {
        let buf = (*b).buffer.as_mut()?;
        let d = buf.datas.as_mut().filter(|_| buf.n_datas > 0)?;
        (!d.data.is_null() && !d.chunk.is_null()).then_some(d)
    }
}

/// PipeWire's default latency algorithm, keeping the numbers: what one side of the node
/// reports is combined and published on the other side.
unsafe extern "C" fn on_param(data: *mut c_void, port: *mut c_void, id: u32, param: *const spa::spa_pod) {
    if id != spa::SPA_PARAM_Latency || param.is_null() {
        return;
    }
    // SAFETY: data is our Ctx; param is a valid pod of size + 8 bytes. Runs on the loop thread.
    let (ctx, pod) =
        unsafe { (&*(data as *const Ctx), slice::from_raw_parts(param.cast(), 8 + (*param).size as usize)) };
    let Some((dir, l)) = parse_latency(pod) else { return };
    let ports: Vec<_> = ctx.ports.all().collect();
    let Some(i) = ports.iter().position(|p| p.0 == port) else { return };
    let mut lat = ctx.latency.lock().unwrap();
    let d = dir as usize & 1;
    lat[i][d] = l;
    let others = ports.iter().zip(lat.iter()).filter(|(p, _)| p.1 != dir);
    let sum = others.map(|(_, l)| l[d]).reduce(Latency::combine).unwrap_or_default();
    let pod = latency_pod(dir, &sum);
    for &(p, _) in ports.iter().filter(|p| p.1 == dir) {
        let mut params = [pod.as_ptr() as *const spa::spa_pod];
        // SAFETY: p is one of our ports and pod a valid Latency object.
        unsafe { pw::pw_filter_update_params(ctx.filter, p, params.as_mut_ptr(), 1) };
    }
    // Round trip: capture latency into in_1 + playback latency out of out_1.
    let out_1 = ctx.ports.audio_in.len() + ctx.ports.midi_in.len();
    let (output, input) = (spa::SPA_DIRECTION_OUTPUT as usize, spa::SPA_DIRECTION_INPUT as usize);
    *ctx.shared.latency.lock().unwrap() = [lat[0][output], lat[out_1][input]];
    ctx.shared.changed.store(true, Ordering::Relaxed);
}

fn u32_at(b: &[u8], i: usize) -> Option<u32> {
    Some(u32::from_ne_bytes(b.get(i..i + 4)?.try_into().ok()?))
}

/// Walk a `spa_pod_sequence` of MIDI 1.0 bytes or UMP and call `f(frame, bytes)`.
fn read_sequence(b: &[u8], f: &mut dyn FnMut(u32, &[u8])) -> Option<()> {
    if u32_at(b, 4)? != SEQUENCE {
        return None;
    }
    let end = (8 + u32_at(b, 0)? as usize).min(b.len());
    let mut i = 16; // pod header + {unit, pad}
    while i + 16 <= end {
        let (frame, kind, len) = (u32_at(b, i)?, u32_at(b, i + 4)?, u32_at(b, i + 8)? as usize);
        let v = b.get(i + 16..i + 16 + len)?;
        match kind {
            spa::SPA_CONTROL_Midi => f(frame, v),
            spa::SPA_CONTROL_UMP => ump_to_midi(v, &mut |m| f(frame, m)),
            _ => {}
        }
        i += 16 + len.next_multiple_of(8);
    }
    Some(())
}

/// UMP system and MIDI 1.0 channel-voice packets to MIDI bytes.
// shortcut: sysex and MIDI 2.0 packets are dropped; needed for MIDI-2 gear or sysex loops.
fn ump_to_midi(v: &[u8], f: &mut dyn FnMut(&[u8])) {
    const WORDS: [usize; 16] = [1, 1, 1, 2, 2, 4, 1, 1, 2, 2, 2, 3, 3, 4, 4, 4];
    let mut w = v.as_chunks::<4>().0.iter().map(|c| u32::from_ne_bytes(*c));
    while let Some(x) = w.next() {
        let [mt, s, d1, d2] = x.to_be_bytes();
        let mt = mt >> 4;
        let n = match (mt, s) {
            (1, 0xF1 | 0xF3) => 2,
            (1, 0xF2) => 3,
            (1, _) => 1,
            (2, 0xC0..=0xDF) => 2,
            (2, _) => 3,
            _ => 0,
        };
        if n > 0 {
            f(&[s, d1, d2][..n]);
        }
        for _ in 1..WORDS[mt as usize] {
            w.next();
        }
    }
}

/// Write a `spa_pod_sequence` of MIDI events, as UMP or MIDI 1.0 bytes; returns its size.
/// Events that don't fit are dropped.
fn write_sequence<'a>(b: &mut [u8], ump: bool, ev: impl Iterator<Item = (u32, &'a [u8])>) -> usize {
    fn put(b: &mut [u8], i: usize, v: u32) {
        b[i..i + 4].copy_from_slice(&v.to_ne_bytes());
    }
    if b.len() < 16 {
        return 0;
    }
    let mut i = 16;
    let mut control = |b: &mut [u8], frame: u32, kind: u32, v: &[u8]| {
        let next = i + 16 + v.len().next_multiple_of(8);
        if next > b.len() {
            return false;
        }
        put(b, i, frame);
        put(b, i + 4, kind);
        put(b, i + 8, v.len() as u32);
        put(b, i + 12, BYTES);
        b[i + 16..i + 16 + v.len()].copy_from_slice(v);
        b[i + 16 + v.len()..next].fill(0);
        i = next;
        true
    };
    for (frame, m) in ev {
        let mut ok = true;
        if ump {
            midi_to_ump(m, &mut |p| {
                let mut w = [0u8; 8];
                p.iter().enumerate().for_each(|(j, x)| w[j * 4..j * 4 + 4].copy_from_slice(&x.to_ne_bytes()));
                ok = ok && control(b, frame, spa::SPA_CONTROL_UMP, &w[..p.len() * 4]);
            });
        } else {
            ok = control(b, frame, spa::SPA_CONTROL_Midi, m);
        }
        if !ok {
            break;
        }
    }
    put(b, 0, (i - 8) as u32);
    put(b, 4, SEQUENCE);
    b[8..16].fill(0);
    i
}

/// MIDI 1.0 bytes to UMP packets (group 0): system, MIDI 1.0 channel voice, 7-bit sysex.
fn midi_to_ump(m: &[u8], f: &mut dyn FnMut(&[u32])) {
    match *m {
        [0xF0, ref body @ .., 0xF7] => {
            let n = body.len().div_ceil(6).max(1);
            for (k, c) in (0..n).map(|k| (k, &body[k * 6..body.len().min(k * 6 + 6)])) {
                let status = match k {
                    _ if n == 1 => 0,
                    0 => 1,
                    _ if k == n - 1 => 3,
                    _ => 2,
                };
                let mut b = [0u8; 8];
                (b[0], b[1]) = (0x30, status << 4 | c.len() as u8);
                b[2..2 + c.len()].copy_from_slice(c);
                let w = |i: usize| u32::from_be_bytes(b[i..i + 4].try_into().unwrap());
                f(&[w(0), w(4)]);
            }
        }
        [s, ..] if s >= 0x80 && s != 0xF0 => {
            let d = |i| m.get(i).copied().unwrap_or(0);
            f(&[u32::from_be_bytes([if s < 0xF0 { 0x20 } else { 0x10 }, s, d(1), d(2)])]);
        }
        _ => {}
    }
}

/// The direction and range from a `SPA_PARAM_Latency` object.
fn parse_latency(b: &[u8]) -> Option<(u32, Latency)> {
    if u32_at(b, 4)? != spa::SPA_TYPE_Object {
        return None;
    }
    let end = (8 + u32_at(b, 0)? as usize).min(b.len());
    let (mut dir, mut l, mut i) = (None, Latency::default(), 16);
    while i + 16 <= end {
        let (key, len) = (u32_at(b, i)?, u32_at(b, i + 8)? as usize);
        let v = b.get(i + 16..i + 16 + len)?;
        let w = || v.get(..4)?.try_into().ok();
        let long = || Some(i64::from_ne_bytes(v.get(..8)?.try_into().ok()?));
        match key {
            spa::SPA_PARAM_LATENCY_direction => dir = w().map(u32::from_ne_bytes),
            spa::SPA_PARAM_LATENCY_minQuantum => l.quantum[0] = f32::from_ne_bytes(w()?),
            spa::SPA_PARAM_LATENCY_maxQuantum => l.quantum[1] = f32::from_ne_bytes(w()?),
            spa::SPA_PARAM_LATENCY_minRate => l.rate[0] = i32::from_ne_bytes(w()?),
            spa::SPA_PARAM_LATENCY_maxRate => l.rate[1] = i32::from_ne_bytes(w()?),
            spa::SPA_PARAM_LATENCY_minNs => l.ns[0] = long()?,
            spa::SPA_PARAM_LATENCY_maxNs => l.ns[1] = long()?,
            _ => {}
        }
        i += 16 + len.next_multiple_of(8);
    }
    Some((dir?, l))
}

/// A `SPA_PARAM_Latency` object, 8-byte aligned.
fn latency_pod(dir: u32, l: &Latency) -> Vec<u64> {
    let mut b = [8 + 7 * 24, spa::SPA_TYPE_Object, spa::SPA_TYPE_OBJECT_ParamLatency, spa::SPA_PARAM_Latency]
        .map(u32::to_ne_bytes)
        .concat();
    let mut prop = |key: u32, ty: u32, v: &[u8]| {
        b.extend([key, 0, v.len() as u32, ty].map(u32::to_ne_bytes).concat());
        b.extend(v);
        b.resize(b.len().next_multiple_of(8), 0);
    };
    prop(spa::SPA_PARAM_LATENCY_direction, spa::SPA_TYPE_Id, &dir.to_ne_bytes());
    prop(spa::SPA_PARAM_LATENCY_minQuantum, spa::SPA_TYPE_Float, &l.quantum[0].to_ne_bytes());
    prop(spa::SPA_PARAM_LATENCY_maxQuantum, spa::SPA_TYPE_Float, &l.quantum[1].to_ne_bytes());
    prop(spa::SPA_PARAM_LATENCY_minRate, spa::SPA_TYPE_Int, &l.rate[0].to_ne_bytes());
    prop(spa::SPA_PARAM_LATENCY_maxRate, spa::SPA_TYPE_Int, &l.rate[1].to_ne_bytes());
    prop(spa::SPA_PARAM_LATENCY_minNs, spa::SPA_TYPE_Long, &l.ns[0].to_ne_bytes());
    prop(spa::SPA_PARAM_LATENCY_maxNs, spa::SPA_TYPE_Long, &l.ns[1].to_ne_bytes());
    b.as_chunks::<8>().0.iter().map(|c| u64::from_ne_bytes(*c)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn midi_sequence_round_trip() {
        let mut buf = [0u8; 256];
        let ev: [(u32, &[u8]); 3] = [(0, &[0x90, 60, 100]), (5, &[0xC0, 3]), (9, &[0xF0, 1, 2, 3, 4, 5, 6, 7, 0xF7])];
        let n = write_sequence(&mut buf, false, ev.iter().copied());
        let mut got = Vec::new();
        read_sequence(&buf[..n], &mut |f, m| got.push((f, m.to_vec())));
        assert_eq!(got, ev.map(|(f, m)| (f, m.to_vec())));
        // too small: only what fits
        assert_eq!(write_sequence(&mut buf[..40], false, ev.iter().copied()), 40);
        // as UMP: channel messages come back, sysex (dropped on input) becomes two packets
        let n = write_sequence(&mut buf, true, ev.iter().copied());
        assert_eq!(n, 16 + 2 * 24 + 2 * 24);
        got.clear();
        read_sequence(&buf[..n], &mut |f, m| got.push((f, m.to_vec())));
        assert_eq!(got, [(0, vec![0x90, 60, 100]), (5, vec![0xC0, 3])]);
    }

    #[test]
    fn ump() {
        let mut got = Vec::new();
        let words: Vec<u8> = [0x2090_3C64u32, 0x20C0_0500, 0x10F8_0000, 0x3016_0102, 0x0304_0506, 0x2080_3C00]
            .iter()
            .flat_map(|w| w.to_ne_bytes())
            .collect();
        ump_to_midi(&words, &mut |m| got.push(m.to_vec()));
        assert_eq!(got, [vec![0x90, 0x3C, 0x64], vec![0xC0, 5], vec![0xF8], vec![0x80, 0x3C, 0]]);
    }

    #[test]
    fn sysex_to_ump() {
        let mut got = Vec::new();
        let mut f = |p: &[u32]| got.push(p.to_vec());
        midi_to_ump(&[0xF0, 0x7E, 0xF7], &mut f);
        midi_to_ump(&[0xF0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 0xF7], &mut f);
        midi_to_ump(&[0xF8], &mut f);
        assert_eq!(
            got,
            [
                vec![0x3001_7E00, 0],
                vec![0x3016_0102, 0x0304_0506],
                vec![0x3026_0708, 0x090A_0B0C],
                vec![0x3031_0D00, 0],
                vec![0x10F8_0000],
            ]
        );
    }

    #[test]
    fn latency() {
        let l = Latency { quantum: [0.5, 1.5], rate: [32, 64], ns: [-1, 2_000_000] };
        let pod: Vec<u8> = latency_pod(1, &l).iter().flat_map(|w| w.to_ne_bytes()).collect();
        assert_eq!(u32_at(&pod, 0), Some(pod.len() as u32 - 8));
        assert_eq!(parse_latency(&pod), Some((1, l)));
        let m = Latency { quantum: [1.0, 1.0], rate: [0, 100], ns: [0, 0] };
        assert_eq!(l.combine(m), Latency { quantum: [0.5, 1.5], rate: [0, 100], ns: [-1, 2_000_000] });
    }
}
