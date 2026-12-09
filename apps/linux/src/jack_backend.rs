use crate::rt::{MAX_CHANNELS, Rt};
use crate::{Backend, Opts};
use jack::*;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

struct Handler {
    rt: Rt,
    ins: Vec<Port<AudioIn>>,
    outs: Vec<Port<AudioOut>>,
    ctl_in: Port<MidiIn>,
    inst_in: Port<MidiIn>,
    ctl_out: Port<MidiOut>,
    inst_out: Port<MidiOut>,
}

impl ProcessHandler for Handler {
    fn process(&mut self, _: &Client, ps: &ProcessScope) -> Control {
        for m in self.ctl_in.iter(ps) {
            self.rt.push_midi(m.time, uphonor_core::Port::Control, m.bytes);
        }
        for m in self.inst_in.iter(ps) {
            self.rt.push_midi(m.time, uphonor_core::Port::Instrument, m.bytes);
        }
        let mut ins: [&[f32]; MAX_CHANNELS] = Default::default();
        for (d, p) in ins.iter_mut().zip(&self.ins) {
            *d = p.as_slice(ps);
        }
        let (ni, no) = (self.ins.len(), self.outs.len());
        let mut outs: [&mut [f32]; MAX_CHANNELS] = Default::default();
        for (d, p) in outs.iter_mut().zip(self.outs.iter_mut()) {
            *d = p.as_mut_slice(ps);
        }
        self.rt.process(&ins[..ni], &mut outs[..no]);
        let last = ps.n_frames().saturating_sub(1);
        let (mut cw, mut iw) = (self.ctl_out.writer(ps), self.inst_out.writer(ps));
        for (time, port, bytes) in self.rt.midi_out.iter() {
            let w = if port == uphonor_core::Port::Control { &mut cw } else { &mut iw };
            let _ = w.write(&RawMidi { time: time.min(last), bytes });
        }
        Control::Continue
    }
}

/// Flags graph changes so the control thread re-reads the round-trip latency.
struct Notify(Arc<AtomicBool>);

impl NotificationHandler for Notify {
    fn ports_connected(&mut self, _: &Client, _: PortId, _: PortId, _: bool) {
        self.0.store(true, Ordering::Relaxed);
    }
    fn graph_reorder(&mut self, _: &Client) -> Control {
        self.0.store(true, Ordering::Relaxed);
        Control::Continue
    }
}

pub struct Jack {
    client: AsyncClient<Notify, Handler>,
    input: String,
    output: String,
    changed: Arc<AtomicBool>,
}

pub fn start(o: &Opts, build: &mut dyn FnMut(u32) -> Rt) -> Result<Box<dyn Backend>, String> {
    let e = |e: Error| e.to_string();
    let (client, _) = Client::new(&o.name, ClientOptions::NO_START_SERVER).map_err(e)?;
    let audio = |dir: &str, i: usize| format!("{dir}_{}", i + 1);
    let ins = (0..o.channels)
        .map(|i| client.register_port(&audio("in", i), AudioIn::default()))
        .collect::<Result<Vec<_>, _>>()
        .map_err(e)?;
    let outs = (0..o.channels)
        .map(|i| client.register_port(&audio("out", i), AudioOut::default()))
        .collect::<Result<Vec<_>, _>>()
        .map_err(e)?;
    let h = Handler {
        rt: build(client.sample_rate()),
        ctl_in: client.register_port("control_in", MidiIn::default()).map_err(e)?,
        inst_in: client.register_port("instrument_in", MidiIn::default()).map_err(e)?,
        ctl_out: client.register_port("control_out", MidiOut::default()).map_err(e)?,
        inst_out: client.register_port("instrument_out", MidiOut::default()).map_err(e)?,
        ins,
        outs,
    };
    let (input, output) = (h.ins[0].name().map_err(e)?, h.outs[0].name().map_err(e)?);
    let changed = Arc::new(AtomicBool::new(true));
    let client = client.activate_async(Notify(changed.clone()), h).map_err(e)?;
    eprintln!("jack: {} Hz, {} frames", client.as_client().sample_rate(), client.as_client().buffer_size());
    Ok(Box::new(Jack { client, input, output, changed }))
}

impl Backend for Jack {
    fn round_trip(&mut self) -> Option<u32> {
        if !self.changed.swap(false, Ordering::Relaxed) {
            return None;
        }
        let c = self.client.as_client();
        let cap = c.port_by_name(&self.input)?.get_latency_range(LatencyType::Capture).ok()?.1;
        let play = c.port_by_name(&self.output)?.get_latency_range(LatencyType::Playback).ok()?.1;
        Some(cap + play)
    }
}
