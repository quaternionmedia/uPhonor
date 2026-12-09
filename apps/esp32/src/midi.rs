//! MIDI transports on the first core: DIN on a UART, USB-MIDI on the native USB port and BLE
//! MIDI. Input goes to the engine as it arrives (frame 0 of the next block); engine output is
//! fanned out to every transport by `MIDI_OUT`.
use crate::{BLE_PORT, CMD, DIN_PORT, MIDI_IN, MIDI_OUT};
use embassy_futures::join::join;
use embassy_futures::select::select;
use embassy_usb::class::midi::MidiClass;
use esp_hal::peripherals::{BT, GPIO17, GPIO18, GPIO19, GPIO20, UART1, USB_FS};
use esp_hal::uart::{self, Uart};
use esp_hal::usb::otg::Usb;
use esp_hal::usb::otg::embassy_usb_device::{self as otg, Driver};
use esp_radio::ble::controller::BleConnector;
use trouble_host::prelude::*;
use uphonor_control::wire;
use uphonor_core::{Action, Command, MidiEvent, Port};

/// One engine MIDI message: short, or a controller sysex (Launchpad LEDs are ≤ 9 bytes).
#[derive(Clone, Copy)]
pub struct Msg {
    pub port: Port,
    len: u8,
    data: [u8; 16],
}

impl Msg {
    pub fn new(port: Port, b: &[u8]) -> Option<Self> {
        let mut data = [0; 16];
        data.get_mut(..b.len())?.copy_from_slice(b);
        Some(Msg { port, len: b.len() as u8, data })
    }
    fn bytes(&self) -> &[u8] {
        &self.data[..self.len as usize]
    }
}

fn input(port: Port, b: &[u8]) {
    if let Some(e) = MidiEvent::new(0, port, b) {
        // Full only if the engine is stalled; drop rather than block a transport.
        let _ = MIDI_IN.try_send(e);
    }
}

/// A controller just connected: have the engine resend every LED.
fn refresh() {
    let _ = CMD.try_send(Command::Act(Action::Refresh));
}

#[embassy_executor::task]
pub async fn din(uart: UART1<'static>, rx: GPIO18<'static>, tx: GPIO17<'static>) {
    let cfg = uart::Config::default().with_baudrate(31_250);
    let (mut rx, mut tx) = Uart::new(uart, cfg).expect("UART config").with_rx(rx).with_tx(tx).into_async().split();
    let mut out = MIDI_OUT.subscriber().expect("MIDI_OUT subscribers");
    let read = async {
        let mut p = wire::Parser::default();
        let mut buf = [0; 16];
        loop {
            // Errors are line noise (or an unplugged cable); the parser resyncs on the next status.
            let n = rx.read_async(&mut buf).await.unwrap_or(0);
            for &b in &buf[..n] {
                if let Some((m, len)) = p.push(b) {
                    input(DIN_PORT, &m[..len]);
                }
            }
        }
    };
    let write = async {
        loop {
            let m = out.next_message_pure().await;
            let mut b = m.bytes();
            while m.port == DIN_PORT && !b.is_empty() {
                match tx.write_async(b).await {
                    Ok(n) => b = &b[n..],
                    Err(_) => break,
                }
            }
        }
    };
    join(read, write).await;
}

/// USB-MIDI device with two cables: 0 is the control port, 1 the instrument port.
#[embassy_executor::task]
pub async fn usb(usb: USB_FS<'static>, dp: GPIO20<'static>, dm: GPIO19<'static>) {
    let mut ep_out = [0; 1024];
    let driver = Driver::new(Usb::new_fs(usb, dp, dm), &mut ep_out, otg::Config::default());
    // Espressif's vendor ID with a test product ID: get your own before shipping hardware.
    let mut cfg = embassy_usb::Config::new(0x303a, 0x4001);
    cfg.manufacturer = Some("uPhonor");
    cfg.product = Some("uPhonor");
    let (mut config_desc, mut bos_desc, mut control) = ([0; 256], [0; 256], [0; 64]);
    let mut builder = embassy_usb::Builder::new(driver, cfg, &mut config_desc, &mut bos_desc, &mut [], &mut control);
    let (mut tx, mut rx) = MidiClass::new(&mut builder, 2, 2, 64).split();
    let mut dev = builder.build();
    let mut out = MIDI_OUT.subscriber().expect("MIDI_OUT subscribers");
    let read = async {
        let mut buf = [0; 64];
        loop {
            rx.wait_connection().await;
            while let Ok(n) = rx.read_packet(&mut buf).await {
                for p in buf[..n].chunks_exact(4) {
                    let Some((cable, m)) = wire::usb_decode(p.try_into().unwrap()) else { continue };
                    input(if cable == 0 { Port::Control } else { Port::Instrument }, m);
                }
            }
        }
    };
    let write = async {
        loop {
            tx.wait_connection().await;
            refresh();
            loop {
                let m = out.next_message_pure().await;
                let (mut buf, mut n) = ([0; 64], 0);
                wire::usb_encode((m.port == Port::Instrument) as u8, m.bytes(), |p| {
                    buf[n..n + 4].copy_from_slice(&p);
                    n += 4;
                });
                if tx.write_packet(&buf[..n]).await.is_err() {
                    break;
                }
            }
        }
    };
    join(dev.run(), join(read, write)).await;
}

#[gatt_server]
struct Server {
    midi: MidiService,
}

#[gatt_service(uuid = "03b80e5a-ede8-4b33-a751-6ce34ec4c700")]
struct MidiService {
    // shortcut: a read returns this buffer rather than the empty payload the spec asks for.
    #[characteristic(uuid = "7772e5db-3868-4112-a1a9-f2669d106bf3", read, write_without_response, notify)]
    io: [u8; 20],
}

/// The BLE-MIDI service UUID, little-endian, for the advertisement.
const MIDI_UUID: [u8; 16] =
    [0x00, 0xc7, 0xc4, 0x4e, 0xe3, 0x6c, 0x51, 0xa7, 0x33, 0x4b, 0xe8, 0xed, 0x5a, 0x0e, 0xb8, 0x03];

/// A BLE-MIDI peripheral on `BLE_PORT`. Runs forever.
pub async fn ble(bt: BT<'static>) -> ! {
    let ctrl: ExternalController<_, 1> =
        ExternalController::new(BleConnector::new(bt, Default::default()).expect("BLE"));
    let mut addr = [0; 6];
    addr.copy_from_slice(esp_hal::efuse::base_mac_address().as_bytes());
    addr[5] |= 0xc0; // a static random address has its top two bits set
    let mut res: HostResources<_, DefaultPacketPool, 1, 2> = HostResources::new();
    let stack = trouble_host::new(ctrl, &mut res).set_random_address(Address::random(addr)).build();
    let mut runner = stack.runner();
    let mut peripheral = stack.peripheral();
    let gap = GapConfig::Peripheral(PeripheralConfig { name: "uPhonor", appearance: &appearance::UNKNOWN });
    let server = Server::new_with_config(gap).expect("GATT server");
    let mut out = MIDI_OUT.subscriber().expect("MIDI_OUT subscribers");
    let run = async {
        loop {
            if let Err(e) = runner.run().await {
                log::warn!("BLE host: {e:?}");
            }
        }
    };
    let serve = async {
        loop {
            let conn = match advertise(&mut peripheral, &server).await {
                Ok(c) => c,
                Err(e) => {
                    log::warn!("BLE advertising: {e:?}");
                    embassy_time::Timer::after_secs(1).await;
                    continue;
                }
            };
            refresh();
            let events = async {
                let mut p = wire::Parser::default();
                loop {
                    match conn.next().await {
                        GattConnectionEvent::Disconnected { .. } => break,
                        GattConnectionEvent::Gatt { event } => {
                            if let GattEvent::Write(w) = &event
                                && w.handle() == server.midi.io.handle
                            {
                                w.with_data(|_, d| wire::ble_decode(d, &mut p, |m| input(BLE_PORT, m)));
                            }
                            if let Ok(reply) = event.accept() {
                                reply.send().await;
                            }
                        }
                        _ => {}
                    }
                }
            };
            let notify = async {
                let mut buf = [0; 20]; // the default ATT MTU of 23, less 3
                loop {
                    let m = out.next_message_pure().await;
                    let n = wire::ble_encode(m.bytes(), &mut buf);
                    if m.port == BLE_PORT && n > 0 && server.midi.io.notify_raw(&conn, &buf[..n], false).await.is_err()
                    {
                        break;
                    }
                }
            };
            select(events, notify).await;
        }
    };
    join(run, serve).await;
    unreachable!()
}

async fn advertise<'v, 's, C: Controller>(
    peripheral: &mut Peripheral<'v, C, DefaultPacketPool>,
    server: &'s Server<'v>,
) -> Result<GattConnection<'v, 's, DefaultPacketPool>, BleHostError<C::Error>> {
    let mut adv = [0; 31];
    let len = AdStructure::encode_slice(
        &[
            AdStructure::Flags(LE_GENERAL_DISCOVERABLE | BR_EDR_NOT_SUPPORTED),
            AdStructure::IncompleteServiceUuids128(&[MIDI_UUID]),
            AdStructure::CompleteLocalName(b"uPhonor"),
        ],
        &mut adv,
    )?;
    let params = AdvertisementParameters::default();
    let kind = Advertisement::ConnectableScannableUndirected { adv_data: &adv[..len], scan_data: &[] };
    let conn = peripheral.advertise(&params, kind).await?.accept().await?.with_attribute_server(server)?;
    Ok(conn)
}
