//! Save → load round-trips bit-exactly through WAV + SMF.
mod common;
use common::*;
use std::collections::BTreeMap;
use uphonor_core::session::*;
use uphonor_core::*;

#[derive(Default)]
struct Mem(BTreeMap<String, Vec<u8>>);
impl Storage for Mem {
    type Error = String;
    fn create(&mut self, p: &str) -> Result<(), String> {
        self.0.insert(p.into(), Vec::new());
        Ok(())
    }
    fn append(&mut self, p: &str, d: &[u8]) -> Result<(), String> {
        self.0.get_mut(p).ok_or(p.to_string())?.extend_from_slice(d);
        Ok(())
    }
    fn read_at(&mut self, p: &str, off: u64, buf: &mut [u8]) -> Result<usize, String> {
        let f = self.0.get(p).ok_or(p.to_string())?;
        let f = f.get(off as usize..).unwrap_or_default();
        let n = f.len().min(buf.len());
        buf[..n].copy_from_slice(&f[..n]);
        Ok(n)
    }
}

fn save(h: &mut Host, st: &mut Mem) {
    let cfg = h.eng.config().clone();
    let mut w = SessionWriter::new("s");
    h.io.cmds.push_back(Command::Export(Box::new(Snapshot::new(&cfg))));
    loop {
        h.io.cmds.push_back(Command::Buffer(Box::new(Chunk::new(&cfg))));
        h.flush();
        for e in std::mem::take(&mut h.io.events) {
            match e {
                Event::Snapshot(s) => w.snapshot(st, &s).unwrap(),
                Event::Exported(c) if w.chunk(st, &c).unwrap() => return,
                _ => {}
            }
        }
    }
}

fn load(h: &mut Host, st: &mut Mem) {
    let cfg = h.eng.config().clone();
    let (mut r, snap) = SessionReader::open(st, "s", &cfg).unwrap();
    h.io.cmds.push_back(Command::Import(Box::new(snap)));
    let mut c = Box::new(Chunk::new(&cfg));
    while r.next(st, &mut c).unwrap() {
        h.io.cmds.push_back(Command::Chunk(c));
        h.flush();
        c = Box::new(Chunk::new(&cfg));
    }
    h.io.cmds.push_back(Command::ImportDone);
    h.flush();
}

#[test]
fn round_trip_is_bit_exact() {
    let s = [
        note(100, 0),
        note(1100, 0), // pulse 1000 at 100
        note(1200, 1),
        note(3150, 1), // 2000 frames, backfilled from 1100
        cc(3200, 4, 0),
        cc(3300, 3, 127),
        note(3300, 2),
        inst(3350, 0x90, 60, 100),
        inst(3600, 0x80, 60, 0),
        inst(3800, 0xB0, 1, 64),
        inst(3900, 0x90, 62, 90),
        note(4100, 2), // MIDI loop, 1000 frames, note 62 closed at the end
        cc(4200, 7, 0),
        cc(4300, 7, 1),
    ];
    let mut a = Host::new(cfg(), 20_000);
    a.run(4750, 64, x, &s);
    let mut st = Mem::default();
    save(&mut a, &mut st);
    assert!(st.0.contains_key("s/loops/00.wav") && st.0.contains_key("s/loops/02.mid"));

    // Saved at 4750: phases are relative to the boundary at 4100. The loops repeat every 2000
    // frames, so the original from 6100 is what the copy plays from its own start.
    let mut b = Host::new(cfg(), 20_000);
    b.run(333, 64, |_| 0.0, &[]);
    load(&mut b, &mut st);
    let t0 = b.t;
    b.run(3000, 64, |_| 0.0, &[]);
    a.run(8000 - 4750, 64, |_| 0.0, &[]);
    assert!(a.out[6100..8000] == b.out[t0 as usize..t0 as usize + 1900]);
    let midi = |h: &Host, from: u64, to: u64| -> Vec<_> {
        h.midi_out.iter().filter(|m| m.1 == I && m.0 >= from && m.0 < to).map(|m| (m.0 - from, m.2)).collect()
    };
    assert_eq!(midi(&a, 6100, 8000), midi(&b, t0, t0 + 1900));
    assert!(!midi(&b, t0, t0 + 1900).is_empty());
    assert_eq!(b.pulse(), 1000);
    assert_eq!(b.slot(0).0, LoopState::Stopped);
    assert_eq!(b.slot(1).0, LoopState::Playing);
}

#[test]
fn wav_header_parses_back() {
    let h = wav_header(2, 48_000, 1234);
    let w = wav_parse(&h).unwrap();
    assert_eq!((w.channels, w.sample_rate, w.frames, w.data_offset), (2, 48_000, 1234, 44));
}

#[test]
fn smf_round_trips_frame_offsets() {
    for sr in [44_100, 48_000, 96_000, 22_050, 1000] {
        let ev = [
            LoopEvent { offset: 0, len: 3, data: [0x90, 60, 100] },
            LoopEvent { offset: 12_345, len: 3, data: [0x80, 60, 0] },
            LoopEvent { offset: 12_345, len: 2, data: [0xC1, 5, 0] },
            LoopEvent { offset: 99_999, len: 3, data: [0xE0, 0, 64] },
        ];
        let bytes = smf_encode(&ev, 100_000, sr);
        assert_eq!(smf_decode(&bytes, sr).unwrap(), ev, "sr {sr}");
    }
}
