//! uPhonor for Linux: one binary, JACK, native PipeWire or plain ALSA backend.
mod alsa_backend;
mod jack_backend;
mod pw_backend;
mod rt;

use rt::Remote;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use uphonor_control::{Freewheeling, Generic, Launchpad, Model};
use uphonor_core::session::{SessionReader, SessionWriter, Storage};
use uphonor_core::*;

const USAGE: &str = "usage: uphonor [options]
  --backend NAME          jack, pipewire, alsa or auto (default auto: the first that starts)
  --name NAME             client name (default uphonor)
  --channels N            audio channels per loop, 1-8 (default 1)
  --slots N               loop slots (default 64)
  --memory SECONDS        loop memory shared by all slots (default 600)
  --controller NAME       generic, launchpad-x, launchpad-mk2 or launchpad-s (default generic)
  --session DIR           session directory for save/load (default uphonor-session)
  --load                  load the session at startup
  --freewheeling          legacy mode: drive an external freewheeling over the instrument MIDI
                          out, as holophonor did; uPhonor's own loops run silent and unsynced
  --latency FRAMES        round-trip latency compensation (default: measured)
  --device ID             ALSA device for capture and playback, e.g. hw:CARD=USB,DEV=0 (default: default)
  --frames N              ALSA period size (default: the device's)";

pub struct Opts {
    backend: String,
    pub name: String,
    pub channels: usize,
    slots: usize,
    memory: usize,
    controller: String,
    session: String,
    load: bool,
    freewheeling: bool,
    latency: Option<u32>,
    device: Option<String>,
    frames: Option<u32>,
}

fn parse() -> Result<Opts, String> {
    let mut o = Opts {
        backend: "auto".into(),
        name: "uphonor".into(),
        channels: 1,
        slots: 64,
        memory: 600,
        controller: "generic".into(),
        session: "uphonor-session".into(),
        load: false,
        freewheeling: false,
        latency: None,
        device: None,
        frames: None,
    };
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        let mut val = || args.next().ok_or(format!("{a} needs a value"));
        let num = |v: String| v.parse::<usize>().map_err(|_| format!("{a}: not a number: {v}"));
        match a.as_str() {
            "--backend" => o.backend = val()?,
            "--name" => o.name = val()?,
            "--channels" => o.channels = num(val()?)?.clamp(1, rt::MAX_CHANNELS),
            "--slots" => o.slots = num(val()?)?.max(1),
            "--memory" => o.memory = num(val()?)?.max(1),
            "--controller" => o.controller = val()?,
            "--session" => o.session = val()?,
            "--load" => o.load = true,
            "--freewheeling" => o.freewheeling = true,
            "--latency" => o.latency = Some(num(val()?)? as u32),
            "--device" => o.device = Some(val()?),
            "--frames" => o.frames = Some(num(val()?)?.max(16) as u32),
            "-h" | "--help" => return Err(String::new()),
            _ => return Err(format!("unknown option {a}")),
        }
    }
    Ok(o)
}

fn controller(name: &str, freewheeling: bool) -> Result<Box<dyn Controller + Send>, String> {
    fn boxed(c: impl Controller + Send + 'static, fw: bool) -> Box<dyn Controller + Send> {
        if fw { Box::new(Freewheeling::new(c)) } else { Box::new(c) }
    }
    match name {
        "generic" => Ok(boxed(Generic::default(), freewheeling)),
        "launchpad-x" => Ok(boxed(Launchpad::new(Model::X), freewheeling)),
        "launchpad-mk2" => Ok(boxed(Launchpad::new(Model::Mk2), freewheeling)),
        "launchpad-s" => Ok(boxed(Launchpad::new(Model::S), freewheeling)),
        _ => Err(format!("unknown controller {name}")),
    }
}

/// A running audio backend; dropping it stops processing.
pub trait Backend {
    /// The round-trip latency in frames, when it may have changed since the last call.
    fn round_trip(&mut self) -> Option<u32>;
}

/// Session files on the local filesystem.
struct Fs;

impl Storage for Fs {
    type Error = std::io::Error;
    fn create(&mut self, p: &str) -> std::io::Result<()> {
        if let Some(d) = Path::new(p).parent() {
            fs::create_dir_all(d)?;
        }
        File::create(p).map(drop)
    }
    fn append(&mut self, p: &str, d: &[u8]) -> std::io::Result<()> {
        OpenOptions::new().append(true).open(p)?.write_all(d)
    }
    fn read_at(&mut self, p: &str, off: u64, buf: &mut [u8]) -> std::io::Result<usize> {
        let mut f = File::open(p)?;
        f.seek(SeekFrom::Start(off))?;
        f.read(buf)
    }
}

/// The control thread: logs state, runs saves and loads.
struct App {
    r: Remote,
    cfg: Config,
    session: String,
    /// (writer, snapshot received): chunks from an earlier export are ignored until it is.
    save: Option<(SessionWriter, bool)>,
    #[allow(clippy::vec_box)] // the boxes go back to the RT thread as they are
    spare: Vec<Box<Chunk>>,
}

impl App {
    fn send(&mut self, mut c: Command) {
        loop {
            match self.r.cmd.push(c) {
                Ok(()) => return,
                Err(rtrb::PushError::Full(back)) => {
                    c = back;
                    self.pump();
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
        }
    }

    fn pump(&mut self) {
        while let Ok(e) = self.r.ev.pop() {
            self.event(e);
        }
    }

    fn event(&mut self, e: Event) {
        match e {
            Event::Loop { slot, state, kind, pending, len, .. } => {
                let p = if pending { " (pending)" } else { "" };
                eprintln!("loop {slot}: {state:?}{p} {kind:?} {len}");
            }
            Event::Pulse { len } => eprintln!("pulse: {len} frames"),
            Event::Scene { scene, state } => eprintln!("scene {scene}: {state:?}"),
            Event::PoolFull { slot } => eprintln!("loop {slot}: out of loop memory (--memory)"),
            Event::SaveRequested => self.start_save(),
            Event::Snapshot(s) => {
                if let Some((w, started)) = &mut self.save {
                    *started = true;
                    if let Err(e) = w.snapshot(&mut Fs, &s) {
                        eprintln!("save failed: {e:?}");
                        self.save = None;
                    }
                }
            }
            Event::Exported(c) => {
                let Some((w, true)) = &mut self.save else { return };
                match w.chunk(&mut Fs, &c) {
                    Ok(false) => self.send(Command::Buffer(c)),
                    Ok(true) => {
                        self.save = None;
                        match self.finish_save() {
                            Ok(()) => eprintln!("saved {}", self.session),
                            Err(e) => eprintln!("save failed: {e}"),
                        }
                    }
                    Err(e) => {
                        eprintln!("save failed: {e:?}");
                        self.save = None;
                    }
                }
            }
            Event::Recycled(c) => self.spare.push(c),
            Event::Settings(_) | Event::Imported(_) => {}
        }
    }

    fn tmp(&self) -> String {
        format!("{}.saving", self.session)
    }

    fn start_save(&mut self) {
        if self.save.is_some() {
            return eprintln!("save already running");
        }
        let _ = fs::remove_dir_all(self.tmp());
        self.save = Some((SessionWriter::new(&self.tmp()), false));
        self.send(Command::Export(Box::new(Snapshot::new(&self.cfg))));
        for _ in 0..8 {
            let c = self.spare.pop().unwrap_or_else(|| Box::new(Chunk::new(&self.cfg)));
            self.send(Command::Buffer(c));
        }
    }

    /// Swap the finished save in; the previous session survives until the new one is complete.
    fn finish_save(&self) -> std::io::Result<()> {
        let old = format!("{}.old", self.session);
        let _ = fs::remove_dir_all(&old);
        if Path::new(&self.session).exists() {
            fs::rename(&self.session, &old)?;
        }
        fs::rename(self.tmp(), &self.session)?;
        let _ = fs::remove_dir_all(&old);
        Ok(())
    }

    fn load(&mut self) -> Result<(), String> {
        let (mut reader, snap) =
            SessionReader::open(&mut Fs, &self.session, &self.cfg).map_err(|e| format!("{e:?}"))?;
        if snap.sample_rate != self.cfg.sample_rate {
            eprintln!("warning: session is {} Hz, running at {} Hz", snap.sample_rate, self.cfg.sample_rate);
        }
        self.send(Command::Import(Box::new(snap)));
        loop {
            let mut c = self.spare.pop().unwrap_or_else(|| Box::new(Chunk::new(&self.cfg)));
            if !reader.next(&mut Fs, &mut c).map_err(|e| format!("{e:?}"))? {
                break;
            }
            self.send(Command::Chunk(c));
            self.pump();
        }
        self.send(Command::ImportDone);
        Ok(())
    }
}

fn main() {
    let o = parse().unwrap_or_else(|e| {
        eprintln!("{e}{}{USAGE}", if e.is_empty() { "" } else { "\n\n" });
        std::process::exit(2)
    });
    let quit = Arc::new(AtomicBool::new(false));
    let q = quit.clone();
    ctrlc::set_handler(move || q.store(true, Ordering::Relaxed)).expect("signal handler");

    let ctl = controller(&o.controller, o.freewheeling).unwrap_or_else(|e| {
        eprintln!("{e}");
        std::process::exit(2)
    });
    let mut parts = None;
    let mut ctl = Some(ctl);
    let mut build = |sr: u32| {
        let cfg = Config::new(sr, o.channels, o.slots, o.memory);
        let (rt, remote) = rt::new(cfg.clone(), ctl.take().expect("built once"), quit.clone());
        parts = Some((remote, cfg));
        rt
    };
    let backend = match o.backend.as_str() {
        "jack" => jack_backend::start(&o, &mut build),
        "pipewire" => pw_backend::start(&o, &mut build),
        "alsa" => alsa_backend::start(&o, &mut build),
        "auto" => jack_backend::start(&o, &mut build)
            .or_else(|e| {
                eprintln!("jack: {e}");
                pw_backend::start(&o, &mut build)
            })
            .or_else(|e| {
                eprintln!("pipewire: {e}");
                alsa_backend::start(&o, &mut build)
            }),
        b => Err(format!("unknown backend {b}")),
    };
    let mut backend = backend.unwrap_or_else(|e| {
        eprintln!("cannot start {} backend: {e}", o.backend);
        std::process::exit(1)
    });
    let (r, cfg) = parts.expect("backend built the engine");
    let mut app = App { r, cfg, session: o.session.clone(), save: None, spare: Vec::new() };

    if let Some(l) = o.latency {
        app.send(Command::Act(Action::Latency(l)));
    }
    if o.freewheeling {
        // freewheeling plays the loops; the engine only mirrors their states for the LEDs.
        app.send(Command::Act(Action::Sync(false)));
        app.send(Command::Act(Action::Master(0.0)));
    }
    if o.load {
        match app.load() {
            Ok(()) => eprintln!("loaded {}", o.session),
            Err(e) => eprintln!("cannot load {}: {e}", o.session),
        }
    }
    while !quit.load(Ordering::Relaxed) {
        app.pump();
        if let Some(l) = backend.round_trip()
            && o.latency.is_none()
        {
            eprintln!("latency: {l} frames");
            app.send(Command::Act(Action::Latency(l)));
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    // Let the RT thread send the controller's exit messages before stopping.
    let t = Instant::now();
    while !app.r.exited.load(Ordering::Acquire) && t.elapsed() < Duration::from_millis(500) {
        std::thread::sleep(Duration::from_millis(5));
    }
    std::thread::sleep(Duration::from_millis(50));
    drop(backend);
}
