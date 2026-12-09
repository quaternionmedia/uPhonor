use uphonor_core::{Action, Controller, Event, LoopState, MidiEvent, Port};

/// Legacy mode: drive an external freewheeling looper the way holophonor did, from any map.
///
/// The engine keeps running as a silent shadow (the host turns sync off and the master down),
/// so the map's LEDs follow its loop states. Each state change is sent to freewheeling on the
/// instrument MIDI out, channel 1, with note = slot (slots 0–127):
///
/// | Change | Messages |
/// |---|---|
/// | empty → recording | Note `n` 127 |
/// | recording or overdubbing → playing | Note `n` 1, Note `n` 1, Note `n` 100 |
/// | stopped → playing | Note `n` 100 |
/// | → stopped | Note `n` 1 (twice from recording or overdubbing) |
/// | playing → overdubbing | CC 97 127, Note `n` 127, CC 97 0 |
/// | → empty (erase) | Note `n` 1 if it was running, then CC 98 127, Note `n` 127, CC 98 0 |
///
/// Tap sends CC 95 127 and clearing the pulse sends CC 108 0.
pub struct Freewheeling<C> {
    inner: C,
    state: [LoopState; 128],
}

impl<C> Freewheeling<C> {
    pub fn new(inner: C) -> Self {
        Freewheeling { inner, state: [LoopState::Empty; 128] }
    }
}

impl<C: Controller> Controller for Freewheeling<C> {
    fn on_midi(&mut self, e: &MidiEvent, act: &mut dyn FnMut(Action), out: &mut dyn FnMut(Port, &[u8])) {
        let (mut taps, mut clear) = (0, false);
        self.inner.on_midi(
            e,
            &mut |a| {
                match a {
                    Action::Tap => taps += 1,
                    Action::ClearPulse => clear = true,
                    _ => {}
                }
                act(a)
            },
            out,
        );
        for _ in 0..taps {
            out(Port::Instrument, &[0xB0, 95, 127]);
        }
        if clear {
            out(Port::Instrument, &[0xB0, 108, 0]);
        }
    }

    fn on_event(&mut self, e: &Event, out: &mut dyn FnMut(Port, &[u8])) {
        if let Event::Loop { slot, state, .. } = *e
            && let Some(prev) = self.state.get_mut(slot as usize)
        {
            use LoopState::*;
            let old = core::mem::replace(prev, state);
            let n = slot as u8;
            let mut note = |v| out(Port::Instrument, &[0x90, n, v]);
            let running = matches!(old, Recording | Overdubbing);
            match state {
                _ if state == old => {}
                Recording => note(127),
                Playing if running => [1, 1, 100].into_iter().for_each(note),
                Playing => note(100),
                Stopped => (0..1 + running as u8).for_each(|_| note(1)),
                Overdubbing => {
                    out(Port::Instrument, &[0xB0, 97, 127]);
                    out(Port::Instrument, &[0x90, n, 127]);
                    out(Port::Instrument, &[0xB0, 97, 0]);
                }
                Empty => {
                    if old != Stopped {
                        note(1);
                    }
                    out(Port::Instrument, &[0xB0, 98, 127]);
                    out(Port::Instrument, &[0x90, n, 127]);
                    out(Port::Instrument, &[0xB0, 98, 0]);
                }
            }
        }
        self.inner.on_event(e, out);
    }

    fn init(&mut self, out: &mut dyn FnMut(Port, &[u8])) {
        self.inner.init(out);
    }

    fn exit(&mut self, out: &mut dyn FnMut(Port, &[u8])) {
        self.inner.exit(out);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Generic;
    extern crate std;
    use std::vec::Vec;
    use uphonor_core::Kind;

    fn ev(f: &mut Freewheeling<Generic>, slot: u16, state: LoopState) -> Vec<Vec<u8>> {
        let mut v = Vec::new();
        let e = Event::Loop { slot, state, kind: Kind::Audio, volume: 1.0, muted: false, pending: false, len: 0 };
        f.on_event(&e, &mut |p, b| {
            if p == Port::Instrument {
                v.push(b.to_vec())
            }
        });
        v
    }

    #[test]
    fn holophonor_messages() {
        use LoopState::*;
        let mut f = Freewheeling::new(Generic::default());
        assert_eq!(ev(&mut f, 3, Recording), [[0x90, 3, 127]]);
        assert_eq!(ev(&mut f, 3, Playing), [[0x90, 3, 1], [0x90, 3, 1], [0x90, 3, 100]]);
        assert_eq!(ev(&mut f, 3, Playing), Vec::<Vec<u8>>::new());
        assert_eq!(ev(&mut f, 3, Overdubbing), [[0xB0, 97, 127], [0x90, 3, 127], [0xB0, 97, 0]]);
        assert_eq!(ev(&mut f, 3, Stopped), [[0x90, 3, 1], [0x90, 3, 1]]);
        assert_eq!(ev(&mut f, 3, Playing), [[0x90, 3, 100]]);
        assert_eq!(ev(&mut f, 3, Empty), [[0x90, 3, 1], [0xB0, 98, 127], [0x90, 3, 127], [0xB0, 98, 0]]);
        assert_eq!(ev(&mut f, 200, Recording), Vec::<Vec<u8>>::new());
    }
}
