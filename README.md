# uPhonor
A Micro-Holophonor implementation: a pulse-synced audio and MIDI looper written in Rust. The
same engine runs on Linux, in the browser and on an ESP32-S3.

#### Pronunciation
"micro-phone-or"

## Layout
| Path | What |
|---|---|
| `crates/uphonor-core` | The engine (`no_std`): loops, pulse, scenes, MIDI loops, sessions |
| `crates/uphonor-control` | Controller maps (Generic, Launchpad X/MK2/S), the freewheeling mode, MIDI wire formats |
| `apps/linux` | The `uphonor` binary: JACK, native PipeWire or ALSA |
| `apps/web` | The browser build: WASM in an AudioWorklet, WebMIDI, sessions in OPFS |
| `apps/esp32` | ESP32-S3 firmware: I2S codec, DIN + USB + BLE MIDI, sessions on SD |

The design and its decisions are in [RUST_REWRITE_PLAN.md](RUST_REWRITE_PLAN.md).

## Linux
Download the latest release from the [Releases page](https://github.com/quaternionmedia/uPhonor/releases),
put it in your `PATH`, then:
```sh
uphonor --controller launchpad-x --channels 2
```
uPhonor tries JACK, then PipeWire, then ALSA (`--backend` picks one). It has audio ports plus
`control_in`/`control_out` (controller and LEDs) and `instrument_in`/`instrument_out` (MIDI
loops and clock). `uphonor --help` lists every option.

**Controllers.** `generic` is uPhonor's original map: note `n` toggles loop `n` (velocity sets
its volume), CC 7 is master volume, CC 77 trigger mode, CC 78 sync, CC 79/80 the play and record
cutoffs, CC 81 saves. The Launchpad maps use holophonor's layout: 32 loops on the top four rows,
8 scenes on the right column, and on the top row stop all, tap (shift: clear the pulse), cut,
overdub and shift (shift + pad erases).

**Sessions** are directories with a `session.json` and one WAV or MIDI file per loop. Save from
the controller; `--session DIR` sets where, `--load` loads it at startup.

**freewheeling (legacy).** `--freewheeling` drives an external
[freewheeling](https://freewheeling.sourceforge.net/) with holophonor's MIDI on `instrument_out`,
while uPhonor's own loops run silent so the controller LEDs still follow the loop states.

## Web
```sh
cd apps/web && npm ci && npm run dev
```
Open http://localhost:1234, press Start, and optionally enable MIDI. Needs the
`wasm32-unknown-unknown` Rust target. Sessions are kept in the browser (OPFS).

## ESP32-S3
For an ESP32-S3 with 8 MB of octal PSRAM (e.g. N16R8). Pins are set in
[apps/esp32/src/main.rs](apps/esp32/src/main.rs):

| Part | Pins |
|---|---|
| I2S codec with MCLK (e.g. PCM1808 + PCM5102A) | MCLK 4, BCLK 5, WS 6, DOUT 7, DIN 15 |
| DIN MIDI (UART1, through an optocoupler) | RX 18, TX 17 |
| SD card (SPI2, optional) | SCK 12, MOSI 11, MISO 13, CS 10 |
| USB-MIDI | the S3's native USB port (D+ 20, D− 19) |
| Logs | UART0 |

BLE-MIDI advertises as `uPhonor`. USB cable 0 is the controller port and cable 1 the instrument
port; DIN carries the instrument port and BLE the controller port. Without an SD card the looper
works but cannot save; with one, the last session loads at boot.
```sh
cargo install espup espflash
espup install --targets esp32s3 && . ~/export-esp.sh
cd apps/esp32 && cargo run --release
```

## Development
```sh
sudo apt-get install -y libjack-jackd2-dev libpipewire-0.3-dev libasound2-dev libclang-dev
cargo test --workspace
cargo clippy --workspace --all-targets
```
CI also builds the core for `thumbv7em-none-eabihf` and `wasm32-unknown-unknown` so it stays
`no_std`. The ESP32 firmware is outside the workspace (it needs the Xtensa toolchain) and is not
built in CI.
