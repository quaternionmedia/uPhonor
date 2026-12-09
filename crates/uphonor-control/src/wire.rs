//! MIDI framing for hosts whose transports carry raw bytes: a DIN/UART byte stream, USB-MIDI
//! 1.0 event packets and BLE-MIDI packets. Short messages come in (sysex is dropped, as
//! `MidiEvent` does); anything goes out.

/// Running-status parser for a MIDI byte stream. Sysex is skipped.
#[derive(Default)]
pub struct Parser {
    /// Running status, 0 for none (or inside sysex).
    status: u8,
    data: [u8; 2],
    n: usize,
}

fn data_len(status: u8) -> usize {
    match status {
        0xC0..=0xDF | 0xF1 | 0xF3 => 1,
        0x80..=0xEF | 0xF2 => 2,
        _ => 0,
    }
}

impl Parser {
    /// Feeds one byte; returns a message and its length when one completes.
    pub fn push(&mut self, b: u8) -> Option<([u8; 3], usize)> {
        if b >= 0xF8 {
            // Real-time: may sit inside another message and leaves running status alone.
            return Some(([b, 0, 0], 1));
        }
        if b & 0x80 != 0 {
            self.n = 0;
            self.status = if b == 0xF0 || b == 0xF7 { 0 } else { b };
            if data_len(b) == 0 && b != 0xF0 && b != 0xF7 {
                self.status = 0;
                return Some(([b, 0, 0], 1));
            }
            return None;
        }
        if self.status == 0 {
            return None;
        }
        self.data[self.n] = b;
        self.n += 1;
        if self.n < data_len(self.status) {
            return None;
        }
        let m = ([self.status, self.data[0], self.data[1]], 1 + self.n);
        self.n = 0;
        if self.status >= 0xF0 {
            // System common messages cancel running status.
            self.status = 0;
        }
        Some(m)
    }
}

/// A USB-MIDI event packet → (cable, message). Sysex packets give `None`.
pub fn usb_decode(p: &[u8; 4]) -> Option<(u8, &[u8])> {
    let len = match p[0] & 0xF {
        0x5 | 0xF => 1,
        0x2 | 0xC | 0xD => 2,
        0x3 | 0x8..=0xB | 0xE => 3,
        _ => return None,
    };
    Some((p[0] >> 4, &p[1..1 + len]))
}

/// A message → USB-MIDI event packets (sysex takes several).
pub fn usb_encode(cable: u8, msg: &[u8], mut out: impl FnMut([u8; 4])) {
    let c = cable << 4;
    let Some(&s) = msg.first() else { return };
    let mut packet = |cin: u8, b: &[u8]| {
        let mut p = [c | cin, 0, 0, 0];
        p[1..1 + b.len()].copy_from_slice(b);
        out(p);
    };
    if s == 0xF0 {
        let mut chunks = msg.chunks(3).peekable();
        while let Some(b) = chunks.next() {
            // 0x4: sysex continues; 0x5..0x7: sysex ends with 1..3 bytes.
            packet(if chunks.peek().is_some() { 0x4 } else { 0x4 + b.len() as u8 }, b);
        }
        return;
    }
    let cin = match s {
        0x80..=0xEF => s >> 4,
        0xF1 | 0xF3 => 0x2,
        0xF2 => 0x3,
        0xF6 => 0x5,
        _ => 0xF,
    };
    packet(cin, &msg[..msg.len().min(3)]);
}

/// A BLE-MIDI packet → messages: skips the header and timestamp bytes and parses the rest.
pub fn ble_decode(packet: &[u8], p: &mut Parser, mut f: impl FnMut(&[u8])) {
    // A timestamp byte precedes every status byte, so a high-bit byte right after a
    // timestamp is a status and any other is a timestamp.
    let mut ts = false;
    for &b in packet.iter().skip(1) {
        if b & 0x80 != 0 && !ts {
            ts = true;
            continue;
        }
        ts = false;
        if let Some((m, n)) = p.push(b) {
            f(&m[..n]);
        }
    }
}

/// One message as a BLE-MIDI packet with timestamp 0; returns its length, or 0 if it does
/// not fit in `out`.
pub fn ble_encode(msg: &[u8], out: &mut [u8]) -> usize {
    let sysex_end = msg.len() > 1 && msg[0] == 0xF0 && msg[msg.len() - 1] == 0xF7;
    let len = 2 + msg.len() + sysex_end as usize;
    if msg.is_empty() || len > out.len() {
        return 0;
    }
    out[..2].copy_from_slice(&[0x80, 0x80]);
    if sysex_end {
        // The closing 0xF7 gets its own timestamp.
        out[2..len - 2].copy_from_slice(&msg[..msg.len() - 1]);
        out[len - 2..len].copy_from_slice(&[0x80, 0xF7]);
    } else {
        out[2..len].copy_from_slice(msg);
    }
    len
}

#[cfg(test)]
mod tests {
    extern crate alloc;
    use super::*;
    use alloc::vec::Vec;

    fn parse(bytes: &[u8]) -> Vec<Vec<u8>> {
        let mut p = Parser::default();
        bytes.iter().filter_map(|&b| p.push(b)).map(|(m, n)| m[..n].to_vec()).collect()
    }

    #[test]
    fn stream() {
        // running status, real-time inside a message, sysex skipped, program change
        let got = parse(&[0x90, 60, 100, 62, 0, 0xB0, 1, 0xF8, 2, 0xF0, 1, 2, 0xF7, 5, 0xC3, 7, 8]);
        let want: [&[u8]; 6] = [&[0x90, 60, 100], &[0x90, 62, 0], &[0xF8], &[0xB0, 1, 2], &[0xC3, 7], &[0xC3, 8]];
        assert_eq!(got, want);
        // system common clears running status; tune request is one byte
        assert_eq!(parse(&[0xF2, 1, 2, 3, 0xF6]), [&[0xF2, 1, 2][..], &[0xF6]]);
    }

    #[test]
    fn usb_round_trip() {
        let mut packets = Vec::new();
        for m in [&[0x91, 60, 100][..], &[0xC0, 5], &[0xF8], &[0xF2, 1, 2]] {
            usb_encode(1, m, |p| packets.push(p));
        }
        let back: Vec<_> = packets.iter().filter_map(usb_decode).collect();
        let want: [(u8, &[u8]); 4] = [(1, &[0x91, 60, 100]), (1, &[0xC0, 5]), (1, &[0xF8]), (1, &[0xF2, 1, 2])];
        assert_eq!(back, want);

        packets.clear();
        usb_encode(0, &[0xF0, 0, 0x20, 0x29, 2, 0xF7], |p| packets.push(p));
        assert_eq!(packets, [[0x04, 0xF0, 0, 0x20], [0x07, 0x29, 2, 0xF7]]);
        assert!(usb_decode(&packets[0]).is_none());
    }

    #[test]
    fn ble() {
        let mut p = Parser::default();
        let mut got = Vec::new();
        // header, ts, note on, running-status note, ts, clock, ts, cc
        ble_decode(&[0x80, 0x81, 0x90, 60, 100, 61, 90, 0x82, 0xF8, 0x83, 0xB0, 7, 1], &mut p, |m| {
            got.push(m.to_vec())
        });
        assert_eq!(got, [&[0x90, 60, 100][..], &[0x90, 61, 90], &[0xF8], &[0xB0, 7, 1]]);

        let mut out = [0; 16];
        let n = ble_encode(&[0xF0, 1, 0xF7], &mut out);
        assert_eq!(&out[..n], [0x80, 0x80, 0xF0, 1, 0x80, 0xF7]);
        let n = ble_encode(&[0x90, 60, 100], &mut out);
        got.clear();
        ble_decode(&out[..n], &mut p, |m| got.push(m.to_vec()));
        assert_eq!(got, [[0x90, 60, 100]]);
        assert_eq!(ble_encode(&[0x90; 20], &mut out), 0);
    }
}
