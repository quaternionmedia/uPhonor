use uphonor_core::{Action, Controller, Event, MidiEvent, Port};

/// uPhonor's original map, on any channel:
///
/// | Message | Action |
/// |---|---|
/// | Note On `n`, velocity `v` | loop `n`: volume `v/127`, then toggle (normal) or start (trigger) |
/// | Note Off `n` | trigger mode only: release loop `n` |
/// | CC 7 | master volume |
/// | CC 77 | trigger mode: ≥ 64 on, 1–63 off, 0 toggles |
/// | CC 78 | sync: same rule |
/// | CC 79 / 80 | play / record cutoff, fraction of the pulse |
/// | CC 81 > 0 | save |
///
/// CC 74 (speed), 75 (pitch) and 76 (record-player) are reserved for v2.
#[derive(Default)]
pub struct Generic {
    trigger: bool,
    sync: bool,
}

/// uPhonor's switch CCs: 0 toggles, 1–63 off, 64–127 on.
fn switch(v: u8, cur: bool) -> bool {
    match v {
        0 => !cur,
        1..=63 => false,
        _ => true,
    }
}

impl Controller for Generic {
    fn on_midi(&mut self, e: &MidiEvent, act: &mut dyn FnMut(Action), _out: &mut dyn FnMut(Port, &[u8])) {
        let [s, a, v] = e.data;
        let (slot, f) = (a as u16, v as f32 / 127.0);
        match (s & 0xF0, a) {
            (0x90, _) if v > 0 => {
                act(Action::Volume(slot, f));
                act(Action::Toggle(slot));
            }
            (0x80 | 0x90, _) if self.trigger => act(Action::Release(slot)),
            (0xB0, 7) => act(Action::Master(f)),
            (0xB0, 77) => self.trigger = switch(v, self.trigger),
            (0xB0, 78) => act(Action::Sync(switch(v, self.sync))),
            (0xB0, 79) => act(Action::PlayCutoff(f)),
            (0xB0, 80) => act(Action::RecCutoff(f)),
            (0xB0, 81) if v > 0 => act(Action::Save),
            _ => {}
        }
    }

    fn on_event(&mut self, e: &Event, _out: &mut dyn FnMut(Port, &[u8])) {
        if let Event::Settings(s) = e {
            self.sync = s.sync;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    extern crate std;
    use std::vec::Vec;

    fn send(g: &mut Generic, b: [u8; 3]) -> Vec<Action> {
        let mut v = Vec::new();
        g.on_midi(&MidiEvent::new(0, Port::Control, &b).unwrap(), &mut |a| v.push(a), &mut |_, _| {});
        v
    }

    #[test]
    fn map() {
        let mut g = Generic { sync: true, ..Default::default() };
        assert_eq!(send(&mut g, [0x93, 5, 127]), [Action::Volume(5, 1.0), Action::Toggle(5)]);
        assert_eq!(send(&mut g, [0x90, 5, 0]), []); // velocity 0 is a note-off
        assert_eq!(send(&mut g, [0xB0, 78, 0]), [Action::Sync(false)]);
        assert_eq!(send(&mut g, [0xB0, 77, 127]), []);
        assert_eq!(send(&mut g, [0x80, 5, 0]), [Action::Release(5)]);
        assert_eq!(send(&mut g, [0x90, 5, 0]), [Action::Release(5)]);
        assert_eq!(send(&mut g, [0xB0, 81, 0]), []);
        assert_eq!(send(&mut g, [0xB0, 81, 1]), [Action::Save]);
    }
}
