//! The engine on the second core: I2S in → engine → I2S out, one block at a time, with the
//! codec as the clock. TX and RX share BCLK and WS (signal loopback), so they stay in step.
use crate::{CMD, EV, MIDI_IN, MIDI_OUT, midi::Msg};
use alloc::boxed::Box;
use alloc::vec::Vec;
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex as Cs;
use embassy_sync::pubsub::ImmediatePublisher;
use embassy_time::{Duration, with_timeout};
use esp_hal::Async;
use esp_hal::dma::{DmaRxStreamBuf, DmaTxStreamBuf};
use esp_hal::i2s::master::{Channels, DataFormat, I2s, I2sRx, I2sTx, TdmConfig};
use esp_hal::peripherals::{DMA_CH0, GPIO4, GPIO5, GPIO6, GPIO7, GPIO15, I2S0};
use esp_hal::time::Rate;
use esp_hal::{dma_rx_stream_buffer, dma_tx_stream_buffer};
use uphonor_core::{Action, Block, Command, Config, Controller, Engine, Event, Io, MidiEvent, MidiSink, Port};

pub const CHANNELS: usize = 2;
/// Frames per engine block (1.3 ms at 48 kHz).
const BLOCK: usize = 64;
/// 32-bit slots suit every common codec (PCM1808 needs 64 BCLK per frame).
const BYTES: usize = BLOCK * CHANNELS * 4;
/// Output blocks queued ahead of the engine: the margin against a late block.
const AHEAD: usize = 3;

pub struct Pins {
    pub mclk: GPIO4<'static>,
    pub bclk: GPIO5<'static>,
    pub ws: GPIO6<'static>,
    pub dout: GPIO7<'static>,
    pub din: GPIO15<'static>,
}

pub struct Audio {
    rx: I2sRx<'static, Async>,
    tx: I2sTx<'static, Async>,
    rx_buf: DmaRxStreamBuf,
    tx_buf: DmaTxStreamBuf,
    dsp: Dsp,
}

struct Dsp {
    eng: Engine,
    ctl: Box<dyn Controller + Send>,
    ins: [[f32; BLOCK]; CHANNELS],
    outs: [[f32; BLOCK]; CHANNELS],
    midi: Vec<MidiEvent>,
}

impl Audio {
    pub fn new(
        i2s: I2S0<'static>,
        dma: DMA_CH0<'static>,
        pins: Pins,
        cfg: Config,
        ctl: Box<dyn Controller + Send>,
        latency: u32,
    ) -> Self {
        let tdm = TdmConfig::new_tdm_philips()
            .with_sample_rate(Rate::from_hz(cfg.sample_rate))
            .with_data_format(DataFormat::Data32Channel32)
            .with_channels(Channels::STEREO)
            .with_signal_loopback(true);
        let i2s = I2s::new(i2s, dma, tdm).expect("I2S config").with_mclk(pins.mclk).into_async();
        let tx = i2s.i2s_tx.with_bclk(pins.bclk).with_ws(pins.ws).with_dout(pins.dout).build();
        let rx = i2s.i2s_rx.with_din(pins.din).build();
        let eng = Engine::new(cfg);
        if latency > 0 {
            let _ = CMD.try_send(Command::Act(Action::Latency(latency)));
        }
        Audio {
            rx,
            tx,
            // Descriptors one block long, so each block is handed over as soon as it is in.
            rx_buf: dma_rx_stream_buffer!(BYTES * 8, BYTES),
            tx_buf: dma_tx_stream_buffer!(BYTES * 8, BYTES),
            dsp: Dsp {
                eng,
                ctl,
                ins: [[0.0; BLOCK]; CHANNELS],
                outs: [[0.0; BLOCK]; CHANNELS],
                midi: Vec::with_capacity(64),
            },
        }
    }
}

impl Dsp {
    /// One block in place: interleaved 32-bit samples in, the engine's output back out.
    fn process(&mut self, raw: &mut [u8; BYTES]) {
        for (i, frame) in raw.chunks_exact(CHANNELS * 4).enumerate() {
            for (c, s) in frame.chunks_exact(4).enumerate() {
                self.ins[c][i] = i32::from_le_bytes([s[0], s[1], s[2], s[3]]) as f32 / 2_147_483_648.0;
            }
        }
        self.midi.clear();
        while self.midi.len() < self.midi.capacity()
            && let Ok(e) = MIDI_IN.try_receive()
        {
            self.midi.push(e);
        }
        let [i0, i1] = &self.ins;
        let [o0, o1] = &mut self.outs;
        let b = Block {
            input: &[i0, i1],
            output: &mut [o0, o1],
            midi_in: &self.midi,
            midi_out: &mut Out(MIDI_OUT.immediate_publisher()),
        };
        self.eng.process(b, &mut *self.ctl, &mut Queues);
        for (i, frame) in raw.chunks_exact_mut(CHANNELS * 4).enumerate() {
            for (c, s) in frame.chunks_exact_mut(4).enumerate() {
                let x = (self.outs[c][i].clamp(-1.0, 1.0) * 2_147_483_520.0) as i32;
                s.copy_from_slice(&x.to_le_bytes());
            }
        }
    }
}

struct Queues;

impl Io for Queues {
    fn command(&mut self) -> Option<Command> {
        CMD.try_receive().ok()
    }
    fn event(&mut self, e: Event) {
        match e {
            // State for a UI; the controller already saw it.
            Event::Loop { .. } | Event::Pulse { .. } | Event::Scene { .. } | Event::Settings(_) => {}
            // Sized so it cannot fill up (see `CMD`); if it ever does, the buffer is freed here.
            e => drop(EV.try_send(e)),
        }
    }
}

struct Out(ImmediatePublisher<'static, Cs, Msg, 64, 3, 0>);

impl MidiSink for Out {
    fn send(&mut self, port: Port, _frame: u32, b: &[u8]) {
        // shortcut: sent at the block start, ≤ 1.3 ms early; fine for MIDI's own 1 ms/message.
        if let Some(m) = Msg::new(port, b) {
            self.0.publish_immediate(m);
        }
    }
}

#[embassy_executor::task]
pub async fn run(
    i2s: I2S0<'static>,
    dma: DMA_CH0<'static>,
    pins: Pins,
    cfg: Config,
    ctl: Box<dyn Controller + Send>,
    latency: u32,
) {
    let a = Audio::new(i2s, dma, pins, cfg, ctl, latency);
    log::info!("engine ready; {}", esp_alloc::HEAP.stats());
    let Audio { rx: mut rx_drv, tx: mut tx_drv, mut rx_buf, mut tx_buf, mut dsp } = a;
    loop {
        for _ in 0..AHEAD {
            tx_buf.push(&[0; BYTES]);
        }
        let (mut rx, mut tx) = match (rx_drv.read(rx_buf), tx_drv.write(tx_buf)) {
            (Ok(rx), Ok(tx)) => (rx, tx),
            _ => panic!("cannot start I2S DMA"),
        };
        let mut raw = [0u8; BYTES];
        // Ends on an overrun or underrun: the DMA stops, so restart it.
        loop {
            let ok = async {
                while rx.available_bytes() < BYTES {
                    rx.wait_for_available_async().await.ok()?;
                }
                rx.pop(&mut raw);
                dsp.process(&mut raw);
                let mut sent = tx.push(&raw);
                while sent < BYTES {
                    tx.wait_for_available_async().await.ok()?;
                    sent += tx.push(&raw[sent..]);
                }
                Some(())
            };
            // A stopped DMA may never wake us.
            if !matches!(with_timeout(Duration::from_millis(50), ok).await, Ok(Some(()))) {
                break;
            }
        }
        log::warn!("audio dropout, restarting I2S");
        (rx_drv, rx_buf) = rx.stop();
        (tx_drv, tx_buf) = tx.stop();
    }
}
