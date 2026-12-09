# uPhonor in Rust: Rewrite Plan

Status: accepted (2026-12-08). The open questions in section 7 are answered there; the rest of this document already reflects the answers.

## 0. What we're merging

| Source | What it gives us | What it lacks |
|---|---|---|
| **uPhonor** (this repo, C, PipeWire) | Audio record and playback in RAM, 128 loops with one per MIDI note, a pulse with sync cutoff, backfill and pending start/stop, JSON session save | MIDI loops, LED feedback, overdub, scenes. Its RT code also has problems: `usleep` in the callback, `volatile` instead of atomics, phase resets that depend on block size, and save racing with recording. Speed and pitch CCs are dead code. |
| **holophonor** (Python) | The controller layer: Launchpad X/S/MK2 grid, LED colour semantics, shift/cut/overdub modifiers, scenes, tap pulse, plugin-style hooks | Its own engine (it drives freewheeling over MIDI), persistence, any feedback from the engine |
| **freewheeling `pulse`** (C++) | Pulse model: loop length is always an integer number of pulses, quantized record and stop, tap pulse, MIDI clock out. RT design: preallocated block pools, disk I/O off the RT thread. | Portability. It needs SDL, ALSA and JACK, plus an XML binding language we won't port. |

**Goal:** one deterministic Rust engine (`no_std` + `alloc`) that covers uPhonor's audio looping, holophonor's controller UX, and freewheeling's pulse model, plus MIDI loops. It is driven by thin per-platform hosts: Linux (JACK/PipeWire/ALSA), ESP32-S3 and the browser (WASM).

## 1. Architecture

```text
            ┌───────────────── uphonor-core (no_std + alloc) ─────────────────┐
 MIDI in ─▶ │ control map ─▶ Action ─▶ Scheduler (quantize to pulse) ─▶   │ ─▶ audio out
 audio in ▶ │ Clock/Pulse · LoopBank (audio + MIDI) · BlockPool · Scenes   │ ─▶ MIDI out (loops, LEDs, clock)
 commands ▶ │ process(&mut Block) — no alloc, no locks, no syscalls        │ ─▶ events (state, export chunks)
            └──────────────────────────────────────────────────────────────┘
               ▲ host: linux (jack | pipewire | alsa) · esp32 (i2s+uart/usb) · web (AudioWorklet)
```

### Workspace layout
```text
Cargo.toml                 # workspace
crates/uphonor-core/          # engine, pool, pulse, loops, scheduler, scenes, session model, WAV/SMF codecs
crates/uphonor-control/       # MIDI ⇄ Action maps: Generic (uPhonor note-per-loop + CCs), LaunchpadX/MK2/S
apps/linux/                # `uphonor` binary; cargo features jack/pipewire/alsa
apps/esp32/                # firmware; own rust-toolchain + .cargo/config (not in default-members)
apps/web/                  # wasm cdylib + worklet + Vite UI (reuses app/)
legacy/                    # current C code, deleted once Linux parity is reached (M2)
```

### Core API (sketch)
```rust
pub struct MidiEvent { pub frame: u32, pub port: Port, pub len: u8, pub data: [u8; 3] }
pub enum Port { Control, Instrument }          // separate ports where available, else split by channel

pub struct Block<'a> {
    pub input: &'a [f32], pub output: &'a mut [f32],  // interleaved, `channels` wide
    pub midi_in: &'a [MidiEvent],                     // sorted by frame
    pub midi_out: &'a mut dyn MidiSink,               // frame-stamped
}

impl Engine {
    pub fn new(cfg: &Config, pool: BlockPool) -> Self;  // the ONLY allocation point
    pub fn command(&mut self, c: Command);              // from the non-RT side, drained before each block
    pub fn process(&mut self, b: &mut Block, ev: &mut impl FnMut(Event));
}
```
Hosts own the queues. Use `rtrb` SPSC on std and `heapless::spsc` or an embassy `Channel` on ESP32. Core never touches threads, time or files.

### Key design decisions
1. **One global sample clock.** `now: u64` frames, counted by the engine. The pulse is `{origin, len}`, and each loop stores `{anchor, len}`. A loop's position is always `(now - anchor) % len`. Because no loop's playhead is ever "reset", the virtual pulse with nothing playing, phase drift, and reset-all-loops all go away (uPhonor bugs 3–5).
2. **Sample-accurate scheduler.** Quantized actions get a target frame. `process` splits the block at each target, so **the output is identical for any block size**. This is the main invariant we test.
3. **Block pool, not per-loop max buffers.** One preallocated pool of fixed blocks (for example 4096 frames each) with a free list, and each loop holds block indices. Loops can be any length up to the pool size, and erasing frees memory in O(1). uPhonor reserved 60 s × 128 ≈ 1.5 GB of virtual memory. The pool is sized per target, and the storage sample type is `f32` (desktop and web) or `i16` (ESP32, cargo feature).
4. **Pulse sources:** the first recorded loop (uPhonor and FW behaviour), tap tempo (holophonor), or a set BPM. MIDI clock *out* is derived from the pulse. MIDI clock *in* comes later.
5. **Cutoff and backfill are kept** (uPhonor's best feature). An input history ring of at most one pulse means a press shortly after the boundary still records from the boundary. MIDI input gets the same history.
6. **Loop state machine** (union of uPhonor and holophonor): `Empty → Recording → Playing ⇄ Stopped`, `Playing ⇄ Overdubbing`, `* → Empty` (erase). Each loop also carries `kind: Audio|Midi`, `volume` (from velocity), `muted`, and pending actions as scheduler entries rather than flags.
7. **MIDI loops.** Each loop is a fixed-capacity list of events at frame offsets within the loop. Input comes from the Instrument port, and output goes to the Instrument out at sample offsets. A held-note tracker sends note-offs on stop and erase, and closes notes still held when recording ends. Length follows the same pulse quantization as audio.
8. **Saving never shares memory with RT.** On export, the RT side copies up to N blocks per cycle into an SPSC ring, and the host writes the files. Import works the same way in reverse, and a loop only becomes playable at the next boundary. This fixes uPhonor bugs 7 and 8.
9. **Latency compensation.** Recordings shift by input+output latency, taken from JACK/PW port latency, cpal timestamps, or a manual calibration value on web and ESP32.
10. **Output safety.** A soft limiter on the master bus, since uPhonor could sum 128 loops × 2.0 gain.

### Session format (save/recall)
```text
<name>/session.json    {version, sample_rate, channels, pulse:{len, bpm?}, settings, loops:[{slot, kind, len,
                         phase_in_pulse, volume, muted, playing, file}], scenes:[[slot states]]}
<name>/loops/NN.wav    # tiny WAV writer/reader in core (no_std), f32 or i16
<name>/loops/NN.mid    # SMF via `midly` (no_std)
```
- A `Storage` trait handles read and write by path: `std::fs` on Linux, `embedded-sdmmc` FAT on the SD card on ESP32, and OPFS on web (with zip download/upload).
- Recall restores each loop's phase relative to the pulse and starts it at the next boundary.
- **Scenes** are snapshots of per-slot `{playing, volume, muted}`. Recall applies only the diff, quantized. This is holophonor's behaviour without its scene-0 bug.

### Controllers (`uphonor-control`)
- **Generic:** the uPhonor map. A note selects a loop, and NORMAL/TRIGGER modes are kept. CC7 = volume, CC77 = mode, CC78 = sync, CC79/80 = cutoffs, CC81 = save. Velocity 0 is treated as note-off, which fixes uPhonor bug 11.
- **Launchpad X/MK2/S:** holophonor's grid (32 loops plus 8 scenes), shift/cut/overdub modifiers, tap pulse, and stop-all, with LED feedback driven by `Event`s. On X and MK2 the Programmer-mode sysex is sent on init and exit. Bytes must be verified on hardware.
- A mapping is a pure function: `fn on_midi(&mut self, MidiEvent) -> Option<Action>` plus `fn on_event(&mut self, Event, &mut dyn MidiSink)`. No binding language.

## 2. Targets

### Linux binary: `uphonor --backend {jack|pipewire|alsa}` (auto-detects in that order)
| Backend | Crates | Notes |
|---|---|---|
| **JACK** (first) | `jack` | Audio and MIDI ports in one callback, so timing is sample-accurate. It also runs on PipeWire via `pipewire-jack`, so this one backend covers both servers on day one. |
| **PipeWire** | `pipewire` 0.10 (`pipewire-sys` for `pw_filter` if the safe API lacks it) | Port of the current `main.c` filter: audio in/out and MIDI in/out ports, RT_PROCESS. |
| **ALSA** | `cpal` 0.18 (alsa host) + `midir` 0.11 (ALSA seq) | cpal has no duplex, so the input and output streams are joined by an `rtrb` ring. MIDI timestamps map to frames, with more jitter. Documented as the fallback. |

- The other pieces are `clap` for the CLI, `std::thread` for the non-RT worker (session I/O, logging), and sessions on disk.
- cpal 0.18 also has native PipeWire and JACK hosts. We're not using them as primary backends because cpal has no MIDI and no duplex.

### ESP32 (target: **ESP32-S3 with 8 MB PSRAM**, e.g. N16R8)
- `esp-hal` 1.x (`psram` feature) + Embassy. The audio task runs I2S DMA RX and TX in circular mode, with 64–128 frame blocks, then calls `Engine::process`.
- The codec is an I2S part (e.g. WM8960, ES8388, or PCM1808 + PCM5102). MIDI is **all three** of: DIN over UART at 31250 baud, USB-MIDI device via `embassy-usb` on the S3's OTG, and BLE-MIDI (GATT service `03B80E5A-…`) via `esp-radio` + `trouble-host`. BLE is the last to land.
- `BlockPool` lives in PSRAM with `i16` storage. That is about 87 s of total mono loop time at 48 kHz, or about 130 s at 32 kHz. Engine state lives in internal SRAM.
- Sessions are saved to microSD over SPI with `embedded-sdmmc`. **The SD card is optional**: the firmware detects it at boot, and without one the looper works and save/recall is disabled.
- The Xtensa toolchain is installed with `espup`. The S3 has a single-precision FPU, so `f32` DSP is fine. The C6/C3 have no FPU, and the P4 HAL is still immature.

### Web: WASM in an AudioWorklet
- `uphonor-core` is compiled as a **plain `cdylib` with C-ABI exports** (`init`, `process(in_ptr, out_ptr, n)`, `push_midi`, `command`). No wasm-bindgen is used inside the worklet, so it builds on stable Rust and needs no SharedArrayBuffer or COOP/COEP headers. The rejected alternative is cpal's `audioworklet` host, which needs nightly, `-Zbuild-std` and atomics.
- WebMIDI runs on the main thread and posts to the worklet over its `MessagePort`, with timestamps mapped to `currentFrame`. A SAB ring is the upgrade path if jitter matters. LED output goes back through the same path.
- Audio input uses `getUserMedia` with `echoCancellation`, `noiseSuppression` and `autoGainControl` set to **false**. Latency is calibrated manually.
- The UI reuses the `app/` Vite + Mithril scaffold: a loop grid mirroring Launchpad colours, plus pulse and session controls. Sessions are stored in OPFS, with zip export and import.

## 3. Milestones (each ends shippable and tested)

| # | Deliverable | Done when |
|---|---|---|
| **M0** | Workspace, CI (fmt, clippy, test), C code moved to `legacy/` | CI also builds `uphonor-core` for `thumbv7em-none-eabihf` and `wasm32-unknown-unknown`, so no_std stays honest with no Xtensa toolchain in CI |
| **M1** | Core audio looper: pool, clock/pulse, record/play/stop/erase/overdub, scheduler, cutoff and backfill, limiter | Offline tests pass: block-size independence (1, 64, 1024 give identical output), loop len = k·pulse, pending actions fire at exact frames, `assert_no_alloc` in `process` |
| **M2** | Linux JACK host + Generic map | Parity with C uPhonor checked by hand on hardware. `legacy/` and meson deleted. New release workflow builds the binary. |
| **M3** | MIDI loops | Tests: no hanging notes on stop, erase or wrap; MIDI and audio loops stay phase-locked |
| **M4** | Sessions + scenes | Save → load round-trip is bit-exact (audio, MIDI and phase). Save during playback causes no xruns. |
| **M5** | Launchpad X/MK2/S + LED feedback; MIDI clock out | holophonor workflow works on hardware |
| **M6** | PipeWire-native + ALSA backends | All three backends selectable from one binary |
| **M7** | Web build | Record and loop in Chrome and Firefox with WebMIDI Launchpad, save to OPFS |
| **M8** | ESP32-S3 firmware | Record, loop and pulse over DIN, USB and BLE MIDI; save to SD when a card is present; no I2S underruns at 64-frame blocks |
| **M9** | Legacy "drive external freewheeling" mode (**lowest priority**) | The Launchpad maps can send holophonor's freewheeling MIDI instead of driving the internal engine |

M7 and M8 can run in parallel after M4, because the core API is frozen by then.

### Status (2026-12-08)
All milestones are implemented. What is still unverified:
- **M2/M5:** no Launchpad was attached. The Launchpad maps are unit-tested only; their Programmer-mode sysex and LED colours still need a hardware check.
- **M7:** tested in headless Chrome and Firefox with fake audio and mouse input, not with a WebMIDI Launchpad. The zip export/import of OPFS sessions was skipped.
- **M8:** the firmware builds, but it has not been flashed yet. I2S timing, PSRAM bandwidth, USB, BLE and SD all need a board. The Xtensa toolchain (esp 1.97) crashes on LTO builds (esp-rs/rust#277), so the release profile turns LTO off. Remove that once the bug is fixed.
- **M9:** the MIDI was checked with `aseqdump` against holophonor's `freewheeling.py`, but not against a running freewheeling.

## 4. Testing strategy
- **Core:** pure and deterministic. A test harness feeds scripted `(frame, action)` lists and synthetic audio and MIDI, then asserts on the output buffers. Property tests (`proptest`) cover block-size independence and scheduler ordering.
- **RT safety:** `assert_no_alloc` wraps `process` in std tests, and clippy lints deny `std::` in core.
- **Hosts:** keep them thin, smoke-tested manually on hardware. There is a checklist per backend and board.

## 5. Explicitly out of scope for v1
- Speed, pitch and rubberband. They were already dead code in uPhonor. **They are deferred to v2, not dropped: v2 must ship them.** v1 keeps the door open (see section 8).
- Multiple simultaneous pulses (FW has these), MIDI clock *in*, and quantizing individual MIDI notes.
- freewheeling's XML binding language, the Qsynth and Bitwig plugins, holophonor's drum-pad passthrough, and network or multi-machine control.
- Importing uPhonor JSON sessions. This is a small converter if you want it.

## 6. Risks
- **PipeWire Rust bindings:** `pw_filter` may need unsafe `-sys` code. Mitigation: JACK covers PipeWire users until M6.
- **ESP32 PSRAM:** bandwidth and capacity cap loop time and loop count. Measure in M8 and choose 32 kHz if needed.
- **Web latency:** input latency can't be queried, so calibration UX is needed. `postMessage` MIDI jitter is about 3–10 ms.
- **ALSA via cpal:** separate input and output streams can drift. Documented as the fallback backend.

## 7. Decisions (answers to the open questions)
1. **Name: `uphonor`**, the "micro-phonor" implementation of the Holophonor. Crates are `uphonor-core` and `uphonor-control`, and the binary is `uphonor`.
2. **Channels are configurable** (`Config::channels`, default 1). Pool memory scales with it.
3. **Slots are configurable, default 64.** The Generic map addresses slot = note (notes at or above the slot count are ignored), and the Launchpad maps use slots 0–31 plus 8 scenes.
4. **ESP32-S3** (N16R8-class, 8 MB PSRAM) with an **optional SD card**. MIDI over **DIN + USB + BLE**.
5. **freewheeling is fully replaced** by this engine. A legacy "drive external freewheeling" mode is kept as **M9, the lowest priority**.
6. **Speed and pitch move to v2**, and v2 must have them (see section 8).

## 8. Notes for v2: speed and pitch (required)
v1 does not implement them, but must not make them hard to add:
- **Read loops through one function.** All playback goes through the loop read path in `uphonor-core` (one call per contiguous run). Variable speed replaces it with a fractional playhead (`f64` or 32.32 fixed point) plus an interpolating reader. Nothing else reads loop memory directly.
- **Keep position derived from the clock.** With speed `s`, a loop's position becomes `anchor_pos + (now - anchor) * s`. The scheduler and the pulse stay in output frames, so quantization still works.
- **Pitch without speed** needs time-stretching (rubberband-style). On std targets, use `rubato` for resampling plus a phase vocoder or `signalsmith-stretch` bindings. On ESP32, consider simple granular pitch shifting, or leave it out. This must stay behind a cargo feature so `no_std` builds remain lean.
- **Controls to restore:** uPhonor's CC74 (speed 0.25–4.0, 64 = 1.0), CC75 (pitch ±12 semitones) and CC76 ("record-player", where speed and pitch are coupled). The Generic map already reserves these CC numbers and ignores them.
- **Sessions:** add `speed` and `pitch` to each loop in `session.json`. A missing field means 1.0 and 0.
