use uphonor_core::{Action, Controller, Event, LoopState, MidiEvent, Port, SceneState};

/// Holophonor's Launchpad layout: 32 loops on the top four rows, 8 scenes on the right column,
/// function buttons on the top row. The bottom four rows are unused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Model {
    X,
    Mk2,
    S,
}

// Top-row function buttons, left to right.
const STOP_ALL: u8 = 2;
const TAP: u8 = 4;
const CUT: u8 = 5;
const OVERDUB: u8 = 6;
const SHIFT: u8 = 7;

/// LED mode: Launchpad X and MK2 pick it by MIDI channel. The S only has static colours.
#[derive(Clone, Copy)]
enum Mode {
    Static = 0,
    Flash = 1,
    Pulse = 2,
}

struct Palette {
    empty: u8,
    recording: u8,
    stopped: u8,
    green: [u8; 8],
    cut: u8,
    erase: u8,
    pulse: u8,
    scene: u8,
    inactive: u8,
}

const NOVATION_RGB: Palette = Palette {
    empty: 0,
    recording: 5,
    stopped: 43,
    green: [123, 23, 64, 22, 76, 87, 21, 122],
    cut: 13,
    erase: 84,
    pulse: 53,
    scene: 122,
    inactive: 1,
};

/// Launchpad S velocities: red bits 0–1, green bits 4–5, 12 = copy + clear flags.
const LAUNCHPAD_S: Palette = Palette {
    empty: 12,
    recording: 15,
    stopped: 46,
    green: [28, 28, 44, 44, 60, 60, 60, 60],
    cut: 63,
    erase: 47,
    pulse: 60,
    scene: 60,
    inactive: 12,
};

#[derive(Clone, Copy)]
struct View {
    state: LoopState,
    pending: bool,
    volume: f32,
}

pub struct Launchpad {
    model: Model,
    shift: bool,
    cut: bool,
    overdub: bool,
    loops: [View; 32],
}

impl Launchpad {
    pub fn new(model: Model) -> Self {
        let v = View { state: LoopState::Empty, pending: false, volume: 1.0 };
        Launchpad { model, shift: false, cut: false, overdub: false, loops: [v; 32] }
    }

    fn palette(&self) -> &'static Palette {
        if self.model == Model::S { &LAUNCHPAD_S } else { &NOVATION_RGB }
    }

    fn fn_base(&self) -> u8 {
        if self.model == Model::X { 91 } else { 104 }
    }

    fn loop_note(&self, l: usize) -> u8 {
        let (r, c) = ((l / 8) as u8, (l % 8) as u8);
        if self.model == Model::S { r * 16 + c } else { (8 - r) * 10 + c + 1 }
    }

    fn scene_note(&self, i: u8) -> u8 {
        if self.model == Model::S { i * 16 + 8 } else { (8 - i) * 10 + 9 }
    }

    /// Grid note → (loop, scene).
    fn pad(&self, n: u8) -> (Option<usize>, Option<u8>) {
        if self.model == Model::S {
            let (r, c) = (n / 16, n % 16);
            return match c {
                8 if r < 8 => (None, Some(r)),
                0..8 if r < 4 => (Some((r * 8 + c) as usize), None),
                _ => (None, None),
            };
        }
        let (r, c) = (n / 10, n % 10);
        match (r, c) {
            (1..=8, 9) => (None, Some(8 - r)),
            (5..=8, 1..=8) => (Some(((8 - r) * 8 + c - 1) as usize), None),
            _ => (None, None),
        }
    }

    fn led(&self, out: &mut dyn FnMut(Port, &[u8]), cc: bool, id: u8, color: u8, mode: Mode) {
        let ch = if self.model == Model::S { 0 } else { mode as u8 };
        out(Port::Control, &[if cc { 0xB0 } else { 0x90 } | ch, id, color]);
    }

    fn fn_led(&self, out: &mut dyn FnMut(Port, &[u8]), button: u8, color: u8) {
        self.led(out, true, self.fn_base() + button, color, Mode::Static);
    }

    fn loop_led(&self, l: usize, out: &mut dyn FnMut(Port, &[u8])) {
        let (p, v) = (self.palette(), self.loops[l]);
        let green = p.green[((v.volume * 127.0).clamp(0.0, 127.0) as usize) >> 4];
        let (color, mode) = match (v.state, v.pending) {
            (LoopState::Empty, false) => (p.empty, Mode::Static),
            (LoopState::Empty | LoopState::Recording, true) => (p.recording, Mode::Flash),
            (_, true) => (green, Mode::Flash),
            (LoopState::Recording, _) => (p.recording, Mode::Pulse),
            (LoopState::Overdubbing, _) => (p.recording, Mode::Static),
            (LoopState::Playing, _) => (green, Mode::Pulse),
            (LoopState::Stopped, _) => (p.stopped, Mode::Static),
        };
        self.led(out, false, self.loop_note(l), color, mode);
    }

    fn press(&mut self, l: usize, vel: u8, act: &mut dyn FnMut(Action)) {
        let (s, v) = (l as u16, vel as f32 / 127.0);
        let st = self.loops[l].state;
        if self.shift {
            act(Action::Erase(s));
        } else if self.cut && matches!(st, LoopState::Playing | LoopState::Stopped) {
            act(Action::Volume(s, v));
            act(Action::Play(s)); // retrigger from the start
        } else if self.overdub && matches!(st, LoopState::Playing | LoopState::Overdubbing) {
            act(Action::Overdub(s));
        } else {
            if st == LoopState::Stopped {
                act(Action::Volume(s, v));
            }
            act(Action::Toggle(s));
        }
    }
}

impl Controller for Launchpad {
    fn on_midi(&mut self, e: &MidiEvent, act: &mut dyn FnMut(Action), out: &mut dyn FnMut(Port, &[u8])) {
        let [s, n, v] = e.data;
        let p = self.palette();
        match s {
            // The Launchpad X sends the right column as CCs in programmer mode; MK2 and S as notes.
            0x90 | 0xB0 if v > 0 && (s == 0x90 || self.pad(n).1.is_some()) => match self.pad(n) {
                (Some(l), _) => self.press(l, v, act),
                (_, Some(i)) if self.shift => act(Action::SceneErase(i)),
                (_, Some(i)) => act(Action::Scene(i)),
                _ => {}
            },
            0xB0 => match n.wrapping_sub(self.fn_base()) {
                STOP_ALL if v > 0 => act(Action::StopAll),
                TAP if v > 0 => act(if self.shift { Action::ClearPulse } else { Action::Tap }),
                CUT => {
                    self.cut = v > 0;
                    self.fn_led(out, CUT, if self.cut { p.cut } else { p.empty });
                }
                OVERDUB if v > 0 => {
                    self.overdub = !self.overdub;
                    self.fn_led(out, OVERDUB, if self.overdub { p.recording } else { p.empty });
                }
                SHIFT => {
                    self.shift = v > 0;
                    self.fn_led(out, SHIFT, if self.shift { p.erase } else { p.empty });
                }
                _ => {}
            },
            _ => {}
        }
    }

    fn on_event(&mut self, e: &Event, out: &mut dyn FnMut(Port, &[u8])) {
        let p = self.palette();
        match *e {
            Event::Loop { slot, state, volume, pending, .. } if (slot as usize) < self.loops.len() => {
                self.loops[slot as usize] = View { state, pending, volume };
                self.loop_led(slot as usize, out);
            }
            Event::Scene { scene, state } if scene < 8 => {
                let (color, mode) = match state {
                    SceneState::Empty => (p.empty, Mode::Static),
                    SceneState::Stored => (p.stopped, Mode::Static),
                    SceneState::Current => (p.scene, Mode::Pulse),
                    SceneState::Pending => (p.recording, Mode::Pulse),
                };
                self.led(out, false, self.scene_note(scene), color, mode);
            }
            Event::Pulse { len } => {
                let c = if len > 0 { p.pulse } else { p.inactive };
                self.fn_led(out, TAP, c);
                if self.model == Model::X {
                    self.led(out, true, 99, c, Mode::Static); // logo
                }
            }
            _ => {}
        }
    }

    fn init(&mut self, out: &mut dyn FnMut(Port, &[u8])) {
        match self.model {
            Model::X => out(Port::Control, &[0xF0, 0x00, 0x20, 0x29, 0x02, 0x0C, 0x0E, 0x01, 0xF7]), // programmer mode
            Model::Mk2 => out(Port::Control, &[0xF0, 0x00, 0x20, 0x29, 0x02, 0x18, 0x22, 0x00, 0xF7]), // session layout
            Model::S => out(Port::Control, &[0xB0, 0x00, 0x01]),
        }
        let p = self.palette();
        for b in 0..8 {
            self.fn_led(out, b, p.empty);
        }
        self.fn_led(out, STOP_ALL, p.stopped);
    }

    fn exit(&mut self, out: &mut dyn FnMut(Port, &[u8])) {
        match self.model {
            Model::X => out(Port::Control, &[0xF0, 0x00, 0x20, 0x29, 0x02, 0x0C, 0x0E, 0x00, 0xF7]), // live mode
            Model::Mk2 => out(Port::Control, &[0xF0, 0x00, 0x20, 0x29, 0x02, 0x18, 0x0E, 0x00, 0xF7]), // all LEDs off
            Model::S => out(Port::Control, &[0xB0, 0x00, 0x00]),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    extern crate std;
    use std::vec::Vec;

    fn send(lp: &mut Launchpad, b: [u8; 3]) -> (Vec<Action>, Vec<Vec<u8>>) {
        let (mut a, mut o) = (Vec::new(), Vec::new());
        let e = MidiEvent::new(0, Port::Control, &b).unwrap();
        lp.on_midi(&e, &mut |x| a.push(x), &mut |_, b| o.push(b.to_vec()));
        (a, o)
    }

    fn set(lp: &mut Launchpad, slot: u16, state: LoopState) -> Vec<Vec<u8>> {
        let mut o = Vec::new();
        let e = Event::Loop {
            slot,
            state,
            kind: uphonor_core::Kind::Audio,
            volume: 1.0,
            muted: false,
            pending: false,
            len: 1,
        };
        lp.on_event(&e, &mut |_, b| o.push(b.to_vec()));
        o
    }

    #[test]
    fn layout() {
        for m in [Model::X, Model::Mk2, Model::S] {
            let lp = Launchpad::new(m);
            for l in 0..32 {
                assert_eq!(lp.pad(lp.loop_note(l)), (Some(l), None), "{m:?} loop {l}");
            }
            for i in 0..8 {
                assert_eq!(lp.pad(lp.scene_note(i)), (None, Some(i)), "{m:?} scene {i}");
            }
        }
        let lp = Launchpad::new(Model::X);
        assert_eq!((lp.loop_note(0), lp.loop_note(7), lp.loop_note(31)), (81, 88, 58));
        assert_eq!((lp.scene_note(0), lp.scene_note(7)), (89, 19));
        assert_eq!(Launchpad::new(Model::S).loop_note(8), 16);
        assert_eq!(lp.pad(48), (None, None)); // bottom rows unused
    }

    #[test]
    fn workflow() {
        let mut lp = Launchpad::new(Model::X);
        assert_eq!(send(&mut lp, [0x90, 81, 100]).0, [Action::Toggle(0)]);
        assert_eq!(set(&mut lp, 0, LoopState::Recording), [[0x92, 81, 5]]);
        set(&mut lp, 0, LoopState::Playing);
        assert_eq!(send(&mut lp, [0x90, 81, 100]).0, [Action::Toggle(0)]);
        set(&mut lp, 0, LoopState::Stopped);
        assert_eq!(send(&mut lp, [0x90, 81, 64]).0, [Action::Volume(0, 64.0 / 127.0), Action::Toggle(0)]);
        // cut held: retrigger at velocity
        assert_eq!(send(&mut lp, [0xB0, 96, 127]).1, [[0xB0, 96, 13]]);
        assert_eq!(send(&mut lp, [0x90, 81, 127]).0, [Action::Volume(0, 1.0), Action::Play(0)]);
        send(&mut lp, [0xB0, 96, 0]);
        // overdub latch
        set(&mut lp, 0, LoopState::Playing);
        send(&mut lp, [0xB0, 97, 127]);
        send(&mut lp, [0xB0, 97, 0]);
        assert_eq!(send(&mut lp, [0x90, 81, 127]).0, [Action::Overdub(0)]);
        send(&mut lp, [0xB0, 97, 127]);
        // shift: erase, scene erase, clear pulse
        send(&mut lp, [0xB0, 98, 127]);
        assert_eq!(send(&mut lp, [0x90, 81, 127]).0, [Action::Erase(0)]);
        assert_eq!(send(&mut lp, [0xB0, 89, 127]).0, [Action::SceneErase(0)]);
        assert_eq!(send(&mut lp, [0xB0, 95, 127]).0, [Action::ClearPulse]);
        send(&mut lp, [0xB0, 98, 0]);
        assert_eq!(send(&mut lp, [0xB0, 79, 127]).0, [Action::Scene(1)]);
        assert_eq!(send(&mut lp, [0xB0, 93, 127]).0, [Action::StopAll]);
        assert_eq!(send(&mut lp, [0xB0, 95, 127]).0, [Action::Tap]);
    }
}
