use crate::pool::Pool;
use crate::session::{LoopEvent, LoopMeta, SceneSlot};
use crate::*;
use alloc::vec;
use alloc::vec::Vec;

/// Frames of history kept in reserve beyond a backfill, so a whole host block fits.
const HISTORY_SLACK: usize = 16_384;
const MIDI_HISTORY: usize = 256;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Op {
    Record,
    Finish,
    Play,
}

/// Audio capture into a loop, in musical (latency-compensated) time.
#[derive(Clone, Copy)]
struct Cap {
    overdub: bool,
    written: i64,
    to: i64,
}

#[derive(Clone, Copy)]
struct Pulse {
    origin: i64,
    len: i64,
}

impl Pulse {
    fn pos(&self, t: i64) -> i64 {
        (t - self.origin).rem_euclid(self.len)
    }
}

/// Note on/off bitset, 16 channels × 128 notes.
#[derive(Clone, Copy, Default)]
struct Notes([u128; 16]);

impl Notes {
    fn set(&mut self, ch: u8, note: u8, on: bool) {
        let bit = 1u128 << (note & 127);
        if on { self.0[ch as usize & 15] |= bit } else { self.0[ch as usize & 15] &= !bit }
    }
    fn get(&self, ch: u8, note: u8) -> bool {
        (self.0[ch as usize & 15] >> (note & 127)) & 1 == 1
    }
    fn count(&self) -> usize {
        self.0.iter().map(|w| w.count_ones() as usize).sum()
    }
    fn each(&self, mut f: impl FnMut(u8, u8)) {
        for (ch, &w) in self.0.iter().enumerate() {
            let mut w = w;
            while w != 0 {
                let n = w.trailing_zeros();
                f(ch as u8, n as u8);
                w &= w - 1;
            }
        }
    }
}

/// `(channel, note, on)` for note messages. Note-on with velocity 0 is a note-off.
fn note_of(b: &[u8]) -> Option<(u8, u8, bool)> {
    match (b.first()? & 0xF0, b.get(1), b.get(2)) {
        (0x90, Some(&n), Some(&v)) => Some((b[0] & 15, n, v > 0)),
        (0x80, Some(&n), _) => Some((b[0] & 15, n, false)),
        _ => None,
    }
}

struct Slot {
    state: LoopState,
    kind: Kind,
    volume: f32,
    muted: bool,
    anchor: i64,
    len: i64,
    rec_start: i64,
    pending: Option<(i64, Op)>,
    cap: Option<Cap>,
    blocks: Vec<u32>,
    events: Vec<LoopEvent>,
    /// Input notes held while recording or overdubbing a MIDI loop.
    held: Notes,
    /// Output notes currently sounding.
    sounding: Notes,
    /// Set during an import: (phase, playing).
    import: Option<(i64, bool)>,
    /// (time, count) of overdub events just inserted at the playhead, so they do not echo.
    fresh: (i64, usize),
}

struct Cx<'a> {
    ctl: &'a mut dyn Controller,
    io: &'a mut dyn Io,
    out: &'a mut dyn MidiSink,
    frame: u32,
}

impl Cx<'_> {
    fn emit(&mut self, e: Event) {
        let (out, f) = (&mut *self.out, self.frame);
        self.ctl.on_event(&e, &mut |p, b| out.send(p, f, b));
        self.io.event(e);
    }
    fn midi(&mut self, port: Port, bytes: &[u8]) {
        self.out.send(port, self.frame, bytes);
    }
}

pub struct Engine {
    cfg: Config,
    set: Settings,
    /// Frames processed so far: the one global clock.
    now: i64,
    pulse: Option<Pulse>,
    slots: Vec<Slot>,
    pool: Pool,
    /// Planar input history, `channels × history_frames`, indexed by arrival time.
    hist: Vec<Sample>,
    midi_hist: Vec<(i64, MidiEvent)>,
    midi_head: usize,
    scene_slots: Vec<SceneSlot>,
    scene_stored: Vec<bool>,
    /// (scene, pending)
    scene_cur: Option<(usize, bool)>,
    last_tap: Option<i64>,
    /// Export cursor: (slot, offset in frames or events).
    export: Option<(usize, usize)>,
    import_pulse: Option<u64>,
    started: bool,
}

impl Engine {
    /// The only allocation point.
    pub fn new(cfg: Config) -> Self {
        let bf = cfg.block_frames.max(1);
        let blocks = cfg.pool_frames.div_ceil(bf);
        let slot = || Slot {
            state: LoopState::Empty,
            kind: Kind::Audio,
            volume: 1.0,
            muted: false,
            anchor: 0,
            len: 0,
            rec_start: 0,
            pending: None,
            cap: None,
            blocks: Vec::with_capacity(blocks),
            events: Vec::with_capacity(cfg.midi_events),
            held: Notes::default(),
            sounding: Notes::default(),
            import: None,
            fresh: (i64::MIN, 0),
        };
        let empty = MidiEvent { frame: 0, port: Port::Instrument, len: 0, data: [0; 3] };
        Engine {
            set: Settings::default(),
            now: 0,
            pulse: None,
            slots: (0..cfg.slots).map(|_| slot()).collect(),
            pool: Pool::new(blocks, bf, cfg.channels),
            hist: vec![Sample::default(); cfg.channels * cfg.history_frames.max(1)],
            midi_hist: vec![(i64::MIN, empty); MIDI_HISTORY],
            midi_head: 0,
            scene_slots: vec![SceneSlot::default(); cfg.scenes * cfg.slots],
            scene_stored: vec![false; cfg.scenes],
            scene_cur: None,
            last_tap: None,
            export: None,
            import_pulse: None,
            started: false,
            cfg,
        }
    }

    pub fn config(&self) -> &Config {
        &self.cfg
    }
    pub fn settings(&self) -> &Settings {
        &self.set
    }
    /// Frames processed so far.
    pub fn now(&self) -> u64 {
        self.now as u64
    }

    pub fn process(&mut self, b: Block<'_, '_>, ctl: &mut dyn Controller, io: &mut dyn Io) {
        let Block { input, output, midi_in, midi_out } = b;
        let n = output.first().map_or(0, |o| o.len());
        let mut cx = Cx { ctl, io, out: midi_out, frame: 0 };
        if !self.started {
            self.started = true;
            let out = &mut *cx.out;
            cx.ctl.init(&mut |p, b| out.send(p, 0, b));
            self.refresh(&mut cx);
        }
        while let Some(c) = cx.io.command() {
            self.command(c, &mut cx);
        }
        let (mut i, mut mi) = (0, 0);
        while i < n {
            cx.frame = i as u32;
            while let Some(e) = midi_in.get(mi) {
                if (e.frame as usize).min(n - 1) > i {
                    break;
                }
                self.midi(e, &mut cx);
                mi += 1;
            }
            self.run_due(&mut cx);
            let mut end = n;
            if let Some(e) = midi_in.get(mi) {
                end = end.min(e.frame as usize);
            }
            if let Some(at) = self.next_due() {
                end = end.min(i + (at - self.now) as usize);
            }
            let end = end.max(i + 1);
            self.render(input, output, i, end, &mut cx);
            i = end;
        }
    }

    // ---- input ------------------------------------------------------------------------

    fn midi(&mut self, e: &MidiEvent, cx: &mut Cx) {
        if e.port == Port::Instrument {
            return self.instrument(e);
        }
        let mut acts = [None; 8];
        let mut k = 0;
        {
            let (out, f) = (&mut *cx.out, cx.frame);
            let mut push = |a: Action| {
                if k < acts.len() {
                    acts[k] = Some(a);
                    k += 1;
                }
            };
            cx.ctl.on_midi(e, &mut push, &mut |p, b| out.send(p, f, b));
        }
        for a in acts.into_iter().flatten() {
            self.act(a, cx);
        }
    }

    fn instrument(&mut self, e: &MidiEvent) {
        if !(0x80..0xF0).contains(&e.data[0]) {
            return; // only channel messages are looped
        }
        let t = self.now;
        self.midi_hist[self.midi_head % MIDI_HISTORY] = (t, *e);
        self.midi_head += 1;
        let cap = self.cfg.midi_events;
        for s in self.slots.iter_mut().filter(|s| s.kind == Kind::Midi) {
            match s.state {
                LoopState::Recording => add_event(s, t - s.rec_start, e, cap),
                LoopState::Overdubbing => {
                    let n = s.events.len();
                    add_event(s, (t - s.anchor).rem_euclid(s.len), e, cap);
                    if s.events.len() > n {
                        s.fresh = if s.fresh.0 == t { (t, s.fresh.1 + 1) } else { (t, 1) };
                    }
                }
                _ => {}
            }
        }
    }

    fn command(&mut self, c: Command, cx: &mut Cx) {
        match c {
            Command::Act(a) => self.act(a, cx),
            Command::Export(mut snap) => {
                self.fill_snapshot(&mut snap);
                self.export = Some((0, 0));
                cx.emit(Event::Snapshot(snap));
            }
            Command::Buffer(mut ch) => {
                self.fill_chunk(&mut ch);
                cx.emit(Event::Exported(ch));
            }
            Command::Import(snap) => {
                self.import(&snap, cx);
                cx.emit(Event::Imported(snap));
            }
            Command::Chunk(ch) => {
                self.import_chunk(&ch);
                cx.emit(Event::Recycled(ch));
            }
            Command::ImportDone => self.import_done(cx),
        }
    }

    fn act(&mut self, a: Action, cx: &mut Cx) {
        use Action::*;
        let n = self.slots.len();
        let ok = |s: u16| (s as usize) < n;
        match a {
            Toggle(s) if ok(s) => self.toggle(s as usize, cx),
            Release(s) if ok(s) => self.release(s as usize, cx),
            Record(s) if ok(s) => {
                let sl = &self.slots[s as usize];
                if sl.state == LoopState::Empty && sl.pending.is_none() {
                    self.record(s as usize, cx)
                }
            }
            Play(s) if ok(s) => match self.slots[s as usize].state {
                LoopState::Stopped | LoopState::Playing => self.play(s as usize, cx),
                LoopState::Overdubbing => self.end_overdub(s as usize, cx),
                _ => {}
            },
            Stop(s) if ok(s) => self.stop(s as usize, cx),
            Overdub(s) if ok(s) => self.overdub(s as usize, cx),
            Erase(s) if ok(s) => self.erase(s as usize, cx),
            Volume(s, v) if ok(s) => {
                self.slots[s as usize].volume = v.clamp(0.0, 2.0);
                self.emit_slot(s as usize, cx);
            }
            Mute(s, m) if ok(s) => {
                self.slots[s as usize].muted = m;
                if m {
                    self.silence(s as usize, cx);
                }
                self.emit_slot(s as usize, cx);
            }
            StopAll => {
                for s in 0..self.slots.len() {
                    self.stop(s, cx);
                }
            }
            Tap => self.tap(cx),
            SetBpm(bpm) if bpm > 0.0 && self.all_empty() => {
                let beats = self.set.beats_per_pulse.max(1) as f32;
                let len = (self.cfg.sample_rate as f32 * 60.0 * beats / bpm) as i64;
                self.set_pulse(Some(Pulse { origin: self.now, len: len.max(1) }), cx);
            }
            ClearPulse => {
                for s in 0..self.slots.len() {
                    self.erase(s, cx);
                }
                self.scene_stored.fill(false);
                self.scene_cur = None;
                self.last_tap = None;
                self.set_pulse(None, cx);
                for i in 0..self.scene_stored.len() {
                    self.emit_scene(i, cx);
                }
            }
            Master(v) => self.settings_with(cx, |s| s.master = v.clamp(0.0, 2.0)),
            Sync(on) => {
                self.settings_with(cx, |s| s.sync = on);
                if !on {
                    for s in 0..self.slots.len() {
                        if let Some((_, op)) = self.slots[s].pending.take() {
                            self.fire(s, op, self.now, cx);
                        }
                    }
                }
            }
            PlayCutoff(v) => self.settings_with(cx, |s| s.play_cutoff = v.clamp(0.0, 1.0)),
            RecCutoff(v) => self.settings_with(cx, |s| s.rec_cutoff = v.clamp(0.0, 1.0)),
            RecKind(k) => self.settings_with(cx, |s| s.rec_kind = k),
            Latency(l) => {
                let max = (self.cfg.history_frames / 2) as u32;
                self.settings_with(cx, |s| s.latency = l.min(max))
            }
            ClockOut(on) => {
                self.settings_with(cx, |s| s.clock_out = on);
                if self.pulse.is_some() {
                    cx.midi(Port::Instrument, &[if on { 0xFA } else { 0xFC }]);
                }
            }
            Scene(i) if (i as usize) < self.scene_stored.len() => self.scene(i as usize, cx),
            SceneErase(i) if (i as usize) < self.scene_stored.len() => {
                self.scene_stored[i as usize] = false;
                if self.scene_cur.map(|c| c.0) == Some(i as usize) {
                    self.scene_cur = None;
                }
                self.emit_scene(i as usize, cx);
            }
            Save => cx.emit(Event::SaveRequested),
            Refresh => self.refresh(cx),
            _ => {} // out-of-range slot or scene
        }
    }

    // ---- loop state machine -------------------------------------------------------------

    /// The pulse, when sync is on.
    fn grid(&self) -> Option<Pulse> {
        if self.set.sync { self.pulse } else { None }
    }

    fn all_empty(&self) -> bool {
        self.slots.iter().all(|s| s.state == LoopState::Empty)
    }

    fn toggle(&mut self, s: usize, cx: &mut Cx) {
        match self.slots[s].pending {
            Some((_, Op::Finish)) => return,
            Some(_) => {
                self.slots[s].pending = None;
                return self.emit_slot(s, cx);
            }
            None => {}
        }
        match self.slots[s].state {
            LoopState::Empty => self.record(s, cx),
            LoopState::Recording => self.finish(s, cx),
            LoopState::Playing => self.stop(s, cx),
            LoopState::Overdubbing => self.end_overdub(s, cx),
            LoopState::Stopped => self.play(s, cx),
        }
    }

    fn release(&mut self, s: usize, cx: &mut Cx) {
        match (self.slots[s].state, self.slots[s].pending) {
            (LoopState::Recording, None) => self.finish(s, cx),
            (LoopState::Playing | LoopState::Overdubbing, _) | (_, Some((_, Op::Play))) => self.stop(s, cx),
            _ => {}
        }
    }

    fn record(&mut self, s: usize, cx: &mut Cx) {
        // One press closes the previous recording and starts the next (defines the pulse first).
        for o in 0..self.slots.len() {
            if o != s && self.slots[o].state == LoopState::Recording && self.slots[o].pending.is_none() {
                self.finish(o, cx);
            }
        }
        let now = self.now;
        let Some(p) = self.grid() else { return self.start_rec(s, now, cx) };
        let pos = p.pos(now);
        let room = (pos + self.set.latency as i64) as usize + HISTORY_SLACK <= self.cfg.history_frames;
        if pos == 0 || (pos as f32 <= self.set.rec_cutoff * p.len as f32 && room) {
            self.start_rec(s, now - pos, cx); // backfilled from the boundary
        } else {
            self.pend(s, now + p.len - pos, Op::Record, cx);
        }
    }

    fn start_rec(&mut self, s: usize, from: i64, cx: &mut Cx) {
        let (kind, now, cap) = (self.set.rec_kind, self.now, self.cfg.midi_events);
        let sl = &mut self.slots[s];
        sl.state = LoopState::Recording;
        sl.kind = kind;
        sl.rec_start = from;
        sl.len = 0;
        sl.pending = None;
        sl.held = Notes::default();
        sl.events.clear();
        match kind {
            Kind::Audio => sl.cap = Some(Cap { overdub: false, written: from, to: i64::MAX }),
            Kind::Midi => {
                for k in 0..MIDI_HISTORY {
                    let (t, e) = self.midi_hist[(self.midi_head + k) % MIDI_HISTORY];
                    if t >= from && t < now {
                        add_event(sl, t - from, &e, cap);
                    }
                }
            }
        }
        self.emit_slot(s, cx);
    }

    fn finish(&mut self, s: usize, cx: &mut Cx) {
        let rec_start = self.slots[s].rec_start;
        let n = self.now - rec_start;
        let Some(p) = self.grid() else {
            if n <= 0 {
                return self.erase(s, cx);
            }
            if self.set.sync && self.pulse.is_none() {
                self.set_pulse(Some(Pulse { origin: rec_start, len: n }), cx);
            }
            return self.close(s, n, cx);
        };
        let (k, r) = (n / p.len, n % p.len);
        if k >= 1 && r as f32 <= self.set.rec_cutoff * p.len as f32 {
            self.close(s, k * p.len, cx); // late press: cut back to the boundary
        } else {
            self.pend(s, rec_start + (k + 1) * p.len, Op::Finish, cx);
        }
    }

    /// Recording → playing with its final length.
    fn close(&mut self, s: usize, len: i64, cx: &mut Cx) {
        let bf = self.pool.frames;
        let sl = &mut self.slots[s];
        sl.len = len;
        sl.anchor = sl.rec_start;
        sl.state = LoopState::Playing;
        sl.pending = None;
        if let Some(c) = &mut sl.cap {
            c.to = sl.rec_start + len; // the latency tail keeps writing until then
            if c.written >= c.to {
                sl.cap = None;
            }
        }
        while sl.blocks.len() > (len as usize).div_ceil(bf) {
            self.pool.release(sl.blocks.pop().unwrap_or_default());
        }
        if sl.kind == Kind::Midi {
            sl.events.retain(|e| (e.offset as i64) < len); // no reallocation
            close_notes(sl, (len - 1) as u32);
        }
        self.emit_slot(s, cx);
    }

    fn play(&mut self, s: usize, cx: &mut Cx) {
        let now = self.now;
        let Some(p) = self.grid() else { return self.start_play(s, now, cx) };
        let pos = p.pos(now);
        if pos as f32 <= self.set.play_cutoff * p.len as f32 {
            self.start_play(s, now - pos, cx);
        } else {
            self.pend(s, now + p.len - pos, Op::Play, cx);
        }
    }

    fn start_play(&mut self, s: usize, anchor: i64, cx: &mut Cx) {
        self.silence(s, cx);
        let sl = &mut self.slots[s];
        sl.anchor = anchor;
        sl.state = LoopState::Playing;
        sl.pending = None;
        self.emit_slot(s, cx);
    }

    fn stop(&mut self, s: usize, cx: &mut Cx) {
        let sl = &mut self.slots[s];
        if matches!(sl.pending, Some((_, Op::Play))) {
            sl.pending = None;
        } else if sl.state == LoopState::Overdubbing {
            self.end_overdub(s, cx);
        } else if sl.state != LoopState::Playing {
            return;
        }
        self.slots[s].state = match self.slots[s].state {
            LoopState::Playing => LoopState::Stopped,
            st => st,
        };
        self.silence(s, cx);
        self.emit_slot(s, cx);
    }

    fn overdub(&mut self, s: usize, cx: &mut Cx) {
        let now = self.now;
        let sl = &mut self.slots[s];
        match sl.state {
            LoopState::Playing if sl.cap.is_none() => {
                sl.state = LoopState::Overdubbing;
                sl.held = Notes::default();
                if sl.kind == Kind::Audio {
                    sl.cap = Some(Cap { overdub: true, written: now, to: i64::MAX });
                }
                self.emit_slot(s, cx);
            }
            LoopState::Overdubbing => self.end_overdub(s, cx),
            _ => {}
        }
    }

    fn end_overdub(&mut self, s: usize, cx: &mut Cx) {
        let now = self.now;
        let sl = &mut self.slots[s];
        sl.state = LoopState::Playing;
        if let Some(c) = &mut sl.cap {
            c.to = now;
            if c.written >= c.to {
                sl.cap = None;
            }
        }
        if sl.kind == Kind::Midi {
            let at = (now - sl.anchor).rem_euclid(sl.len) as u32;
            let held = sl.held;
            held.each(|ch, n| insert(sl, LoopEvent { offset: at, len: 3, data: [0x80 | ch, n, 0] }));
            sl.held = Notes::default();
        }
        self.emit_slot(s, cx);
    }

    fn erase(&mut self, s: usize, cx: &mut Cx) {
        if self.slots[s].state == LoopState::Empty && self.slots[s].pending.is_none() {
            return;
        }
        self.silence(s, cx);
        for b in self.slots[s].blocks.drain(..) {
            self.pool.release(b);
        }
        let sl = &mut self.slots[s];
        sl.events.clear();
        sl.state = LoopState::Empty;
        sl.pending = None;
        sl.cap = None;
        sl.len = 0;
        sl.muted = false;
        self.emit_slot(s, cx);
    }

    fn pend(&mut self, s: usize, at: i64, op: Op, cx: &mut Cx) {
        self.slots[s].pending = Some((at, op));
        self.emit_slot(s, cx);
    }

    fn fire(&mut self, s: usize, op: Op, at: i64, cx: &mut Cx) {
        match op {
            Op::Record if self.slots[s].state == LoopState::Empty => self.start_rec(s, at, cx),
            Op::Finish => match at - self.slots[s].rec_start {
                n if n > 0 => self.close(s, n, cx),
                _ => self.erase(s, cx),
            },
            Op::Play if self.slots[s].len > 0 => self.start_play(s, at, cx),
            _ => self.emit_slot(s, cx),
        }
    }

    fn run_due(&mut self, cx: &mut Cx) {
        for s in 0..self.slots.len() {
            if let Some((at, op)) = self.slots[s].pending
                && at <= self.now
            {
                self.slots[s].pending = None;
                self.fire(s, op, at, cx);
            }
        }
    }

    fn next_due(&self) -> Option<i64> {
        self.slots.iter().filter_map(|s| s.pending.map(|p| p.0)).min()
    }

    /// Note-offs for every note a MIDI loop has sounding.
    fn silence(&mut self, s: usize, cx: &mut Cx) {
        let sl = &mut self.slots[s];
        sl.sounding.each(|ch, n| cx.out.send(Port::Instrument, cx.frame, &[0x80 | ch, n, 0]));
        sl.sounding = Notes::default();
    }

    // ---- pulse ---------------------------------------------------------------------------

    fn tap(&mut self, cx: &mut Cx) {
        if !self.all_empty() {
            return;
        }
        let sr = self.cfg.sample_rate as i64;
        if let Some(t) = self.last_tap {
            let d = self.now - t;
            if d >= sr / 10 && d <= sr * 10 {
                self.set_pulse(Some(Pulse { origin: self.now, len: d }), cx);
            }
        }
        self.last_tap = Some(self.now);
    }

    fn set_pulse(&mut self, p: Option<Pulse>, cx: &mut Cx) {
        let was = self.pulse.is_some();
        self.pulse = p;
        if self.set.clock_out && was != p.is_some() {
            cx.midi(Port::Instrument, &[if p.is_some() { 0xFA } else { 0xFC }]);
        }
        cx.emit(Event::Pulse { len: p.map_or(0, |p| p.len as u64) });
    }

    // ---- scenes --------------------------------------------------------------------------

    fn scene(&mut self, i: usize, cx: &mut Cx) {
        let prev = self.scene_cur;
        if let Some((c, true)) = prev {
            self.store_scene(c); // a pending scene is stored when you leave it (or press it again)
        }
        self.scene_cur = Some((i, !self.scene_stored[i]));
        if self.scene_stored[i] && prev != Some((i, true)) {
            self.recall_scene(i, cx);
        }
        if let Some((c, _)) = prev {
            self.emit_scene(c, cx);
        }
        self.emit_scene(i, cx);
    }

    fn store_scene(&mut self, i: usize) {
        let n = self.slots.len();
        for (dst, s) in self.scene_slots[i * n..][..n].iter_mut().zip(&self.slots) {
            *dst = SceneSlot {
                playing: matches!(s.state, LoopState::Playing | LoopState::Overdubbing)
                    || matches!(s.pending, Some((_, Op::Play))),
                volume: s.volume,
                muted: s.muted,
            };
        }
        self.scene_stored[i] = true;
    }

    /// Apply only the difference, quantized like a press.
    fn recall_scene(&mut self, i: usize, cx: &mut Cx) {
        let n = self.slots.len();
        for s in 0..n {
            let t = self.scene_slots[i * n + s];
            let sl = &mut self.slots[s];
            if matches!(sl.state, LoopState::Empty | LoopState::Recording) {
                continue;
            }
            if sl.volume != t.volume || sl.muted != t.muted {
                sl.volume = t.volume;
                sl.muted = t.muted;
                self.emit_slot(s, cx);
            }
            let sl = &self.slots[s];
            let playing = matches!(sl.state, LoopState::Playing | LoopState::Overdubbing);
            let pending_play = matches!(sl.pending, Some((_, Op::Play)));
            if t.playing && !playing && !pending_play {
                self.play(s, cx);
            } else if !t.playing && (playing || pending_play) {
                self.stop(s, cx);
            }
        }
    }

    fn scene_state(&self, i: usize) -> SceneState {
        match self.scene_cur {
            Some((c, true)) if c == i => SceneState::Pending,
            Some((c, false)) if c == i => SceneState::Current,
            _ if self.scene_stored[i] => SceneState::Stored,
            _ => SceneState::Empty,
        }
    }

    // ---- events --------------------------------------------------------------------------

    fn emit_slot(&self, s: usize, cx: &mut Cx) {
        let sl = &self.slots[s];
        cx.emit(Event::Loop {
            slot: s as u16,
            state: sl.state,
            kind: sl.kind,
            volume: sl.volume,
            muted: sl.muted,
            pending: sl.pending.is_some(),
            len: sl.len as u64,
        });
    }

    fn emit_scene(&self, i: usize, cx: &mut Cx) {
        cx.emit(Event::Scene { scene: i as u8, state: self.scene_state(i) });
    }

    fn settings_with(&mut self, cx: &mut Cx, f: impl FnOnce(&mut Settings)) {
        f(&mut self.set);
        cx.emit(Event::Settings(self.set));
    }

    fn refresh(&mut self, cx: &mut Cx) {
        cx.emit(Event::Settings(self.set));
        cx.emit(Event::Pulse { len: self.pulse.map_or(0, |p| p.len as u64) });
        for s in 0..self.slots.len() {
            self.emit_slot(s, cx);
        }
        for i in 0..self.scene_stored.len() {
            self.emit_scene(i, cx);
        }
    }

    // ---- audio ---------------------------------------------------------------------------

    fn render(&mut self, input: &[&[f32]], output: &mut [&mut [f32]], i0: usize, i1: usize, cx: &mut Cx) {
        let (t0, t1) = (self.now, self.now + (i1 - i0) as i64);
        let (ch, h, bf) = (self.cfg.channels, self.cfg.history_frames.max(1), self.pool.frames);

        // 1. input → history (indexed by arrival time)
        for c in 0..ch {
            let src = input.get(c).or(input.last());
            let ring = &mut self.hist[c * h..][..h];
            for (k, t) in (t0..t1).enumerate() {
                let x = src.and_then(|s| s.get(i0 + k)).copied().unwrap_or(0.0);
                ring[t as usize % h] = from_f32(x);
            }
        }

        // 2. audio loop playback
        for o in output.iter_mut() {
            o[i0..i1].fill(0.0);
        }
        for s in &self.slots {
            let audible = matches!(s.state, LoopState::Playing | LoopState::Overdubbing);
            if s.kind != Kind::Audio || s.muted || !audible || s.len == 0 {
                continue;
            }
            let len = s.len as usize;
            let mut pos = (t0 - s.anchor).rem_euclid(s.len) as usize;
            let mut i = i0;
            while i < i1 {
                let (bi, off) = (pos / bf, pos % bf);
                let run = (i1 - i).min(bf - off).min(len - pos);
                if let Some(&b) = s.blocks.get(bi) {
                    for (c, o) in output.iter_mut().enumerate().take(ch) {
                        let src = &self.pool.chan(b, c)[off..off + run];
                        for (y, x) in o[i..i + run].iter_mut().zip(src) {
                            *y += s.volume * to_f32(*x);
                        }
                    }
                }
                i += run;
                pos = (pos + run) % len;
            }
        }

        // 3. captures (record + overdub), latency-compensated: musical time m arrived at m + latency
        let lat = self.set.latency as i64;
        let mut full = None;
        for (si, s) in self.slots.iter_mut().enumerate() {
            let Some(mut cap) = s.cap else { continue };
            let end = cap.to.min(t1 - lat);
            while cap.written < end {
                let m = cap.written;
                let (idx, max_run) = if cap.overdub {
                    let p = (m - s.anchor).rem_euclid(s.len);
                    (p as usize, (s.len - p) as usize)
                } else {
                    ((m - s.rec_start) as usize, usize::MAX)
                };
                let (bi, off) = (idx / bf, idx % bf);
                if !cap.overdub && bi == s.blocks.len() {
                    match self.pool.alloc() {
                        Some(b) => s.blocks.push(b),
                        None => {
                            full = Some(si);
                            break;
                        }
                    }
                }
                let Some(&b) = s.blocks.get(bi) else { break };
                let hp = (m + lat) as usize % h;
                let run = ((end - m) as usize).min(bf - off).min(max_run).min(h - hp);
                for c in 0..ch {
                    let src = &self.hist[c * h + hp..][..run];
                    let dst = &mut self.pool.chan_mut(b, c)[off..off + run];
                    if cap.overdub {
                        for (d, x) in dst.iter_mut().zip(src) {
                            *d = from_f32(to_f32(*d) + to_f32(*x));
                        }
                    } else {
                        dst.copy_from_slice(src);
                    }
                }
                cap.written += run as i64;
            }
            s.cap = (cap.written < cap.to).then_some(cap);
        }
        if let Some(s) = full {
            self.pool_full(s, cx);
        }

        // 4. MIDI loop playback
        for s in self.slots.iter_mut() {
            let audible = matches!(s.state, LoopState::Playing | LoopState::Overdubbing);
            if s.kind != Kind::Midi || s.muted || !audible || s.len == 0 {
                continue;
            }
            let mut pos = (t0 - s.anchor).rem_euclid(s.len);
            let mut t = t0;
            // Events overdubbed at this very frame were just heard live; they sit last at `pos`.
            let mut skip = 0..0;
            if s.fresh.0 == t0 {
                let b = s.events.partition_point(|e| (e.offset as i64) <= pos);
                skip = b.saturating_sub(s.fresh.1)..b;
            }
            while t < t1 {
                let run = (t1 - t).min(s.len - pos);
                let a = s.events.partition_point(|e| (e.offset as i64) < pos);
                let b = a + s.events[a..].partition_point(|e| (e.offset as i64) < pos + run);
                for (k, e) in s.events.iter().enumerate().take(b).skip(a) {
                    if skip.contains(&k) {
                        continue;
                    }
                    let mut d = e.data;
                    if let Some((c, n, on)) = note_of(&d[..e.len as usize]) {
                        if on {
                            d[2] = ((d[2] as f32 * s.volume) as u8).clamp(1, 127);
                        }
                        s.sounding.set(c, n, on);
                    }
                    let frame = i0 as i64 + (t - t0) + (e.offset as i64 - pos);
                    cx.out.send(Port::Instrument, frame as u32, &d[..e.len as usize]);
                }
                t += run;
                pos = 0;
                skip = 0..0;
            }
        }

        // 5. MIDI clock, 24 ppqn
        if let (true, Some(p)) = (self.set.clock_out, self.pulse) {
            let tpp = 24 * self.set.beats_per_pulse.max(1) as i64;
            let tick = |k: i64| p.origin + (k * p.len).div_euclid(tpp);
            let mut k = ((t0 - p.origin) * tpp).div_euclid(p.len);
            while tick(k) < t0 {
                k += 1;
            }
            while tick(k) < t1 {
                cx.out.send(Port::Instrument, (i0 as i64 + tick(k) - t0) as u32, &[0xF8]);
                k += 1;
            }
        }

        // 6. master + limiter; extra output channels mirror the last loop channel
        let m = self.set.master;
        for o in output.iter_mut().take(ch) {
            for y in &mut o[i0..i1] {
                *y = soft_clip(*y * m);
            }
        }
        for c in ch..output.len() {
            let (a, b) = output.split_at_mut(c);
            b[0][i0..i1].copy_from_slice(&a[ch - 1][i0..i1]);
        }
        self.now = t1;
    }

    /// The pool ran dry mid-capture: close the recording at what we have (on the grid).
    fn pool_full(&mut self, s: usize, cx: &mut Cx) {
        let sl = &mut self.slots[s];
        let got = sl.cap.map_or(0, |c| c.written - sl.rec_start);
        sl.cap = None;
        cx.emit(Event::PoolFull { slot: s as u16 });
        if sl.state != LoopState::Recording {
            sl.len = sl.len.min(got); // tail of a just-closed loop
            return;
        }
        sl.pending = None;
        let len = match self.grid() {
            Some(p) => got / p.len * p.len,
            None => got,
        };
        if len > 0 {
            if self.set.sync && self.pulse.is_none() {
                let rec_start = self.slots[s].rec_start;
                self.set_pulse(Some(Pulse { origin: rec_start, len }), cx);
            }
            self.close(s, len, cx);
        } else {
            self.erase(s, cx);
        }
    }

    // ---- save / load ---------------------------------------------------------------------

    fn exportable(&self, s: usize) -> bool {
        let sl = &self.slots[s];
        sl.len > 0 && matches!(sl.state, LoopState::Playing | LoopState::Stopped | LoopState::Overdubbing)
    }

    fn fill_snapshot(&mut self, snap: &mut Snapshot) {
        if let Some((c, true)) = self.scene_cur {
            self.store_scene(c);
            self.scene_cur = Some((c, false));
        }
        // Phases are relative to the last pulse boundary, so a load starts on a boundary.
        let b = self.pulse.map_or(self.now, |p| self.now - p.pos(self.now));
        snap.version = 1;
        snap.sample_rate = self.cfg.sample_rate;
        snap.channels = self.cfg.channels as u16;
        snap.pulse = self.pulse.map(|p| p.len as u64);
        snap.settings = self.set;
        snap.loops.clear();
        for s in 0..self.slots.len() {
            let sl = &self.slots[s];
            if !self.exportable(s) || snap.loops.len() == snap.loops.capacity() {
                continue;
            }
            snap.loops.push(LoopMeta {
                slot: s as u16,
                kind: sl.kind,
                len: sl.len as u64,
                phase: (b - sl.anchor).rem_euclid(sl.len) as u64,
                volume: sl.volume,
                muted: sl.muted,
                playing: matches!(sl.state, LoopState::Playing | LoopState::Overdubbing)
                    || matches!(sl.pending, Some((_, Op::Play))),
            });
        }
        let n = self.slots.len();
        for (i, sc) in snap.scenes.iter_mut().enumerate().take(self.scene_stored.len()) {
            sc.stored = self.scene_stored[i];
            if sc.slots.len() == n {
                sc.slots.copy_from_slice(&self.scene_slots[i * n..][..n]);
            }
        }
    }

    fn fill_chunk(&mut self, ch: &mut Chunk) {
        ch.frames = 0;
        ch.midi.clear();
        while let Some((s, off)) = self.export {
            if s >= self.slots.len() {
                self.export = None;
                return;
            }
            if !self.exportable(s) {
                self.export = Some((s + 1, 0));
                continue;
            }
            let sl = &self.slots[s];
            ch.slot = s as u16;
            ch.offset = off as u64;
            let done = match sl.kind {
                Kind::Audio => {
                    let (bf, cap) = (self.pool.frames, ch.capacity());
                    let frames = (sl.len as usize - off).min(cap);
                    let mut k = 0;
                    while k < frames {
                        let (bi, o) = ((off + k) / bf, (off + k) % bf);
                        let run = (frames - k).min(bf - o);
                        for c in 0..self.cfg.channels.min(ch.channels()) {
                            let src = &self.pool.chan(sl.blocks[bi], c)[o..o + run];
                            for (d, x) in ch.audio[c * cap + k..][..run].iter_mut().zip(src) {
                                *d = to_f32(*x);
                            }
                        }
                        k += run;
                    }
                    ch.frames = frames;
                    off + frames >= sl.len as usize
                }
                Kind::Midi => {
                    let n = (sl.events.len() - off).min(ch.midi.capacity());
                    ch.midi.extend_from_slice(&sl.events[off..off + n]);
                    off + n >= sl.events.len()
                }
            };
            let next = off + ch.frames + ch.midi.len();
            self.export = Some(if done { (s + 1, 0) } else { (s, next) });
            if ch.frames > 0 || !ch.midi.is_empty() {
                return;
            }
        }
    }

    fn import(&mut self, snap: &Snapshot, cx: &mut Cx) {
        for s in 0..self.slots.len() {
            self.erase(s, cx);
        }
        self.set_pulse(None, cx);
        let latency = self.set.latency;
        self.set = Settings { latency, ..snap.settings }; // latency belongs to the hardware
        self.import_pulse = snap.pulse;
        self.export = None;
        let n = self.slots.len();
        self.scene_cur = None;
        for (i, sc) in snap.scenes.iter().enumerate().take(self.scene_stored.len()) {
            self.scene_stored[i] = sc.stored && sc.slots.len() == n;
            if self.scene_stored[i] {
                self.scene_slots[i * n..][..n].copy_from_slice(&sc.slots);
            }
        }
        let bf = self.pool.frames;
        for lm in &snap.loops {
            let s = lm.slot as usize;
            if s >= n || lm.len == 0 {
                continue;
            }
            let sl = &mut self.slots[s];
            if lm.kind == Kind::Audio {
                for _ in 0..(lm.len as usize).div_ceil(bf) {
                    match self.pool.alloc() {
                        Some(b) => sl.blocks.push(b),
                        None => break,
                    }
                }
                if sl.blocks.len() * bf < lm.len as usize {
                    for b in sl.blocks.drain(..) {
                        self.pool.release(b);
                    }
                    cx.emit(Event::PoolFull { slot: s as u16 });
                    continue;
                }
            }
            sl.kind = lm.kind;
            sl.len = lm.len as i64;
            sl.volume = lm.volume;
            sl.muted = lm.muted;
            sl.state = LoopState::Stopped;
            sl.import = Some((lm.phase as i64, lm.playing));
        }
    }

    fn import_chunk(&mut self, ch: &Chunk) {
        let Some(sl) = self.slots.get_mut(ch.slot as usize) else { return };
        if sl.import.is_none() {
            return;
        }
        let bf = self.pool.frames;
        let (off, cap) = (ch.offset as usize, ch.capacity());
        let frames = ch.frames.min((sl.len as usize).saturating_sub(off));
        let mut k = 0;
        while k < frames {
            let (bi, o) = ((off + k) / bf, (off + k) % bf);
            let run = (frames - k).min(bf - o);
            for c in 0..self.cfg.channels {
                let src = ch.channels().max(1);
                let from = &ch.audio[(c % src) * cap + k..][..run];
                for (d, x) in self.pool.chan_mut(sl.blocks[bi], c)[o..o + run].iter_mut().zip(from) {
                    *d = from_f32(*x);
                }
            }
            k += run;
        }
        for e in &ch.midi {
            if (e.offset as i64) < sl.len && sl.events.len() < sl.events.capacity() {
                insert(sl, *e);
            }
        }
    }

    fn import_done(&mut self, cx: &mut Cx) {
        let t0 = self.now;
        if let Some(len) = self.import_pulse.take() {
            self.set_pulse(Some(Pulse { origin: t0, len: len as i64 }), cx);
        }
        for s in 0..self.slots.len() {
            let sl = &mut self.slots[s];
            if let Some((phase, playing)) = sl.import.take() {
                sl.anchor = t0 - phase;
                if playing {
                    sl.state = LoopState::Playing;
                }
            }
        }
        self.refresh(cx);
    }
}

/// Insert keeping offsets sorted; never grows past capacity.
fn insert(s: &mut Slot, e: LoopEvent) {
    if s.events.len() < s.events.capacity() {
        let i = s.events.partition_point(|x| x.offset <= e.offset);
        s.events.insert(i, e);
    }
}

/// Record one input event into a MIDI loop. Note-ons leave room to close every held note.
fn add_event(s: &mut Slot, offset: i64, e: &MidiEvent, cap: usize) {
    let note = note_of(e.bytes());
    match note {
        Some((c, n, true)) if s.events.len() + s.held.count() + 1 < cap => s.held.set(c, n, true),
        Some((c, n, false)) if s.held.get(c, n) => s.held.set(c, n, false),
        None if s.events.len() + s.held.count() < cap => {}
        _ => return, // full, or a note-off for a note we did not record
    }
    insert(s, LoopEvent { offset: offset as u32, len: e.len, data: e.data });
}

/// Append note-offs at `at` for notes left on at the end of a MIDI loop.
fn close_notes(s: &mut Slot, at: u32) {
    let mut on = Notes::default();
    for e in &s.events {
        if let Some((c, n, o)) = note_of(&e.data[..e.len as usize]) {
            on.set(c, n, o);
        }
    }
    on.each(|c, n| insert(s, LoopEvent { offset: at, len: 3, data: [0x80 | c, n, 0] }));
    s.held = Notes::default();
}
