//! `Engine::process` must never allocate, whatever the controller and instrument do.
mod common;
use assert_no_alloc::*;
use common::*;

#[global_allocator]
static A: AllocDisabler = AllocDisabler;

#[test]
fn process_does_not_allocate() {
    let mut s = vec![
        note(100, 0),
        note(1100, 0),
        note(1750, 1),
        note(3300, 1),
        cc(3700, 1, 0),
        cc(4200, 1, 0),
        cc(4000, 3, 127),
        note(4100, 2),
        inst(4150, 0x90, 60, 100),
        inst(4700, 0x91, 64, 90),
        note(5150, 2),
        cc(5200, 7, 0),
        cc(5300, 7, 1),
        cc(5400, 7, 0),
        cc(6000, 1, 2),
        inst(6050, 0x90, 67, 80),
        cc(6400, 1, 2),
        cc(7000, 2, 0),
        cc(7100, 6, 0),
        note(7200, 3),
        note(7300, 3),
    ];
    for i in 0..60 {
        s.push(inst(7400 + i * 10, 0x90, i as u8, 100)); // overflow a MIDI loop
    }
    s.sort_by_key(|e| e.0);
    let mut h = Host::new(cfg(), 10_000);
    assert_no_alloc(|| h.run(10_000, 64, x, &s));
    assert_eq!(h.out.len(), 10_000);
}
