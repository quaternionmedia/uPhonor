//! uPhonor on an ESP32-S3 with 8 MB PSRAM: the engine runs on the second core, fed by an I2S
//! codec; the first core handles DIN, USB and BLE MIDI and SD card sessions.
//!
//! Wiring (change the pins below to suit your board): an I2S codec with MCLK (e.g. PCM1808 +
//! PCM5102A, which need no setup over I2C), DIN MIDI on UART1 through the usual optocoupler,
//! an SD card on SPI2, and USB-MIDI on the S3's native USB port. Logs go to UART0.
#![no_std]
#![no_main]

extern crate alloc;

mod audio;
mod midi;
mod sd;

use alloc::boxed::Box;
use embassy_executor::Spawner;
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex as Cs;
use embassy_sync::channel::Channel;
use embassy_sync::pubsub::PubSubChannel;
use esp_backtrace as _;
use esp_hal::clock::CpuClock;
use esp_hal::psram::{PsramConfig, PsramMode, SpiRamFreq};
use esp_hal::system::Stack;
use esp_hal::timer::timg::TimerGroup;
use static_cell::StaticCell;
use uphonor_control::{Generic, Launchpad, Model};
use uphonor_core::{Command, Config, Controller, Event, MidiEvent, Port};

esp_bootloader_esp_idf::esp_app_desc!();

// ---- settings -----------------------------------------------------------------------------

const SAMPLE_RATE: u32 = 48_000;
const SLOTS: usize = 64;
/// Loop memory shared by all slots. 16-bit stereo at 48 kHz is 192 kB/s, and 8 MB of PSRAM
/// also holds the input history, the MIDI loops and the save buffers.
const POOL_SECONDS: usize = 24;
/// Input history for backfill and latency compensation.
const HISTORY_SECONDS: usize = 4;
/// Codec round trip in frames, until it is calibrated (Action::Latency).
const LATENCY: u32 = 0;
/// 0 generic, 1 Launchpad X, 2 Launchpad MK2, 3 Launchpad S.
const CONTROLLER: u8 = 0;
/// What each MIDI transport carries. USB has one cable per port (0 control, 1 instrument).
const DIN_PORT: Port = Port::Instrument;
const BLE_PORT: Port = Port::Control;

// ---- queues between the cores --------------------------------------------------------------

/// MIDI from every transport to the engine.
static MIDI_IN: Channel<Cs, MidiEvent, 64> = Channel::new();
/// Engine MIDI to the DIN, USB and BLE writers; a slow one loses its oldest messages.
static MIDI_OUT: PubSubChannel<Cs, midi::Msg, 64, 3, 0> = PubSubChannel::new();
/// Storage → engine. Each in-flight save/load buffer is one of these, so this bounds them.
static CMD: Channel<Cs, Command, 16> = Channel::new();
/// Engine → storage: only the events that carry buffers or concern saving.
static EV: Channel<Cs, Event, 32> = Channel::new();

fn config() -> Config {
    let mut cfg = Config::new(SAMPLE_RATE, audio::CHANNELS, SLOTS, POOL_SECONDS);
    cfg.history_frames = HISTORY_SECONDS * SAMPLE_RATE as usize;
    cfg
}

#[esp_rtos::main]
async fn main(spawner: Spawner) -> ! {
    esp_println::logger::init_logger_from_env();
    let p = esp_hal::init(esp_hal::Config::default().with_cpu_clock(CpuClock::max()));

    // Internal RAM first, for the radio and small allocations; big buffers land in PSRAM.
    esp_alloc::heap_allocator!(#[esp_hal::ram(reclaimed)] size: 73744);
    esp_alloc::heap_allocator!(size: 64 * 1024);
    let psram = PsramConfig { mode: PsramMode::OctalSpi, ram_frequency: SpiRamFreq::Freq80m, ..Default::default() };
    esp_alloc::psram_allocator!(p.PSRAM, esp_hal::psram, psram);

    let timg0 = TimerGroup::new(p.TIMG0);
    esp_rtos::start(timg0.timer0, p.FROM_CPU_INTR0);

    let cfg = config();
    let ctl: Box<dyn Controller + Send> = match CONTROLLER {
        1 => Box::new(Launchpad::new(Model::X)),
        2 => Box::new(Launchpad::new(Model::Mk2)),
        3 => Box::new(Launchpad::new(Model::S)),
        _ => Box::new(Generic::default()),
    };
    let pins = audio::Pins { mclk: p.GPIO4, bclk: p.GPIO5, ws: p.GPIO6, dout: p.GPIO7, din: p.GPIO15 };
    let (i2s, dma, engine_cfg) = (p.I2S0, p.DMA_CH0, cfg.clone());
    log::info!("{} slots, {} s of loop memory", SLOTS, POOL_SECONDS);

    static STACK: StaticCell<Stack<16384>> = StaticCell::new();
    let stack = STACK.init(Stack::new());
    // The async I2S driver cannot move between cores, so it is built on the one it runs on.
    esp_rtos::start_second_core(p.CPU_CTRL, p.FROM_CPU_INTR1, stack, move || {
        static EXECUTOR: StaticCell<esp_rtos::embassy::Executor> = StaticCell::new();
        let run = audio::run(i2s, dma, pins, engine_cfg, ctl, LATENCY);
        EXECUTOR.init(esp_rtos::embassy::Executor::new()).run(|s| s.spawn(run.unwrap()));
    });

    let card = sd::Sd::new(p.SPI2, p.GPIO12, p.GPIO11, p.GPIO13, p.GPIO10);
    spawner.spawn(sd::storage(card, cfg).unwrap());
    spawner.spawn(midi::din(p.UART1, p.GPIO18, p.GPIO17).unwrap());
    spawner.spawn(midi::usb(p.USB_FS, p.GPIO20, p.GPIO19).unwrap());
    midi::ble(p.BT).await
}
