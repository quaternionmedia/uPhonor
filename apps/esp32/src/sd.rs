//! Sessions on an SD card (FAT, over SPI). Optional: without a card, saving is refused.
//!
//! Two session directories, `A` and `B`, and a `CURRENT` file naming the good one: a save
//! goes to the other directory and only then flips `CURRENT`, so a failed save or a power
//! cut mid-save keeps the previous session. The last session is loaded at boot.
use crate::{CMD, EV};
use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;
use embedded_hal_bus::spi::ExclusiveDevice;
use embedded_sdmmc::{Mode, RawDirectory, RawFile, RawVolume, SdCard, SdCardError, TimeSource, Timestamp, VolumeIdx};
use esp_hal::Blocking;
use esp_hal::delay::Delay;
use esp_hal::gpio::{Level, Output, OutputConfig};
use esp_hal::peripherals::{GPIO10, GPIO11, GPIO12, GPIO13, SPI2};
use esp_hal::spi::master::{Config as SpiConfig, Spi};
use esp_hal::time::Rate;
use uphonor_core::session::{SessionReader, SessionWriter, Storage};
use uphonor_core::{Chunk, Command, Config, Event, Snapshot};

type Card = SdCard<ExclusiveDevice<Spi<'static, Blocking>, Output<'static>, Delay>, Delay>;
type Error = embedded_sdmmc::Error<SdCardError>;

/// No clock on the board: every file gets the same date.
struct NoClock;

impl TimeSource for NoClock {
    fn get_timestamp(&self) -> Timestamp {
        Timestamp { year_since_1970: 55, zero_indexed_month: 0, zero_indexed_day: 0, hours: 0, minutes: 0, seconds: 0 }
    }
}

pub struct Sd {
    vm: embedded_sdmmc::VolumeManager<Card, NoClock, 4, 2, 1>,
    vol: RawVolume,
    /// The last file used stays open, so a save appends without reopening it every chunk.
    open: Option<(String, RawFile)>,
}

impl Sd {
    /// `None` (logged) if there is no card or it has no FAT volume.
    pub fn new(
        spi: SPI2<'static>,
        sck: GPIO12<'static>,
        mosi: GPIO11<'static>,
        miso: GPIO13<'static>,
        cs: GPIO10<'static>,
    ) -> Option<Self> {
        // Cards start at ≤ 400 kHz; faster once they are initialised.
        let slow = SpiConfig::default().with_frequency(Rate::from_khz(400));
        let bus = Spi::new(spi, slow).ok()?.with_sck(sck).with_mosi(mosi).with_miso(miso);
        let cs = Output::new(cs, Level::High, OutputConfig::default());
        let card = SdCard::new(ExclusiveDevice::new(bus, cs, Delay::new()).ok()?, Delay::new());
        match card.num_bytes() {
            Ok(n) => log::info!("SD card: {} MB", n / 1_000_000),
            Err(e) => {
                log::info!("no SD card ({e:?}): sessions cannot be saved");
                return None;
            }
        }
        let fast = SpiConfig::default().with_frequency(Rate::from_mhz(20));
        card.spi(|d| d.bus_mut().apply_config(&fast)).ok()?;
        let vm = embedded_sdmmc::VolumeManager::new_with_limits(card, NoClock, 5000);
        match vm.open_raw_volume(VolumeIdx(0)) {
            Ok(vol) => Some(Sd { vm, vol, open: None }),
            Err(e) => {
                log::warn!("SD card has no FAT volume: {e:?}");
                None
            }
        }
    }

    fn close(&mut self) -> Result<(), Error> {
        match self.open.take() {
            Some((_, f)) => self.vm.close_file(f),
            None => Ok(()),
        }
    }

    /// The open file for `path`, opening it with `mode` if it is not the one already open.
    fn file(&mut self, path: &str, mode: Mode) -> Result<RawFile, Error> {
        if let Some((p, f)) = &self.open
            && p == path
            && mode != Mode::ReadWriteCreateOrTruncate
        {
            return Ok(*f);
        }
        self.close()?;
        let create = mode == Mode::ReadWriteCreateOrTruncate;
        let (dir, name) = self.parent(path, create)?;
        let f = self.vm.open_file_in_dir(dir, short(name).as_str(), mode);
        self.vm.close_dir(dir)?;
        let f = f?;
        self.open = Some((path.into(), f));
        Ok(f)
    }

    /// Opens the directory holding `path` (creating it if asked); the caller closes it.
    fn parent<'p>(&self, path: &'p str, create: bool) -> Result<(RawDirectory, &'p str), Error> {
        let mut dir = self.vm.open_root_dir(self.vol)?;
        let mut parts = path.split('/').peekable();
        while let Some(part) = parts.next() {
            if parts.peek().is_none() {
                return Ok((dir, part));
            }
            let name = short(part);
            if create
                && let Err(e) = self.vm.make_dir_in_dir(dir, name.as_str())
                && !matches!(e, embedded_sdmmc::Error::DirAlreadyExists)
            {
                self.vm.close_dir(dir)?;
                return Err(e);
            }
            let sub = self.vm.open_dir(dir, name.as_str());
            self.vm.close_dir(dir)?;
            dir = sub?;
        }
        unreachable!("split yields at least one part")
    }
}

/// FAT short (8.3) name: the card driver cannot create long names.
fn short(name: &str) -> String {
    let (base, ext) = name.rsplit_once('.').unwrap_or((name, ""));
    let mut s: String = base.chars().take(8).collect();
    if !ext.is_empty() {
        s.push('.');
        s.extend(ext.chars().take(3));
    }
    s
}

impl Storage for Sd {
    type Error = Error;

    fn create(&mut self, path: &str) -> Result<(), Error> {
        self.file(path, Mode::ReadWriteCreateOrTruncate).map(drop)
    }
    fn append(&mut self, path: &str, data: &[u8]) -> Result<(), Error> {
        let f = self.file(path, Mode::ReadWriteAppend)?;
        self.vm.write(f, data)
    }
    fn read_at(&mut self, path: &str, offset: u64, buf: &mut [u8]) -> Result<usize, Error> {
        let f = self.file(path, Mode::ReadOnly)?;
        if offset >= self.vm.file_length(f)? as u64 {
            return Ok(0);
        }
        self.vm.file_seek_from_start(f, offset as u32)?;
        self.vm.read(f, buf)
    }
}

fn current(sd: &mut Sd) -> &'static str {
    match sd.read_all("CURRENT").as_deref() {
        Ok(b"B") => "B",
        _ => "A",
    }
}

/// Saves and loads sessions. Runs forever; without a card it only answers save requests.
// shortcut: SD access blocks this core's executor (MIDI input waits a few ms per chunk during
// a save); move it to its own executor priority if that is ever audible.
#[embassy_executor::task]
pub async fn storage(mut sd: Option<Sd>, cfg: Config) {
    if let Some(sd) = &mut sd {
        load(sd, &cfg).await;
    }
    // (writer, directory, snapshot received)
    let mut save: Option<(SessionWriter, &str, bool)> = None;
    loop {
        match EV.receive().await {
            Event::SaveRequested => {
                let Some(sd) = &mut sd else {
                    log::warn!("no SD card: cannot save");
                    continue;
                };
                if save.is_some() {
                    log::warn!("save already running");
                    continue;
                }
                let dir = if current(sd) == "A" { "B" } else { "A" };
                save = Some((SessionWriter::new(dir), dir, false));
                CMD.send(Command::Export(Box::new(Snapshot::new(&cfg)))).await;
                for _ in 0..4 {
                    CMD.send(Command::Buffer(Box::new(Chunk::new(&cfg)))).await;
                }
            }
            Event::Snapshot(s) => {
                let (Some((w, _, started)), Some(sd)) = (&mut save, &mut sd) else { continue };
                *started = true;
                if let Err(e) = w.snapshot(sd, &s) {
                    log::warn!("save failed: {e:?}");
                    save = None;
                }
            }
            Event::Exported(c) => {
                let (Some((w, dir, true)), Some(sd)) = (&mut save, &mut sd) else { continue };
                let done = w.chunk(sd, &c).map_err(|e| alloc::format!("{e:?}"));
                match done {
                    Ok(false) => CMD.send(Command::Buffer(c)).await,
                    Ok(true) => {
                        let flip = sd.close().and_then(|()| sd.write_all("CURRENT", dir.as_bytes()));
                        match flip.and_then(|()| sd.close()) {
                            Ok(()) => log::info!("saved session {dir}"),
                            Err(e) => log::warn!("save failed: {e:?}"),
                        }
                        save = None;
                    }
                    Err(e) => {
                        log::warn!("save failed: {e}");
                        save = None;
                    }
                }
            }
            Event::PoolFull { slot } => log::warn!("loop {slot}: out of loop memory"),
            _ => {}
        }
    }
}

async fn load(sd: &mut Sd, cfg: &Config) {
    let dir = current(sd);
    let (mut r, snap) = match SessionReader::open(sd, dir, cfg) {
        Ok(x) => x,
        Err(e) => return log::info!("no session loaded ({e:?})"),
    };
    if snap.sample_rate != cfg.sample_rate {
        log::warn!("session is {} Hz, running at {} Hz", snap.sample_rate, cfg.sample_rate);
    }
    CMD.send(Command::Import(Box::new(snap))).await;
    // Four chunks in flight; the engine hands each back as `Recycled`.
    let mut spare: Vec<Box<Chunk>> = (0..4).map(|_| Box::new(Chunk::new(cfg))).collect();
    loop {
        let mut c = match spare.pop() {
            Some(c) => c,
            None => loop {
                if let Event::Recycled(c) = EV.receive().await {
                    break c;
                }
            },
        };
        match r.next(sd, &mut c) {
            Ok(true) => CMD.send(Command::Chunk(c)).await,
            Ok(false) => break,
            Err(e) => {
                log::warn!("load stopped early: {e:?}");
                break;
            }
        }
    }
    let _ = sd.close();
    CMD.send(Command::ImportDone).await;
    log::info!("loaded session {dir}");
}
