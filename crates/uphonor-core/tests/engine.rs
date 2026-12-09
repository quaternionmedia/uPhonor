mod common;
use common::*;
use proptest::prelude::*;
use uphonor_core::*;

/// Audio loops, pending + backfilled records, overdub, a MIDI loop with a held note.
fn script() -> Vec<(u64, Port, [u8; 3])> {
    vec![
        note(100, 0),   // record slot 0
        note(1100, 0),  // close: pulse = 1000, origin 100
        note(1750, 1),  // past the cutoff: pending record at 2100
        note(3300, 1),  // 1200 frames late by 200 ≤ 500: cut back to 1000 now
        cc(3700, 1, 0), // overdub slot 0
        cc(4200, 1, 0), // end overdub
        cc(4000, 3, 127),
        note(4100, 2), // MIDI loop, starts on the boundary
        inst(4150, 0x90, 60, 100),
        inst(4400, 0x80, 60, 0),
        inst(4700, 0x91, 64, 90), // held across the end of the loop
        note(5150, 2),
        cc(5300, 4, 1), // stop slot 1
        note(5900, 1),  // after the cutoff: pending play at 6100
        cc(6000, 1, 2), // overdub the MIDI loop
        inst(6050, 0x90, 67, 80),
        inst(6300, 0x80, 67, 0),
        cc(6400, 1, 2),
        cc(7000, 2, 0), // erase slot 0
    ]
}

fn run_with(block: usize) -> Host {
    let mut s = script();
    s.sort_by_key(|e| e.0);
    let mut h = Host::new(cfg(), 9000);
    h.run(9000, block, x, &s);
    h
}

#[test]
fn block_size_independent() {
    let a = run_with(1);
    for block in [7, 64, 1000, 1024, 4096] {
        let b = run_with(block);
        assert!(a.out == b.out, "audio differs at block size {block}");
        assert_eq!(a.midi_out, b.midi_out, "MIDI differs at block size {block}");
    }
    assert_eq!(a.pulse(), 1000); // erasing a loop keeps the pulse
}

#[test]
fn pending_record_starts_on_the_boundary() {
    let mut h = Host::new(cfg(), 6000);
    let s = [note(100, 0), note(1100, 0), note(1750, 1), note(3300, 1), cc(3300, 4, 0)];
    h.run(5000, 64, x, &s);
    assert_eq!(h.pulse(), 1000);
    assert_eq!(h.slot(1), (LoopState::Playing, 1000, false));
    // Slot 0 stopped at 3300; slot 1 alone holds input [2100, 3100) anchored at 2100.
    for t in 3400..5000u64 {
        assert_eq!(h.out[t as usize], x(2100 + (t - 2100) % 1000), "t = {t}");
    }
}

#[test]
fn early_record_backfills_from_the_boundary() {
    let mut h = Host::new(cfg(), 6000);
    let s = [note(100, 0), note(1100, 0), note(2300, 1), cc(2400, 4, 0), note(4150, 1)];
    h.run(5000, 64, x, &s);
    assert_eq!(h.slot(1), (LoopState::Playing, 2000, false));
    for t in 4150..5000u64 {
        assert_eq!(h.out[t as usize], x(2100 + (t - 2100) % 2000), "t = {t}");
    }
}

#[test]
fn late_play_waits_for_the_boundary_and_starts_from_zero() {
    let mut h = Host::new(cfg(), 6000);
    let s = [note(100, 0), note(1100, 0), cc(1200, 4, 0), note(1700, 0)];
    h.run(3000, 64, x, &s);
    assert!(h.out[1200..2100].iter().all(|&y| y == 0.0));
    for t in 2100..3000u64 {
        assert_eq!(h.out[t as usize], x(100 + (t - 2100)), "t = {t}");
    }
}

#[test]
fn latency_is_compensated() {
    let mut h = Host::new(cfg(), 4000);
    h.act(Action::Latency(30));
    // The input arrives 30 frames late, so what was played at musical time t is x(t + 30).
    h.run(3000, 64, x, &[note(100, 0), note(1100, 0)]);
    for t in 1100..3000u64 {
        assert_eq!(h.out[t as usize], x(100 + (t - 100) % 1000 + 30), "t = {t}");
    }
}

#[test]
fn midi_loop_closes_held_notes_and_does_not_echo_overdubs() {
    let mut h = Host::new(cfg(), 5000);
    h.act(Action::RecKind(Kind::Midi));
    let s = [
        note(0, 0),
        inst(10, 0x90, 60, 100),  // never released
        inst(500, 0x90, 64, 100), // never released
        note(1000, 0),
        cc(1100, 1, 0),
        inst(1200, 0x90, 67, 100),
        inst(1300, 0x80, 67, 0),
        cc(1400, 1, 0),
        cc(2500, 4, 0),
    ];
    h.run(3000, 64, x, &s);
    let notes: Vec<_> = h.midi_out.iter().filter(|m| m.1 == I).map(|m| (m.0, m.2)).collect();
    assert_eq!(
        notes,
        vec![
            (1010, [0x90, 60, 100]),
            (1500, [0x90, 64, 100]),
            (1999, [0x80, 60, 0]), // both held notes are closed at the loop end
            (1999, [0x80, 64, 0]),
            (2010, [0x90, 60, 100]),
            (2200, [0x90, 67, 100]),
            (2300, [0x80, 67, 0]),
            (2500, [0x80, 60, 0]), // stop silences what is still sounding
        ]
    );
}

#[test]
fn scenes_store_on_leave_and_recall_the_difference() {
    let mut h = Host::new(cfg(), 8000);
    let s = [
        note(0, 0),
        note(1000, 0), // pulse 1000
        note(1000, 1),
        note(2000, 1),
        cc(2100, 7, 0), // scene 0 pending
        cc(2150, 7, 1), // leave scene 0: stored with both playing; scene 1 pending
        cc(2200, 4, 1), // stop slot 1
        cc(3100, 7, 0), // recall scene 0: slot 1 plays again
    ];
    h.run(4000, 64, x, &s);
    assert_eq!(h.slot(1), (LoopState::Playing, 1000, false));
    let scene = |i| {
        h.io.events.iter().rev().find_map(|e| match *e {
            Event::Scene { scene, state } if scene == i => Some(state),
            _ => None,
        })
    };
    assert_eq!(scene(0), Some(SceneState::Current));
    assert_eq!(scene(1), Some(SceneState::Stored));
}

#[test]
fn tap_sets_the_pulse() {
    let mut h = Host::new(cfg(), 3000);
    h.run(2000, 64, x, &[cc(100, 8, 0), cc(600, 8, 0)]);
    assert_eq!(h.pulse(), 500);
}

#[test]
fn pool_full_closes_on_the_grid() {
    let mut c = cfg();
    c.pool_frames = 2560;
    let mut h = Host::new(c, 8000);
    h.run(6000, 64, x, &[note(0, 0), note(1000, 0), note(1000, 1)]);
    assert!(h.io.events.iter().any(|e| matches!(e, Event::PoolFull { slot: 1 })));
    assert_eq!(h.slot(1), (LoopState::Playing, 1000, false));
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]
    /// Every loop after the first is a whole number of pulses, wherever it is pressed.
    #[test]
    fn loops_are_whole_pulses(first in 200u64..3000, presses in prop::collection::vec((0u64..4000, 1u64..5000), 1..4)) {
        let mut s = vec![note(10, 0), note(10 + first, 0)];
        let mut t = 10 + first;
        for (i, (gap, len)) in presses.iter().enumerate() {
            s.push(note(t + gap, i as u8 + 1));
            s.push(note(t + gap + len, i as u8 + 1));
            t += gap + len;
        }
        let mut h = Host::new(cfg(), 0);
        h.run((t + 2 * first + 100) as usize, 256, x, &s);
        prop_assert_eq!(h.pulse(), first);
        for i in 1..=presses.len() as u16 {
            let (state, len, pending) = h.slot(i);
            // A second press before a pending record starts cancels it.
            prop_assert!(state == LoopState::Playing || (state == LoopState::Empty && len == 0), "slot {} {:?}", i, state);
            prop_assert!(!pending && len % first == 0, "slot {} len {}", i, len);
        }
    }
}
