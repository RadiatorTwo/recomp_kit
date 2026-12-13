//! PlayStation 5 DualSense (and DualSense Edge) pads on Windows, read directly over HID (issue
//! #62 of Future Cop). Windows does not offer them as a Windows.Gaming.Input gamepad, so gilrs saw them only
//! as a raw controller and needed an SDL mapping written for DirectInput (reported as not
//! recognised). Linux needs none of this: the kernel's hid-playstation driver gives gilrs a
//! normal gamepad.
//!
//! A thread looks for pads every 2 s (Sony 054c, product 0ce6 DualSense, 0df2 Edge; HID usage
//! page 1 usage 5); each pad found is read by its own thread until it goes away. Input reports
//! (as SDL's and Linux's drivers read them):
//! - USB: report 0x01, 64 bytes, data from byte 1.
//! - Bluetooth: report 0x31, data from byte 2. A pad starts with the short report 0x01 (DS4
//!   layout) and sends 0x31 once feature report 0x05 (calibration) was read, done at open.
//!
//! Full data: 0 LX, 1 LY, 2 RX, 3 RY (0...255, centre 128, y down), 4 L2, 5 R2, 6 counter,
//! 7 hat (low nibble, 0 up clockwise to 7, 8 none) | 0x10 square, 0x20 cross, 0x40 circle,
//! 0x80 triangle, 8 0x01 L1, 0x02 R1, 0x10 create, 0x20 options, 0x40 L3, 0x80 R3,
//! 9 0x01 PS, 0x02 touchpad click. Short data: 0...3 sticks, 4 and 5 as 7 and 8, 6 PS /
//! touchpad, 7 L2, 8 R2.
//!
//! Vibration (`dinput::rumble`, as SDL's and Linux's drivers send it): output report 0x02 over
//! USB (48 bytes), 0x31 over Bluetooth (78 bytes: a sequence number in the high nibble of
//! byte 1, 0x10 in byte 2, a CRC-32 of 0xa2 and bytes 0...73 at the end); both from their
//! common part on: flags 0 (0x02 haptics select, 0x01 the older compatible vibration), flags 1,
//! right (weak) motor, left (strong) motor, ..., flags 2 at +38 (0x04 the compatible vibration
//! of firmware 2.24 and later: feature report 0x20, its update version at 44; the Edge always).
//! Sent by the pad's reading thread whenever the motors change.
//!
//! Our buttons (`dinput`'s numbers): cross A, circle B, square X, triangle Y, L1/R1, create and
//! the touchpad click Back (map), L3, R3, the D-pad; L2/R2 as the triggers; options is Start.
//! `--pad-log` logs pads found and lost.

use super::log;
use std::ffi::CString;
use std::sync::Mutex;
use std::time::Duration;

pub const VENDOR: u16 = 0x054c;
pub const PRODUCTS: [u16; 2] = [0x0ce6, 0x0df2];

/// A pad's state: sticks (-1...1, y down), right and left trigger (0...1), our buttons, Start.
#[derive(Clone, Copy, Default, PartialEq, Debug)]
pub struct State {
    pub stick: [f32; 4],
    pub triggers: [f32; 2],
    pub buttons: u32,
    pub start: bool,
}

/// An open pad: its number (for ids), path, state, buttons pressed since the last `pads`.
struct Slot {
    n: usize,
    path: CString,
    name: &'static str,
    state: State,
    pressed: u32,
    /// the motors wanted: right (weak), left (strong)
    rumble: (u8, u8),
}

static SLOTS: Mutex<Vec<Slot>> = Mutex::new(Vec::new());

fn log_on() -> bool {
    recomp::config::env_on("PAD_LOG")
}

/// Start looking for pads (once).
pub fn start() {
    static STARTED: std::sync::Once = std::sync::Once::new();
    STARTED.call_once(|| {
        let _ = std::thread::Builder::new()
            .name("dualsense".into())
            .spawn(scan);
    });
}

/// Pad n's motors: right (weak, high), left (strong, deep), 0...255.
pub fn set_rumble(n: usize, right: u8, left: u8) {
    if let Some(e) = SLOTS.lock().unwrap().iter_mut().find(|e| e.n == n) {
        e.rumble = (right, left);
    }
}

/// The pads read now: number, name, state, buttons pressed since the last call (also those
/// released again).
pub fn pads() -> Vec<(usize, &'static str, State, u32)> {
    let mut s = SLOTS.lock().unwrap();
    s.iter_mut()
        .map(|e| (e.n, e.name, e.state, std::mem::take(&mut e.pressed)))
        .collect()
}

fn scan() {
    let mut api = match hidapi::HidApi::new() {
        Ok(a) => a,
        Err(e) => {
            log!("warn: no HID for DualSense pads: {e}");
            return;
        }
    };
    let mut next = 0;
    loop {
        if api.refresh_devices().is_ok() {
            let found: Vec<_> = api
                .device_list()
                .filter(|d| d.vendor_id() == VENDOR && PRODUCTS.contains(&d.product_id()))
                .filter(|d| d.usage_page() == 1 && d.usage() == 5)
                .map(|d| (d.path().to_owned(), d.product_id(), d.bus_type()))
                .collect();
            for (path, product, bus) in found {
                if SLOTS.lock().unwrap().iter().any(|e| e.path == path) {
                    continue;
                }
                let Ok(dev) = api.open_path(&path) else {
                    continue;
                };
                let name = if product == 0x0df2 {
                    "DualSense Edge"
                } else {
                    "DualSense"
                };
                let bt = matches!(bus, hidapi::BusType::Bluetooth);
                if bt {
                    // switches the pad to its full report 0x31
                    let mut f = [0u8; 41];
                    f[0] = 0x05;
                    let _ = dev.get_feature_report(&mut f);
                }
                // which compatible vibration the firmware takes
                let v2 = product == 0x0df2 || {
                    let mut f = [0u8; 64];
                    f[0] = 0x20;
                    dev.get_feature_report(&mut f)
                        .is_ok_and(|len| len >= 46 && u16::from_le_bytes([f[44], f[45]]) >= 0x0224)
                };
                if log_on() {
                    log!(
                        "pad: {name} found ({}, vibration {})",
                        if bt { "Bluetooth" } else { "USB" },
                        if v2 { 2 } else { 1 }
                    );
                }
                let n = next;
                next += 1;
                SLOTS.lock().unwrap().push(Slot {
                    n,
                    path: path.clone(),
                    name,
                    state: State::default(),
                    pressed: 0,
                    rumble: (0, 0),
                });
                let out = Output { bt, v2, seq: 0 };
                let _ = std::thread::Builder::new()
                    .name("dualsense pad".into())
                    .spawn(move || read_pad(dev, n, out));
            }
        }
        std::thread::sleep(Duration::from_secs(2));
    }
}

/// How a pad takes its output report.
struct Output {
    bt: bool,
    v2: bool,
    seq: u8,
}

impl Output {
    /// The output report setting the motors (right weak, left strong).
    fn report(&mut self, right: u8, left: u8) -> Vec<u8> {
        let (mut r, common) = if self.bt {
            let mut r = vec![0u8; 78];
            r[0] = 0x31;
            r[1] = self.seq << 4;
            self.seq = (self.seq + 1) & 0xf;
            r[2] = 0x10;
            (r, 3)
        } else {
            let mut r = vec![0u8; 48];
            r[0] = 0x02;
            (r, 1)
        };
        r[common] = 0x02 | if self.v2 { 0 } else { 0x01 };
        r[common + 2] = right;
        r[common + 3] = left;
        if self.v2 {
            r[common + 38] = 0x04;
        }
        if self.bt {
            let crc = crc32(&[&[0xa2], &r[..74]]);
            r[74..].copy_from_slice(&crc.to_le_bytes());
        }
        r
    }
}

/// CRC-32 (as zlib's) of the parts one after another.
fn crc32(parts: &[&[u8]]) -> u32 {
    let mut c = !0u32;
    for &b in parts.iter().flat_map(|p| p.iter()) {
        c ^= b as u32;
        for _ in 0..8 {
            c = if c & 1 != 0 {
                c >> 1 ^ 0xedb8_8320
            } else {
                c >> 1
            };
        }
    }
    !c
}

fn read_pad(dev: hidapi::HidDevice, n: usize, mut out: Output) {
    let mut buf = [0u8; 128];
    let mut sent = (0u8, 0u8);
    loop {
        // the motors as wanted now (the pad sends a report every few ms, so this is soon)
        let wanted = SLOTS
            .lock()
            .unwrap()
            .iter()
            .find(|e| e.n == n)
            .map_or(sent, |e| e.rumble);
        if wanted != sent {
            if dev.write(&out.report(wanted.0, wanted.1)).is_ok() {
                sent = wanted;
            }
            if log_on() {
                log!("pad: DualSense motors {} {}", wanted.0, wanted.1);
            }
        }
        match dev.read_timeout(&mut buf, 16) {
            Ok(0) => {}
            Ok(len) => {
                if let Some(s) = parse(&buf[..len]) {
                    let mut slots = SLOTS.lock().unwrap();
                    if let Some(e) = slots.iter_mut().find(|e| e.n == n) {
                        e.state = s;
                        e.pressed |= s.buttons;
                    }
                }
            }
            Err(e) => {
                let mut slots = SLOTS.lock().unwrap();
                if log_on() {
                    log!("pad: DualSense lost ({e})");
                }
                slots.retain(|e| e.n != n);
                return;
            }
        }
    }
}

/// An input report (report id first) as our state; None for other reports.
pub fn parse(r: &[u8]) -> Option<State> {
    let (d, full) = match r.first()? {
        0x01 if r.len() < 64 => (&r[1..], false),
        0x01 => (&r[1..], true),
        0x31 => (r.get(2..)?, true),
        _ => return None,
    };
    if d.len() < if full { 10 } else { 9 } {
        return None;
    }
    let (b0, b1, b2, l2, r2) = if full {
        (d[7], d[8], d[9], d[4], d[5])
    } else {
        (d[4], d[5], d[6], d[7], d[8])
    };
    let axis = |v: u8| ((v as f32 - 128.0) / 127.0).clamp(-1.0, 1.0);
    let mut buttons = 0u32;
    let mut set = |on: bool, n: u32| buttons |= (on as u32) << n;
    // triggers at 30% of their travel, as gilrs' pads (they rest at 0)
    let triggers = [r2 as f32 / 255.0, l2 as f32 / 255.0];
    set(triggers[0] > 0.3, 0);
    set(triggers[1] > 0.3, 1);
    set(b0 & 0x40 != 0, 2); // circle: B
    set(b0 & 0x20 != 0, 3); // cross: A
    set(b0 & 0x10 != 0, 4); // square: X
    set(b0 & 0x80 != 0, 5); // triangle: Y
    set(b1 & 0x01 != 0, 6); // L1
    set(b1 & 0x02 != 0, 7); // R1
    set(b1 & 0x10 != 0 || b2 & 0x02 != 0, 8); // create, touchpad: Back
    set(b1 & 0x80 != 0, 9); // R3
    set(b1 & 0x40 != 0, 10); // L3
    let hat = b0 & 0x0f;
    set(matches!(hat, 7 | 0 | 1), 11);
    set(matches!(hat, 3..=5), 12);
    set(matches!(hat, 5..=7), 13);
    set(matches!(hat, 1..=3), 14);
    Some(State {
        stick: [axis(d[0]), axis(d[1]), axis(d[2]), axis(d[3])],
        triggers,
        buttons,
        start: b1 & 0x20 != 0,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn usb(data: &[(usize, u8)]) -> Vec<u8> {
        let mut r = vec![0u8; 64];
        r[0] = 0x01;
        r[1..5].fill(128);
        r[8] = 8; // hat centred
        for &(i, v) in data {
            r[1 + i] = v;
        }
        r
    }

    #[test]
    fn crc() {
        assert_eq!(crc32(&[b"1234", b"56789"]), 0xcbf4_3926);
    }

    #[test]
    fn output_reports() {
        let r = Output {
            bt: false,
            v2: true,
            seq: 0,
        }
        .report(255, 194);
        assert_eq!(
            (r.len(), r[0], r[1], r[3], r[4], r[39]),
            (48, 0x02, 0x02, 255, 194, 0x04)
        );
        let mut o = Output {
            bt: true,
            v2: false,
            seq: 0,
        };
        let r = o.report(0, 80);
        assert_eq!(
            (r.len(), r[0], r[1], r[2], r[3], r[5], r[6], r[41]),
            (78, 0x31, 0, 0x10, 0x03, 0, 80, 0)
        );
        assert_eq!(
            u32::from_le_bytes(r[74..].try_into().unwrap()),
            crc32(&[&[0xa2], &r[..74]])
        );
        assert_eq!(o.report(0, 0)[1], 0x10);
    }

    #[test]
    fn centred() {
        let s = parse(&usb(&[])).unwrap();
        assert_eq!(s, State::default());
    }

    #[test]
    fn usb_buttons_and_sticks() {
        let s = parse(&usb(&[
            (0, 255),
            (1, 0),
            (7, 0x20 | 2),
            (8, 0x20 | 0x01),
            (5, 200),
        ]))
        .unwrap();
        assert_eq!(s.stick[0], 1.0);
        assert!(s.stick[1] < -0.99); // up
        assert!(s.start);
        assert_eq!(s.buttons, 1 << 0 | 1 << 3 | 1 << 6 | 1 << 14);
    }

    #[test]
    fn bluetooth_full_and_short() {
        let mut r = vec![0u8; 78];
        r[0] = 0x31;
        r[2..6].fill(128);
        r[2 + 7] = 0x40 | 4; // circle, down
        r[2 + 9] = 0x02; // touchpad
        assert_eq!(parse(&r).unwrap().buttons, 1 << 2 | 1 << 12 | 1 << 8);
        let mut s = vec![0u8; 10];
        s[0] = 0x01;
        s[1..5].fill(128);
        s[5] = 0x80 | 6; // triangle, left
        s[6] = 0x02; // R1
        s[9] = 255; // R2
        assert_eq!(
            parse(&s).unwrap().buttons,
            1 << 5 | 1 << 13 | 1 << 7 | 1 << 0
        );
    }
}
