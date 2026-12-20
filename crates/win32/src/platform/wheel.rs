//! Racing wheels, pedals and other devices whose controls gilrs does not map as a pad's. A
//! control is learned by moving it (`learned`, `learned_binding`), whichever way round it
//! works: a wheel's pedals rest at one end of their axis (often the top: +1, going to -1
//! pressed), and read as a pad's trigger a released pedal counts as fully pressed.
//!
//! - The steering (`steering`, row `options::wheel_steering`) becomes its pad's left stick x:
//!   linear, without a dead zone (`Pad::wheel`), fully out at a share of the wheel's lock
//!   (`TURN`). A wheel has no sticks else.
//! - Every other control goes to the port's own bindings (`options::Bound::Device`): the port
//!   keeps them (`to_bytes`, `from_bytes`) and gives all of them, in an order of its own, to
//!   `set_device_controls`; `Pad::device` then has each one's value.
//!
//! The wheel's forces: `wheel_force.rs`.

use super::dinput::{Pad, gamepads};
use super::setting::Choice;
use gilrs::Button;
use std::sync::Mutex;

/// One control of a device: the device (gilrs' name of it), gilrs' code (an axis, a button, a
/// trigger as an analog button), its value at rest and fully moved, gilrs' name of the code,
/// whether it is analog (an axis or a trigger: a pedal).
#[derive(Clone, PartialEq, Debug)]
pub struct DeviceControl {
    pub device: String,
    pub code: u32,
    pub rest: f32,
    pub full: f32,
    pub what: String,
    pub analog: bool,
}

impl DeviceControl {
    /// How far it is moved at `v`: 0 at rest ... 1 fully.
    fn amount(&self, v: f32) -> f32 {
        ((v - self.rest) / (self.full - self.rest)).clamp(0.0, 1.0)
    }

    /// As a binding row shows it.
    pub fn name(&self) -> String {
        format!("{} {}", self.device, self.what)
    }
}

/// Controls as one registry value (REG_BINARY), each: code, rest, full (4 bytes each), analog
/// (1), then the device's name and gilrs' name of the code (each a 2-byte length first).
pub fn to_bytes(controls: &[DeviceControl]) -> Vec<u8> {
    let mut d = Vec::new();
    for a in controls {
        d.extend(a.code.to_le_bytes());
        d.extend(a.rest.to_le_bytes());
        d.extend(a.full.to_le_bytes());
        d.push(a.analog as u8);
        for s in [&a.device, &a.what] {
            d.extend((s.len() as u16).to_le_bytes());
            d.extend(s.bytes());
        }
    }
    d
}

/// `to_bytes` read back (what cannot be read is left out).
pub fn from_bytes(mut d: &[u8]) -> Vec<DeviceControl> {
    fn take<'a>(d: &mut &'a [u8], n: usize) -> Option<&'a [u8]> {
        let (a, b) = d.split_at_checked(n)?;
        *d = b;
        Some(a)
    }
    fn word(d: &mut &[u8]) -> Option<[u8; 4]> {
        take(d, 4)?.try_into().ok()
    }
    fn text(d: &mut &[u8]) -> Option<String> {
        let n = u16::from_le_bytes(take(d, 2)?.try_into().ok()?);
        String::from_utf8(take(d, n as usize)?.to_vec()).ok()
    }
    fn one(d: &mut &[u8]) -> Option<DeviceControl> {
        Some(DeviceControl {
            code: u32::from_le_bytes(word(d)?),
            rest: f32::from_le_bytes(word(d)?),
            full: f32::from_le_bytes(word(d)?),
            analog: take(d, 1)?[0] != 0,
            device: text(d)?,
            what: text(d)?,
        })
    }
    let mut out = Vec::new();
    while let Some(a) = one(&mut d) {
        if a.full != a.rest {
            out.push(a);
        }
    }
    out
}

/// The steering's registry value (`to_bytes`).
const STEERING_VALUE: &str = "WheelSteering";
/// The wheel's steering (None at first: not read from the registry yet).
static STEERING: Mutex<Option<Option<DeviceControl>>> = Mutex::new(None);

/// How much of the wheel's lock steers fully, in percent (a G29 turns 900 degrees: 40% is 360).
pub static TURN: Choice = Choice::new("WheelTurn", &[100, 60, 50, 40, 30, 20], 40);

/// The wheel's steering.
pub fn steering() -> Option<DeviceControl> {
    if !super::has_game_dir() {
        return None;
    }
    STEERING
        .lock()
        .unwrap()
        .get_or_insert_with(|| {
            super::advapi32::value("", STEERING_VALUE).and_then(|(_, d)| from_bytes(&d).pop())
        })
        .clone()
}

/// Set the steering (None: none) and save it.
pub fn set_steering(a: Option<DeviceControl>) {
    super::advapi32::set_value("", STEERING_VALUE, 3, &to_bytes(a.as_slice()));
    *STEERING.lock().unwrap() = Some(a);
}

/// How many device controls the port's bindings can have (`Pad::device`).
pub const DEVICE_CONTROLS: usize = 16;

/// The device controls the port's bindings have, in `Pad::device`'s order.
static BOUND: Mutex<Vec<DeviceControl>> = Mutex::new(Vec::new());

/// The device controls the port's bindings have (at most `DEVICE_CONTROLS`).
pub fn set_device_controls(controls: Vec<DeviceControl>) {
    *BOUND.lock().unwrap() = controls.into_iter().take(DEVICE_CONTROLS).collect();
}

/// The device has a pedal bound (an analog device control): its triggers as gilrs maps them
/// are not read (a wheel's other pedal, the clutch, is often one of them).
pub(super) fn has_pedals(device: &str) -> bool {
    let bound = BOUND.lock().unwrap();
    bound.iter().any(|a| a.analog && a.device == device)
}

/// The device is a wheel: its steering learned, or a pedal bound. All its controls are taken
/// as device controls when bound (gilrs' mapping of a wheel is no pad's).
fn is_wheel(device: &str) -> bool {
    steering().is_some_and(|a| a.device == device) || has_pedals(device)
}

/// A pad's analog value of `code`: an axis, else a button (an analog trigger, 0...1).
fn analog(g: &gilrs::Gamepad, code: u32) -> Option<f32> {
    let s = g.state();
    let axis = s.axes().find(|(c, _)| c.into_u32() == code);
    axis.map(|(_, d)| d.value()).or_else(|| {
        let button = s.buttons().find(|(c, _)| c.into_u32() == code);
        button.map(|(_, d)| d.value())
    })
}

/// The steering's axis at `v` as the left stick's x: an axis grows to the right (HID's way),
/// whichever way it was moved when learned.
fn steered(a: &DeviceControl, v: f32, turn: u32) -> f32 {
    ((v - a.rest) / (a.full - a.rest).abs() * 100.0 / turn as f32).clamp(-1.0, 1.0)
}

/// Device `g`'s learned controls into its pad: the bound ones (`Pad::device`) and the steering.
/// With a pedal bound its triggers as gilrs maps them are not read.
pub(super) fn read_into(g: &gilrs::Gamepad, pad: &mut Pad) {
    for (k, a) in BOUND.lock().unwrap().iter().enumerate() {
        if a.device == g.name()
            && let Some(v) = analog(g, a.code)
        {
            pad.device[k] = a.amount(v);
        }
    }
    let steer = steering().filter(|a| a.device == g.name());
    let pedals = has_pedals(g.name());
    if steer.is_none() && !pedals {
        return;
    }
    if let Some(a) = steer
        && let Some(v) = analog(g, a.code)
    {
        pad.stick[0] = steered(&a, v, TURN.get());
        pad.wheel = true;
    }
    // (a wheel's pedals often come as a stick)
    pad.stick[1..].fill(0.0);
    if pedals {
        pad.without_triggers();
    }
}

// ---- learning -----------------------------------------------------------------------------------

/// What a control is, for learning.
#[derive(Clone, Copy, PartialEq)]
enum Sort {
    Axis,
    /// a trigger as an analog button
    Trigger,
    Button,
}

/// One control as seen when learning: device, code, sort, whether gilrs knows it (a pad's own),
/// gilrs' name of it, its value.
#[derive(Clone)]
struct Seen {
    device: String,
    code: u32,
    sort: Sort,
    known: bool,
    what: String,
    v: f32,
}

/// Every device's controls now.
fn controls_now() -> Vec<Seen> {
    let mut v = Vec::new();
    gamepads(|p| {
        let s = p.state();
        let triggers = [Button::RightTrigger2, Button::LeftTrigger2].map(|b| p.button_code(b));
        let seen = |c: gilrs::ev::Code, sort, value| Seen {
            device: p.name().to_string(),
            code: c.into_u32(),
            sort,
            known: p.axis_or_btn_name(c).is_some(),
            what: c.to_string(),
            v: value,
        };
        for (c, d) in s.axes() {
            v.push(seen(c, Sort::Axis, d.value()));
        }
        for (c, d) in s.buttons() {
            let sort = if triggers.contains(&Some(c)) {
                Sort::Trigger
            } else {
                Sort::Button
            };
            v.push(seen(c, sort, d.value()));
        }
    });
    v
}

/// The controls when learning began (`moved` adds and lowers), None: not learning.
static LEARN: Mutex<Option<Vec<Seen>>> = Mutex::new(None);

/// Begin learning a control (main thread).
pub fn learn_start() {
    *LEARN.lock().unwrap() = Some(controls_now());
}

/// Stop learning.
pub fn learn_stop() {
    *LEARN.lock().unwrap() = None;
}

/// The first control of `now` that `wanted` takes, moved past half its travel since `start`.
/// Its rest is where it was, fully moved the end of its range it moves to (axes -1...1,
/// triggers and buttons 0...1); a button counts when pressed.
fn moved(
    start: &mut Vec<Seen>,
    now: Vec<Seen>,
    wanted: impl Fn(&Seen) -> bool,
) -> Option<DeviceControl> {
    for c in now {
        let at = start
            .iter()
            .position(|s| s.device == c.device && s.code == c.code);
        let k = at.unwrap_or_else(|| {
            // seen for the first time: an axis at its first value, a button at rest
            let first = if c.sort == Sort::Button { 0.0 } else { c.v };
            start.push(Seen {
                v: first,
                ..c.clone()
            });
            start.len() - 1
        });
        let s = &mut start[k];
        if c.sort == Sort::Button {
            // held when learning began (the press that began it): counts when pressed again
            s.v = s.v.min(c.v);
        }
        let rest = s.v;
        let d = c.v - rest;
        let counts = match c.sort {
            Sort::Axis => d.abs() >= 0.6,
            Sort::Trigger => d.abs() >= 0.5,
            Sort::Button => d >= 0.5,
        };
        if !counts || !wanted(&c) {
            continue;
        }
        let full = match (d > 0.0, c.sort) {
            (true, _) => 1.0,
            (false, Sort::Axis) => -1.0,
            (false, _) => 0.0,
        };
        return Some(DeviceControl {
            device: c.device,
            code: c.code,
            rest,
            full,
            what: c.what,
            analog: c.sort != Sort::Button,
        });
    }
    None
}

fn learn(wanted: impl Fn(&Seen) -> bool) -> Option<DeviceControl> {
    let mut learn = LEARN.lock().unwrap();
    let a = moved(learn.as_mut()?, controls_now(), wanted)?;
    *learn = None;
    Some(a)
}

/// While learning the steering (main thread; taking a control ends the learning): an axis of any
/// device.
pub fn learned_axis() -> Option<DeviceControl> {
    learn(|c| c.sort == Sort::Axis)
}

/// While a binding waits (as `learned_axis`): a wheel's control (`is_wheel`: any of them), or one
/// gilrs does not know on any device (a wheel's clutch, a button box's buttons). A pad's own
/// controls go to the binding by our numbers instead (`options::Bound::Pad`).
pub fn learned_binding() -> Option<DeviceControl> {
    learn(|c| !c.known || is_wheel(&c.device))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pedal() -> DeviceControl {
        DeviceControl {
            device: "Logitech G29".into(),
            code: 0x1_0003,
            rest: 1.0,
            full: -1.0,
            what: "Axis(3)".into(),
            analog: true,
        }
    }

    fn seen(code: u32, sort: Sort, v: f32) -> Seen {
        Seen {
            device: "Logitech G29".into(),
            code,
            sort,
            known: false,
            what: String::new(),
            v,
        }
    }

    /// A pedal resting at the top of its axis (+1, pressed -1).
    #[test]
    fn pedal_any_way_round() {
        let a = pedal();
        assert_eq!([1.0, 0.0, -1.0].map(|v| a.amount(v)), [0.0, 0.5, 1.0]);
    }

    #[test]
    fn steering_right_whichever_way_learned() {
        for full in [1.0, -1.0] {
            let a = DeviceControl {
                rest: 0.0,
                full,
                ..pedal()
            };
            assert!((steered(&a, 0.2, 40) - 0.5).abs() < 1e-5);
            assert!((steered(&a, 0.2, 100) - 0.2).abs() < 1e-5);
            assert_eq!(steered(&a, -0.9, 40), -1.0);
        }
    }

    /// Controls saved as one value and read back; what is cut off is left out.
    #[test]
    fn controls_saved() {
        let button = DeviceControl {
            code: 0x2_0017,
            rest: 0.0,
            full: 1.0,
            what: "Button(23)".into(),
            analog: false,
            ..pedal()
        };
        let both = vec![pedal(), button];
        let d = to_bytes(&both);
        assert_eq!(from_bytes(&d), both);
        assert_eq!(from_bytes(&d[..d.len() - 1]), vec![pedal()]);
        assert!(from_bytes(&[]).is_empty());
    }

    #[test]
    fn learned_by_moving() {
        let any = |_: &Seen| true;
        // the button that began it is held; a pedal rests at +1
        let mut start = vec![seen(1, Sort::Button, 1.0), seen(2, Sort::Axis, 1.0)];
        let now = |b, p| vec![seen(1, Sort::Button, b), seen(2, Sort::Axis, p)];
        assert_eq!(moved(&mut start, now(1.0, 0.7), any), None);
        assert_eq!(moved(&mut start, now(0.0, 0.7), any), None);
        let a = moved(&mut start, now(0.0, 0.3), any).unwrap();
        assert_eq!((a.code, a.rest, a.full, a.analog), (2, 1.0, -1.0, true));
        let b = moved(&mut start, now(1.0, 1.0), any).unwrap();
        assert_eq!((b.code, b.rest, b.full, b.analog), (1, 0.0, 1.0, false));
        // a control first seen now: an axis where it is, a button at rest
        let late = vec![seen(3, Sort::Axis, -1.0), seen(4, Sort::Button, 1.0)];
        assert_eq!(moved(&mut start, late, any).unwrap().code, 4);
        // what is not wanted is passed over
        let axis = |c: &Seen| c.sort == Sort::Axis;
        assert_eq!(moved(&mut start, now(1.0, 1.0), axis), None);
    }
}
