//! DirectInput 5: the game's joysticks on gamepads through gilrs, and the system keyboard and
//! mouse (many games of the time read the keyboard with GetAsyncKeyState instead; see the
//! section at the end).
//!
//! Always two pads are reported (many games look for pads only at their start and have room
//! for two): the real pads behind them are chosen at every read (`connected`), so pads plugged
//! in later work. Errors make games give a pad up, so every call answers DI_OK. Button order:
//! 0 RT, 1 LT, 2 B, 3 A, 4 X, 5 Y, 6 LB, 7 RB, 8 Back, 9 R3, 10 L3, 11...14 D-pad up, down,
//! left, right; the left stick gives lX/lY; Start is the Escape key. A game's own pad bindings
//! (Future Cop: analog movement, right-stick keys) go in its hooks, built on `current_pad`.
//!
//! On Windows DualSense and DualSense Edge pads are read over HID instead (`dualsense.rs`):
//! Windows offers them only as raw controllers, which gilrs did not recognise.
//!
//! Racing wheels and other devices' controls are learned by moving them (`wheel.rs`). The game's
//! force feedback (`force_feedback.rs`) and what the port asks for (`rumble`) go to the pads'
//! motors and to a wheel (`wheel_force.rs`).
//!
//! gilrs lives on the main thread and is polled at every `window::pump`; the game's threads
//! read the last state. `--pad-log` logs pads and the game's use of them. `pad@...`
//! items in `--input` drive a scripted pad (pad 0, before the real ones).

use super::force_feedback::{self, DIDC_FORCEFEEDBACK};
use super::setting::Setting;
use super::wheel::{self, DEVICE_CONTROLS};
use super::{Import, alloc, arg, free, guest_call, log, mem, put_cstr};
use gilrs::ev::filter::{Filter, Jitter, axis_dpad_to_button};
use gilrs::{Axis, Button, Gilrs, GilrsBuilder};
use recomp::rt::Cpu;
use std::cell::RefCell;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::{Duration, Instant};

const DI_OK: u32 = 0;
const E_NOTIMPL: u32 = 0x8000_4001;
const E_NOINTERFACE: u32 = 0x8000_4002;
const E_INVALIDARG: u32 = 0x8007_0057;
const DIERR_DEVICENOTREG: u32 = 0x8004_0154;

const DIDEVTYPE_JOYSTICK: u32 = 4;
const DIDEVTYPEJOYSTICK_GAMEPAD: u32 = 3;
const DIDC_ATTACHED: u32 = 1;
const DIPROP_RANGE: u32 = 4;
const DIPROP_DEADZONE: u32 = 5;
const DIPH_DEVICE: u32 = 0;
const DIPH_BYOFFSET: u32 = 1;

/// A GUID as its 16 bytes in memory.
pub(super) const fn guid(d1: u32, d2: u16, d3: u16, d4: [u8; 8]) -> [u8; 16] {
    let (a, b, c) = (d1.to_le_bytes(), d2.to_le_bytes(), d3.to_le_bytes());
    [
        a[0], a[1], a[2], a[3], b[0], b[1], c[0], c[1], d4[0], d4[1], d4[2], d4[3], d4[4], d4[5],
        d4[6], d4[7],
    ]
}

const DI_D4: [u8; 8] = [0xbf, 0xc7, 0x44, 0x45, 0x53, 0x54, 0x00, 0x00];
const IID_IUNKNOWN: [u8; 16] = guid(0, 0, 0, [0xc0, 0, 0, 0, 0, 0, 0, 0x46]);
const IID_IDIRECTINPUTA: [u8; 16] = guid(0x8952_1360, 0xaa8a, 0x11cf, DI_D4);
const IID_IDIRECTINPUTDEVICEA: [u8; 16] = guid(0x5944_e680, 0xc92e, 0x11cf, DI_D4);
const IID_IDIRECTINPUTDEVICE2A: [u8; 16] = guid(0x5944_e682, 0xc92e, 0x11cf, DI_D4);
/// Pad n's instance GUID has 0xfc0b0000 + n in its first dword; the product GUID is the base.
const PAD_GUID: u32 = 0xfc0b_0000;

fn pad_guid(n: u32) -> [u8; 16] {
    guid(PAD_GUID + n, 0xd5a0, 0x11cf, DI_D4)
}

fn trace() -> bool {
    static T: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *T.get_or_init(|| {
        recomp::config::env("PAD_LOG")
            .ok_or(())
            .is_ok_and(|v| v != "0")
    })
}

/// `<PREFIX>_PAD_LOG=1`: the pads and the game's use of them (and a port's force feedback) logged.
pub fn pad_log_on() -> bool {
    trace()
}

macro_rules! pad_log {
    ($($t:tt)*) => {
        if $crate::platform::dinput::pad_log_on() {
            $crate::platform::log!("pad: {}", format!($($t)*))
        }
    };
}
pub(super) use pad_log;

// ---- pad state --------------------------------------------------------------------------------

/// One pad as the game sees it: left and right sticks (-1...1, y down), our DirectInput
/// buttons (bit n = button n), Start.
#[derive(Clone, Copy, Default, PartialEq)]
pub struct Pad {
    /// as the pad gives them, without a dead zone (`out_of_dead_zone`)
    pub stick: [f32; 4],
    /// right and left trigger, 0 (at rest) ... 1 (fully pulled)
    pub triggers: [f32; 2],
    /// the left stick's x is a wheel's steering (`wheel`): linear, no dead zone wanted
    pub wheel: bool,
    /// the device controls the port bound (`wheel::set_device_controls`), each 0 (at rest) ... 1
    /// (fully moved)
    pub device: [f32; DEVICE_CONTROLS],
    buttons: u32,
    start: bool,
}

impl Pad {
    /// The left stick less the dead zone of the setting (a wheel's steering as it is).
    pub fn left_stick(&self) -> [f32; 2] {
        let s = [self.stick[0], self.stick[1]];
        if self.wheel { s } else { out_of_dead_zone(s) }
    }

    /// The triggers let go of, as buttons too.
    pub(super) fn without_triggers(&mut self) {
        self.triggers = [0.0; 2];
        self.buttons &= !3;
    }

    /// The buttons held: bit n is our button n (`CONTROLS[n]`).
    pub fn buttons(&self) -> u32 {
        self.buttons
    }

    /// Start held.
    pub fn start(&self) -> bool {
        self.start
    }
}

/// The choices for the sticks' dead zone, in percent of their travel (0 for hall-effect sticks).
pub const DEAD_ZONES: [u32; 8] = [0, 3, 5, 8, 10, 12, 16, 20];
/// what gilrs took off by itself on Windows
const DEAD_ZONE_DEFAULT: u32 = 10;
/// The setting `PadDeadZone`, `u32::MAX` until read.
static PAD_DEAD_ZONE: AtomicU32 = AtomicU32::new(u32::MAX);

/// The setting: the sticks' dead zone in percent.
pub fn pad_dead_zone() -> u32 {
    let v = PAD_DEAD_ZONE.load(Ordering::Relaxed);
    if v != u32::MAX {
        return v;
    }
    if !super::has_game_dir() {
        return DEAD_ZONE_DEFAULT;
    }
    let v = super::advapi32::value("", "PadDeadZone")
        .and_then(|(_, d)| Some(u32::from_le_bytes(d.get(..4)?.try_into().ok()?)))
        .filter(|v| DEAD_ZONES.contains(v))
        .unwrap_or(DEAD_ZONE_DEFAULT);
    PAD_DEAD_ZONE.store(v, Ordering::Relaxed);
    v
}

pub fn set_pad_dead_zone(percent: u32) {
    PAD_DEAD_ZONE.store(percent, Ordering::Relaxed);
    super::advapi32::set_value("", "PadDeadZone", 4, &percent.to_le_bytes());
}

/// A stick (x, y) less the dead zone of the setting: 0 inside it, from 0 to 1 outside.
pub fn out_of_dead_zone(stick: [f32; 2]) -> [f32; 2] {
    beyond(stick, pad_dead_zone() as f32 / 100.0)
}

/// A stick less a dead zone around its middle (0...1).
fn beyond([x, y]: [f32; 2], zone: f32) -> [f32; 2] {
    // (a pad whose sticks reach a square's corners: fully out there, the corner kept)
    let far = x.hypot(y).min(1.0);
    if far <= zone {
        return [0.0, 0.0];
    }
    let k = (far - zone) / (1.0 - zone) / far;
    [x * k, y * k]
}

/// A connected pad: its state, the buttons pressed since the game last read it (a short press
/// between two reads still counts: the Controller dialog reads every 250 ms), gilrs' id (None:
/// the scripted pad), its name, whether it is a PlayStation pad (Sony's vendor id or name).
struct Entry {
    pad: Pad,
    pressed: u32,
    id: Option<usize>,
    name: String,
    sony: bool,
}

/// The connected pads (the scripted one first).
static PADS: Mutex<Vec<Entry>> = Mutex::new(Vec::new());
/// Start's new state on the first pad, for the next pump (it becomes the Escape key).
static START: Mutex<Option<bool>> = Mutex::new(None);
/// The scripted pad, once --input has a `pad@` item.
static SCRIPTED: Mutex<Option<Pad>> = Mutex::new(None);

/// Each player's pad: None chooses by itself (player n the n-th pad, or the one the other
/// player left), `Some(id)` that pad only (none while it is not connected), `Some(DISABLED)`
/// none. Chosen in the port's menu (`options::player_pad`), for this run (pad ids are not kept
/// between runs).
pub const DISABLED: usize = usize::MAX;
static PLAYER_DEVICES: Mutex<[Option<usize>; 2]> = Mutex::new([None, None]);

/// The pads to choose from (name, id) and each player's choice.
pub fn pad_choices() -> (Vec<(String, usize)>, [Option<usize>; 2]) {
    let pads = PADS.lock().unwrap();
    let choices = pads
        .iter()
        .filter_map(|p| {
            let id = p.id?;
            let shown = if id >= HID_IDS {
                id - HID_IDS + 1
            } else {
                id + 1
            };
            Some((format!("{} ({shown})", p.name), id))
        })
        .collect();
    (choices, *PLAYER_DEVICES.lock().unwrap())
}

pub fn set_player_pad(player: usize, device: Option<usize>) {
    if let Some(d) = PLAYER_DEVICES.lock().unwrap().get_mut(player) {
        *d = device;
    }
}

/// The pad (index into `pads`) of player 0 or 1. A pad chosen for a player is never replaced by
/// another one while it is away; with `share_single` one pad alone serves both players (as
/// games share a single pad) unless the other player chose it.
fn assigned(
    pads: &[Entry],
    player: usize,
    choices: [Option<usize>; 2],
    share_single: bool,
) -> Option<usize> {
    if let Some(id) = choices[player] {
        if id == DISABLED {
            return None;
        }
        return pads.iter().position(|p| p.id == Some(id));
    }
    let other = choices[1 - player];
    if share_single && pads.len() == 1 && other.is_none() {
        return Some(0);
    }
    let reserved = other.filter(|&id| id != DISABLED);
    pads.iter()
        .enumerate()
        .filter(|(_, p)| p.id.is_none() || p.id != reserved)
        .nth(if other.is_some() { 0 } else { player })
        .map(|(k, _)| k)
}

fn sony_name(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    [
        "sony",
        "playstation",
        "dualshock",
        "dualsense",
        "ps5 controller",
        "ps4 controller",
    ]
    .iter()
    .any(|part| name.contains(part))
}

/// Steam Input shows a PlayStation pad twice: as itself and as Steam's virtual pad. With
/// `SteamInputCompatibility` on (the port's menu, `options::steam_input`; off by default, as
/// the two could also be two players' pads) the PlayStation ones are left out while another
/// pad is there.
pub static STEAM_INPUT: Setting = Setting::new("SteamInputCompatibility", "", false);

fn filter_steam_duplicates(pads: &mut Vec<Entry>, enabled: bool) {
    if enabled && pads.iter().any(|p| p.id.is_some() && !p.sony) {
        pads.retain(|p| p.id.is_none() || !p.sony);
    }
}

/// `SwapControllers` (the port's menu, `options::swap_pads`): the first two pads change places,
/// their players' bindings stay.
pub static SWAP_PADS: Setting = Setting::new("SwapControllers", "", false);

fn swap_pads<T>(pads: &mut [T], swapped: bool) {
    if swapped && pads.len() >= 2 {
        pads.swap(0, 1);
    }
}

/// Log the pads found and the ones used when they change (pad logging on).
fn trace_devices(detected: &[(Option<usize>, String, bool)], active: &[Entry]) {
    type Devices = Vec<(Option<usize>, String, bool)>;
    static LAST: Mutex<Option<(Devices, Devices)>> = Mutex::new(None);
    let active: Devices = active
        .iter()
        .map(|e| (e.id, e.name.clone(), e.sony))
        .collect();
    let current = (detected.to_vec(), active);
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    if last.as_ref() != Some(&current) {
        log!("pad: devices found {:?}; used {:?}", current.0, current.1);
        *last = Some(current);
    }
}

/// Log each pad's state as the game sees it when it changes (pad logging on; sticks in halves).
fn trace_states(pads: &[Entry]) {
    type Seen = Vec<(Option<usize>, u32, bool, [i8; 4])>;
    static SEEN: Mutex<Seen> = Mutex::new(Vec::new());
    let current: Seen = pads
        .iter()
        .map(|e| {
            (
                e.id,
                e.pad.buttons,
                e.pad.start,
                e.pad.stick.map(|v| (v * 2.0).round() as i8),
            )
        })
        .collect();
    let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
    if *seen != current {
        for e in current.iter().filter(|e| !seen.contains(e)) {
            log!(
                "pad: state {:?} buttons {:#06x} start {} sticks x2 {:?}",
                e.0,
                e.1,
                e.2,
                e.3
            );
        }
        *seen = current;
    }
}

fn scripted_pad() -> bool {
    static S: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *S.get_or_init(|| super::window::script_text().contains("pad@"))
}

thread_local! {
    /// gilrs on the main thread; None when it could not start (then no pads)
    /// (never dropped: its thread must not end at exit)
    static GILRS: RefCell<Option<Option<&'static mut Gilrs>>> = const { RefCell::new(None) };
}

const BUTTONS: [Button; 13] = [
    Button::East,
    Button::South,
    Button::West,
    Button::North,
    Button::LeftTrigger,
    Button::RightTrigger,
    Button::Select,
    Button::RightThumb,
    Button::LeftThumb,
    Button::DPadUp,
    Button::DPadDown,
    Button::DPadLeft,
    Button::DPadRight,
];
/// our button numbers for `BUTTONS`
const BUTTON_NUMBERS: [u32; 13] = [2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14];

/// Each pad's triggers' rest (pad, left): the lowest value seen, the first read at first. Some
/// pads (a "HID-konformer Gamecontroller") rest at ~0.45, which counted as pressed with a fixed
/// threshold: Future Cop's heavy weapon (LT) fired all the time.
static REST: Mutex<Vec<((usize, bool), f32)>> = Mutex::new(Vec::new());

/// A trigger at `v` is pressed: 30% of its travel beyond its rest.
fn trigger_down(pad: usize, left: bool, v: f32) -> bool {
    trigger_value(pad, left, v) > 0.3
}

/// How far a trigger at `v` is pulled, 0 at its rest ... 1.
fn trigger_value(pad: usize, left: bool, v: f32) -> f32 {
    let mut r = REST.lock().unwrap();
    let rest = match r.iter_mut().find(|e| e.0 == (pad, left)) {
        Some(e) => {
            e.1 = e.1.min(v);
            e.1
        }
        None => {
            r.push(((pad, left), v));
            v
        }
    };
    ((v - rest) / (1.0 - rest).max(0.01)).clamp(0.0, 1.0)
}

/// Our button for a gilrs event of `pad` that presses one.
fn pressed_by(pad: usize, e: &gilrs::EventType) -> Option<u32> {
    match *e {
        gilrs::EventType::ButtonChanged(Button::RightTrigger2, v, _)
            if trigger_down(pad, false, v) =>
        {
            Some(0)
        }
        gilrs::EventType::ButtonChanged(Button::LeftTrigger2, v, _)
            if trigger_down(pad, true, v) =>
        {
            Some(1)
        }
        gilrs::EventType::ButtonPressed(b, _) => BUTTONS
            .iter()
            .position(|&x| x == b)
            .map(|k| BUTTON_NUMBERS[k]),
        _ => None,
    }
}

fn read(g: &gilrs::Gamepad) -> Pad {
    let id: usize = g.id().into();
    let trigger = |b, left| {
        g.button_data(b)
            .map_or(0.0, |d| trigger_value(id, left, d.value()))
    };
    let triggers = [
        trigger(Button::RightTrigger2, false),
        trigger(Button::LeftTrigger2, true),
    ];
    let mut buttons = (triggers[0] > 0.3) as u32 | ((triggers[1] > 0.3) as u32) << 1;
    for (b, n) in BUTTONS.into_iter().zip(BUTTON_NUMBERS) {
        buttons |= (g.is_pressed(b) as u32) << n;
    }
    let mut pad = Pad {
        stick: [
            g.value(Axis::LeftStickX),
            -g.value(Axis::LeftStickY),
            g.value(Axis::RightStickX),
            -g.value(Axis::RightStickY),
        ],
        triggers,
        buttons,
        start: g.is_pressed(Button::Start),
        ..Pad::default()
    };
    wheel::read_into(g, &mut pad);
    pad
}

/// True the first time `key` is asked (what the log tells once).
fn once(key: String) -> bool {
    static SEEN: Mutex<Vec<String>> = Mutex::new(Vec::new());
    let mut seen = SEEN.lock().unwrap();
    !seen.contains(&key) && {
        seen.push(key);
        true
    }
}

/// Into the log once per pad (always: for reports of pads that do not work): its name, how
/// gilrs maps it and what its triggers are (analog buttons, which we read, or axes).
fn describe(id: usize, p: &gilrs::Gamepad) {
    let code = |c: Option<gilrs::ev::Code>| c.map_or("none".to_string(), |c| c.to_string());
    let hex = |v: Option<u16>| v.map_or("?".to_string(), |v| format!("{v:04x}"));
    log!(
        "pad {id}: {} (system: {}, vendor {} product {}, mapping {:?}): RT {}, LT {}, axes LeftZ {}, RightZ {}",
        p.name(),
        p.os_name(),
        hex(p.vendor_id()),
        hex(p.product_id()),
        p.mapping_source(),
        code(p.button_code(Button::RightTrigger2)),
        code(p.button_code(Button::LeftTrigger2)),
        code(p.axis_code(Axis::LeftZ)),
        code(p.axis_code(Axis::RightZ)),
    );
}

/// Into the log the first time a pad's trigger moves and each input gilrs does not know (a
/// trigger that is no analog button shows here).
fn log_event(id: usize, e: &gilrs::EventType) {
    use gilrs::EventType::{AxisChanged, ButtonChanged};
    match *e {
        ButtonChanged(b @ (Button::RightTrigger2 | Button::LeftTrigger2), v, _)
            if v > 0.1 && once(format!("{id} {b:?}")) =>
        {
            log!("pad {id}: {b:?} moves (analog, {v:.2})")
        }
        AxisChanged(a @ (Axis::LeftZ | Axis::RightZ), v, c) if once(format!("{id} {a:?}")) => {
            log!("pad {id}: axis {a:?} ({c}) moves ({v:.2}): not read")
        }
        AxisChanged(Axis::Unknown, v, c) if once(format!("{id} axis {c}")) => {
            log!("pad {id}: unknown axis {c} moves ({v:.2}): not read")
        }
        ButtonChanged(Button::Unknown, v, c) if once(format!("{id} button {c}")) => {
            log!("pad {id}: unknown button {c} ({v:.2}): not read")
        }
        _ => {}
    }
}

/// gilrs without its dead zone filter (10% on Windows, the driver's on Linux), which came on
/// top of the game's or the port's own: `Pad::stick` is the raw value. Its other default
/// filters run in `update`.
fn new_gilrs() -> Option<&'static mut Gilrs> {
    gilrs_core::set_trace(trace());
    let g = GilrsBuilder::new()
        .with_default_filters(false)
        .set_update_state(false)
        .build()
        .map_err(|e| log!("warn: no gamepads: {e}"))
        .ok()?;
    Some(Box::leak(Box::new(g)))
}

/// Start gilrs on the main thread before the game: pads are found some time after (Windows
/// reports them ~75 ms later), and the game looks for them once, at its start.
pub fn start() {
    #[cfg(windows)]
    super::dualsense::start();
    GILRS.with(|g| {
        g.borrow_mut().get_or_insert_with(new_gilrs);
    });
}

/// Ids of pads read over HID (`dualsense`) start here, after gilrs' ones.
const HID_IDS: usize = 1 << 16;

/// The pads read over HID (Windows: DualSense): number, name, state, buttons pressed since.
fn hid_pads() -> Vec<(usize, &'static str, Pad, u32)> {
    #[cfg(windows)]
    return super::dualsense::pads()
        .into_iter()
        .map(|(n, name, s, pressed)| {
            let pad = Pad {
                stick: s.stick,
                triggers: s.triggers,
                buttons: s.buttons,
                start: s.start,
                ..Pad::default()
            };
            (n, name, pad, pressed)
        })
        .collect();
    #[cfg(not(windows))]
    Vec::new()
}

/// gilrs' view of a pad read over HID (left out while HID reads any).
fn hid_pad(p: &gilrs::Gamepad, hid: bool) -> bool {
    #[cfg(windows)]
    return hid
        && p.vendor_id() == Some(super::dualsense::VENDOR)
        && p.product_id()
            .is_some_and(|x| super::dualsense::PRODUCTS.contains(&x));
    #[cfg(not(windows))]
    {
        let _ = (p, hid);
        false
    }
}

/// HID reads a pad (`hid_pad`), as `update` saw it last.
static HID: AtomicBool = AtomicBool::new(false);

/// Every device as gilrs sees it now (main thread), without the pads read over HID.
pub(super) fn gamepads(mut f: impl FnMut(&gilrs::Gamepad)) {
    GILRS.with(|g| {
        if let Some(Some(g)) = g.borrow().as_ref() {
            let hid = HID.load(Ordering::Relaxed);
            g.gamepads()
                .filter(|(_, p)| !hid_pad(p, hid))
                .for_each(|(_, p)| f(&p));
        }
    })
}

/// Read the pads (main thread, at every pump). Returns Start's new state when it changed on the
/// first pad (it becomes the Escape key).
pub fn poll() -> Option<bool> {
    update();
    START.lock().unwrap().take()
}

fn update() {
    let scripted = {
        let mut s = SCRIPTED.lock().unwrap();
        if scripted_pad() {
            s.get_or_insert_default();
        }
        *s
    };
    let mut pads = PADS.lock().unwrap();
    let pressed_before = |id| pads.iter().find(|e| e.id == id).map_or(0, |e| e.pressed);
    let mut now: Vec<Entry> = scripted
        .map(|pad| Entry {
            pad,
            pressed: pressed_before(None) | pad.buttons,
            id: None,
            name: "Scripted pad".to_string(),
            sony: false,
        })
        .into_iter()
        .collect();
    let hid = hid_pads();
    HID.store(!hid.is_empty(), Ordering::Relaxed);
    // the learned steering wheel, when connected: its id, vendor and product (`wheel_force`)
    let mut steering = None;
    GILRS.with(|g| {
        let mut g = g.borrow_mut();
        let Some(g) = g.get_or_insert_with(new_gilrs) else {
            return;
        };
        let mut pressed: Vec<(usize, u32)> = Vec::new();
        let jitter = Jitter::new();
        while let Some(e) = g.next_event() {
            let Some(e) = Some(e)
                .filter_ev(&axis_dpad_to_button, g)
                .filter_ev(&jitter, g)
                .filter(|e| !e.is_dropped())
            else {
                continue;
            };
            g.update(&e);
            match e.event {
                gilrs::EventType::Connected => match g.connected_gamepad(e.id) {
                    Some(p) => pad_log!("connected: {}", p.name()),
                    None => pad_log!("connected: pad {} (gone again)", usize::from(e.id)),
                },
                gilrs::EventType::Disconnected => {
                    pad_log!("disconnected: pad {}", usize::from(e.id))
                }
                ref ev => {
                    log_event(e.id.into(), ev);
                    // (a wheel's pedals are bound: its triggers are not read)
                    let no_triggers = || {
                        g.connected_gamepad(e.id)
                            .is_some_and(|p| wheel::has_pedals(p.name()))
                    };
                    if let Some(b) =
                        pressed_by(e.id.into(), ev).filter(|&b| b > 1 || !no_triggers())
                    {
                        pressed.push((e.id.into(), 1 << b));
                    }
                }
            }
        }
        now.extend(
            g.gamepads()
                .filter(|(_, p)| !hid_pad(p, !hid.is_empty()))
                .map(|(id, p)| {
                    let id: usize = id.into();
                    if once(format!("pad {id}")) {
                        describe(id, &p);
                    }
                    let pad = read(&p);
                    let new = pressed.iter().filter(|e| e.0 == id).fold(0, |a, e| a | e.1);
                    Entry {
                        pad,
                        pressed: pressed_before(Some(id)) | new | pad.buttons,
                        id: Some(id),
                        name: p.name().to_string(),
                        sony: p.vendor_id() == Some(0x054c) || sony_name(p.name()),
                    }
                }),
        );
        if let Some(a) = wheel::steering() {
            steering = g
                .gamepads()
                .find(|(_, p)| p.name() == a.device)
                .and_then(|(id, p)| Some((id.into(), p.vendor_id()?, p.product_id()?)));
        }
    });
    now.extend(hid.into_iter().map(|(n, name, pad, new)| {
        let id = Some(HID_IDS + n);
        Entry {
            pad,
            pressed: pressed_before(id) | new | pad.buttons,
            id,
            name: name.to_string(),
            sony: true,
        }
    }));
    let detected: Vec<_> = now.iter().map(|e| (e.id, e.name.clone(), e.sony)).collect();
    filter_steam_duplicates(&mut now, STEAM_INPUT.get());
    swap_pads(&mut now, SWAP_PADS.get());
    if trace() {
        trace_devices(&detected, &now);
        trace_states(&now);
    }
    if super::record::on() {
        // the first real pad, with `pads_as_one` all of them (with a press between two reads
        // held for one)
        let real = now.iter().filter(|e| e.id.is_some());
        let real: Vec<&Entry> = if as_one() {
            real.collect()
        } else {
            real.take(1).collect()
        };
        let p = together(real.iter().map(|e| &e.pad));
        let buttons = real
            .iter()
            .fold(p.buttons, |a, e| a | e.pressed & !pressed_before(e.id));
        let mut v = [0.0; CONTROLS.len()];
        for (k, x) in v.iter_mut().enumerate().take(15) {
            *x = (buttons >> k & 1) as f32;
        }
        // the triggers as far as they are pulled (a press between reads: fully)
        for k in 0..2 {
            v[k] = v[k].max(p.triggers[k]);
        }
        v[15] = p.start as u8 as f32;
        v[16..20].copy_from_slice(&[p.stick[0], -p.stick[1], p.stick[2], -p.stick[3]]);
        v[20..].copy_from_slice(&p.device);
        super::record::pad(&v);
    }
    // Start is player 1's (the pause); menus take it from the pad that works them (`menupad`)
    let (was, start) = (game_pad(&pads, 0).start, game_pad(&now, 0).start);
    *pads = now;
    send_rumble(&pads, steering);
    if was != start {
        *START.lock().unwrap() = Some(start);
    }
}

/// The pad that works the menus now (`Some(None)`: the scripted one).
static MENU_OWNER: Mutex<Option<Option<usize>>> = Mutex::new(None);
/// our buttons that take the menus: B, A and the D-pad
const MENU_BUTTONS: u32 = (1 << 2) | (1 << 3) | (0xf << 11);

/// One pad works the menus at a time: the first that presses a menu button, Start or moves its
/// left stick past 0.5 keeps them until all of that is let go (the stick back under 0.35); then
/// a released state between owners lets the menu end a click before another pad takes over.
/// `extra` are more buttons that take the menus. A wheel's steering works no menu: turned and
/// left there it would keep them.
fn menu_pad(pads: &[Entry], owner: &mut Option<Option<usize>>, extra: u32) -> Pad {
    let active = |p: &Pad, stick: f32| {
        p.start
            || p.buttons & (MENU_BUTTONS | extra) != 0
            || !p.wheel && p.stick[0].abs().max(p.stick[1].abs()) >= stick
    };
    let taken = |p: &Pad| Pad {
        stick: if p.wheel { [0.0; 4] } else { p.stick },
        ..*p
    };
    if let Some(id) = *owner {
        if let Some(e) = pads.iter().find(|e| e.id == id)
            && active(&e.pad, 0.35)
        {
            return taken(&e.pad);
        }
        *owner = None;
        return Pad::default();
    }
    if let Some(e) = pads.iter().find(|e| active(&e.pad, 0.5)) {
        *owner = Some(e.id);
        return taken(&e.pad);
    }
    Pad::default()
}

// ---- vibration --------------------------------------------------------------------------------

/// What each player's motors should do: weak (small, high), strong (big, deep), 0...255, and
/// until when (None: until `rumble` is called again).
static RUMBLE: Mutex<[(u8, u8, Option<Instant>); 2]> = Mutex::new([(0, 0, None); 2]);

/// Vibration per player, on by default (the port's menu, `options::vibration`).
pub static VIBRATION: [Setting; 2] = [
    Setting::new("Vibration1", "", true),
    Setting::new("Vibration2", "", true),
];

/// Player p's pad vibrates (weak: the small, high motor; strong: the big, deep one; 0...255)
/// until this is called again: the game's port says when (its force feedback, or the places
/// another version of the game vibrates). Sent to the pad at the next read.
pub fn rumble(player: usize, weak: u8, strong: u8) {
    if let Some(r) = RUMBLE.lock().unwrap().get_mut(player) {
        *r = (weak, strong, None);
    }
}

/// As `rumble`, but only for `hold`: a port that sets it every frame of a race stops the motors
/// by no longer calling it (the race paused, ended, the settings menu open).
pub fn rumble_for(player: usize, weak: u8, strong: u8, hold: Duration) {
    if let Some(r) = RUMBLE.lock().unwrap().get_mut(player) {
        *r = (weak, strong, Some(Instant::now() + hold));
    }
}

/// Each pad's motors: the strongest of the players that read it, of what the port asks for
/// (`rumble`) and the game's own effects. `steering`: the learned wheel (id, vendor, product),
/// which its forces shake instead, as strong as their own setting says (not `VIBRATION`).
fn send_rumble(pads: &[Entry], steering: Option<(usize, u16, u16)>) {
    let now = Instant::now();
    let stronger = |a: (u8, u8), b: (u8, u8)| (a.0.max(b.0), a.1.max(b.1));
    let port = RUMBLE.lock().unwrap().map(|(w, s, until)| match until {
        Some(t) if t <= now => (0, 0),
        _ => (w, s),
    });
    let game = force_feedback::motors(now);
    let wanted = [0, 1].map(|p| stronger(port[p], game[p]));
    if trace() {
        static LAST: Mutex<[(u8, u8); 2]> = Mutex::new([(0, 0); 2]);
        if std::mem::replace(&mut *LAST.lock().unwrap(), wanted) != wanted {
            pad_log!("motors (weak, strong) of the players: {wanted:?}");
        }
    }
    // pad k's motors, from those of its players that `on` takes
    let motors = |k: usize, on: &dyn Fn(usize) -> bool| {
        (0..2usize)
            .filter(|&p| on(p) && connected(pads, p as u32).contains(&k))
            .map(|p| wanted[p])
            .fold((0, 0), stronger)
    };
    let driven = super::wheel_force::update(steering.and_then(|(id, vendor, product)| {
        let k = pads.iter().position(|e| e.id == Some(id))?;
        let (weak, strong) = motors(k, &|_| true);
        Some((vendor, product, [strong, weak].map(|v| v as f32 / 255.0)))
    }));
    let wheel = steering.filter(|_| driven).map(|s| s.0);
    for (k, e) in pads.iter().enumerate() {
        let (weak, strong) = if e.id.is_some() && e.id == wheel {
            (0, 0)
        } else {
            motors(k, &|p| VIBRATION[p].get())
        };
        match e.id {
            #[cfg(windows)]
            Some(id) if id >= HID_IDS => super::dualsense::set_rumble(id - HID_IDS, weak, strong),
            Some(id) => gilrs_rumble(id, weak, strong),
            None => {}
        }
    }
}

/// A gilrs pad's vibration: its id, a strong and a weak effect (played all the time, their gain
/// is the motor; None without force feedback), what was sent last.
type PadEffects = (usize, Option<[gilrs::ff::Effect; 2]>, (u8, u8));

thread_local! {
    static EFFECTS: RefCell<Vec<PadEffects>> = const { RefCell::new(Vec::new()) };
}

/// On Windows (Windows.Gaming.Input) gilrs' strong effect ran an Xbox One Elite pad's small,
/// high motor and the weak one its big, deep motor: there both are swapped.
const SWAP_MOTORS: bool = cfg!(windows);

/// gilrs' force feedback (Windows.Gaming.Input, evdev, IOKit): each motor's gain its value /
/// 255. The effects are made at a pad's first vibration, on the thread that has gilrs.
fn gilrs_rumble(id: usize, weak: u8, strong: u8) {
    use gilrs::ff::{BaseEffect, BaseEffectType, EffectBuilder, Repeat};
    if GILRS.with(|g| g.borrow().as_ref().is_none_or(|g| g.is_none())) {
        return;
    }
    EFFECTS.with(|fx| {
        let mut fx = fx.borrow_mut();
        let k = match fx.iter().position(|e| e.0 == id) {
            Some(k) => k,
            None => {
                if weak == 0 && strong == 0 {
                    return;
                }
                let made = GILRS.with(|g| {
                    let mut g = g.borrow_mut();
                    let g = g.as_mut()?.as_mut()?;
                    let gid = g
                        .gamepads()
                        .find(|(i, _)| usize::from(*i) == id)
                        .map(|(i, _)| i)?;
                    if !g.gamepad(gid).is_ff_supported() {
                        pad_log!("no force feedback: {}", g.gamepad(gid).name());
                        return None;
                    }
                    let mut make = |kind| {
                        let e = EffectBuilder::new()
                            .add_effect(BaseEffect {
                                kind,
                                ..Default::default()
                            })
                            .repeat(Repeat::Infinitely)
                            .gamepads(&[gid])
                            .gain(0.0)
                            .finish(g)
                            .ok()?;
                        e.play().ok()?;
                        Some(e)
                    };
                    Some([
                        make(BaseEffectType::Strong {
                            magnitude: u16::MAX,
                        })?,
                        make(BaseEffectType::Weak {
                            magnitude: u16::MAX,
                        })?,
                    ])
                });
                fx.push((id, made, (0, 0)));
                fx.len() - 1
            }
        };
        let (_, effects, sent) = &mut fx[k];
        if *sent == (weak, strong) {
            return;
        }
        *sent = (weak, strong);
        pad_log!("rumble: pad {id} weak {weak} strong {strong}");
        if let Some([s, w]) = effects {
            let (s, w) = if SWAP_MOTORS { (w, s) } else { (s, w) };
            let _ = s.set_gain(strong as f32 / 255.0);
            let _ = w.set_gain(weak as f32 / 255.0);
        }
    });
}

/// The menus' pad (`menu_pad`; `extra` buttons take them too) and whether it is a PlayStation
/// pad (None: no pad works them).
pub fn menu_state(extra: u32) -> (Pad, Option<bool>) {
    let pads = PADS.lock().unwrap();
    let mut owner = MENU_OWNER.lock().unwrap();
    let pad = menu_pad(&pads, &mut owner, extra);
    let sony = owner.and_then(|id| pads.iter().find(|e| e.id == id).map(|e| e.sony));
    (pad, sony)
}

/// Forget the presses the game has not read yet (a dialog used them).
pub fn forget_presses() {
    for e in PADS.lock().unwrap().iter_mut() {
        e.pressed = 0;
    }
}

/// The game's `pads_as_one`: every pad is each of the game's pads.
fn as_one() -> bool {
    crate::game::game().pads_as_one()
}

/// The connected pads (their index in `pads`) behind player p's pad: the one `assigned`, or
/// with `as_one` every pad while the player has none chosen.
fn behind(
    pads: &[Entry],
    player: usize,
    choices: [Option<usize>; 2],
    as_one: bool,
    share_single: bool,
) -> Vec<usize> {
    if as_one && choices[player].is_none() {
        return (0..pads.len()).collect();
    }
    assigned(pads, player, choices, share_single)
        .into_iter()
        .collect()
}

/// The connected pads behind the game's pad n. The game always sees two pads (`enum_devices`),
/// so pads plugged in later work: player i's (`assigned`: pad i, or the one chosen), one alone
/// serves both (as the game shares a single pad), none reads as centred and released. With
/// `pads_as_one` every pad (`behind`).
fn connected(pads: &[Entry], n: u32) -> Vec<usize> {
    let choices = *PLAYER_DEVICES.lock().unwrap();
    behind(pads, n.min(1) as usize, choices, as_one(), true)
}

/// Pads together: buttons and Start held on any, the triggers and each stick from the pad that
/// has them out furthest.
fn together<'a>(pads: impl IntoIterator<Item = &'a Pad>) -> Pad {
    pads.into_iter().fold(Pad::default(), |a, p| {
        let further = |s: usize| {
            let len = |p: &Pad| p.stick[s].hypot(p.stick[s + 1]);
            if len(p) > len(&a) { p } else { &a }
        };
        let (l, r) = (further(0), further(2));
        Pad {
            stick: [l.stick[0], l.stick[1], r.stick[2], r.stick[3]],
            wheel: l.wheel,
            device: std::array::from_fn(|k| a.device[k].max(p.device[k])),
            triggers: [
                a.triggers[0].max(p.triggers[0]),
                a.triggers[1].max(p.triggers[1]),
            ],
            buttons: a.buttons | p.buttons,
            start: a.start || p.start,
        }
    })
}

/// The game's pad n now, from the pads behind it.
fn game_pad(pads: &[Entry], n: u32) -> Pad {
    together(connected(pads, n).into_iter().map(|k| &pads[k].pad))
}

/// Pad n as the game reads it: its buttons held or pressed since the last read.
fn pad(n: u32) -> Pad {
    // fresh on the main thread (the Controller dialog reads from there)
    if GILRS.with(|g| g.borrow().is_some()) {
        update();
    }
    let mut pads = PADS.lock().unwrap();
    let mut p = game_pad(&pads, n);
    for k in connected(&pads, n) {
        p.buttons |= std::mem::take(&mut pads[k].pressed);
    }
    p
}

/// The scripted pad's controls (--input `pad@A*500`, `pad@LX=-1*1000`): our buttons in
/// order (the D-pad's too), then Start, both sticks' axes (y up, as gilrs has it) and the device
/// controls (`Pad::device`, `pad@D0=0.5*1000`).
pub const CONTROLS: [&str; 20 + DEVICE_CONTROLS] = [
    "RT", "LT", "B", "A", "X", "Y", "LB", "RB", "Back", "R3", "L3", "Up", "Down", "Left", "Right",
    "Start", "LX", "LY", "RX", "RY", "D0", "D1", "D2", "D3", "D4", "D5", "D6", "D7", "D8", "D9",
    "D10", "D11", "D12", "D13", "D14", "D15",
];

/// Set one control of the scripted pad (`CONTROLS[k]`): held when `v` is not 0, or the axis' value.
pub fn script(k: usize, v: f32) {
    let mut s = SCRIPTED.lock().unwrap();
    let p = s.get_or_insert_default();
    let on = v != 0.0;
    match k {
        0..=14 => {
            // a trigger counts as a button pulled 30% (as a real one)
            let on = if k < 2 { v > 0.3 } else { on };
            p.buttons = p.buttons & !(1 << k) | (on as u32) << k;
            if k < 2 {
                // `pad@RT=0.5*n`: pulled halfway
                p.triggers[k] = v.clamp(0.0, 1.0);
            }
        }
        15 => p.start = on,
        16 => p.stick[0] = v,
        17 => p.stick[1] = -v,
        18 => p.stick[2] = v,
        19 => p.stick[3] = -v,
        _ => p.device[k - 20] = v.clamp(0.0, 1.0),
    }
}

/// Make sure the pads were read once (EnumDevices may come before the first pump).
fn ensure_polled() {
    super::window::pump(std::time::Duration::ZERO);
}

// ---- IDirectInputA ----------------------------------------------------------------------------
// object: vtable, references

pub(super) fn guid_at(p: u32) -> [u8; 16] {
    mem().slice(p, 16).try_into().unwrap()
}

fn direct_input_create(c: &mut Cpu) -> u32 {
    let (version, out) = (arg(c, 1), arg(c, 2));
    let o = super::com_new(DIRECT_INPUT, 4);
    mem().wr32(o + 4, 1);
    mem().wr32(out, o);
    pad_log!("DirectInputCreateA(version {version:#x})");
    DI_OK
}

fn di_query(c: &mut Cpu) -> u32 {
    let (this, iid, out) = (arg(c, 0), guid_at(arg(c, 1)), arg(c, 2));
    if iid != IID_IUNKNOWN && iid != IID_IDIRECTINPUTA {
        mem().wr32(out, 0);
        return E_NOINTERFACE;
    }
    add_ref(c);
    mem().wr32(out, this);
    DI_OK
}

/// AddRef and Release of both interfaces: the count is at +4.
pub(super) fn add_ref(c: &mut Cpu) -> u32 {
    let o = arg(c, 0);
    let n = mem().rd32(o + 4) + 1;
    mem().wr32(o + 4, n);
    n
}

pub(super) fn release(c: &mut Cpu) -> u32 {
    let o = arg(c, 0);
    let n = mem().rd32(o + 4).saturating_sub(1);
    mem().wr32(o + 4, n);
    if n == 0 {
        free(o);
    }
    n
}

fn create_device(c: &mut Cpu) -> u32 {
    let (g, out) = (guid_at(arg(c, 1)), arg(c, 2));
    match g {
        GUID_SYSKEYBOARD => return km_create(KEYBOARD, out),
        GUID_SYSMOUSE => return km_create(MOUSE, out),
        _ => {}
    }
    let n = u32::from_le_bytes(g[..4].try_into().unwrap()).wrapping_sub(PAD_GUID);
    if n >= 2 || g != pad_guid(n) {
        mem().wr32(out, 0);
        return DIERR_DEVICENOTREG;
    }
    let d = super::com_new(DEVICE, DEVICE_SIZE);
    let m = mem();
    m.wr32(d + 4, 1);
    m.wr32(d + 8, n);
    for axis in 0..2 {
        m.wr32(d + RANGE + 8 * axis, 0);
        m.wr32(d + RANGE + 8 * axis + 4, 0xffff);
    }
    m.wr32(out, d);
    pad_log!("CreateDevice: pad {n}");
    DI_OK
}

/// EnumDevices(type, callback, ref, flags): always two pads, DIDEVICEINSTANCEA (DX5). The game
/// looks for pads only at its start; `connected` finds the real one behind each when it reads.
fn enum_devices(c: &mut Cpu) -> u32 {
    let (kind, cb, user) = (arg(c, 1) & 0xff, arg(c, 2), arg(c, 3));
    // the keyboard and the mouse first, as DirectInput lists them
    if !km_enum(c, kind, cb, user) {
        return DI_OK;
    }
    if kind != 0 && kind != DIDEVTYPE_JOYSTICK {
        return DI_OK;
    }
    ensure_polled();
    let names: Vec<String> = {
        let pads = PADS.lock().unwrap();
        (0..2)
            .map(|n| {
                pads.get(n)
                    .map_or_else(|| format!("Gamepad {}", n + 1), |e| e.name.clone())
            })
            .collect()
    };
    let ddi = alloc(0x244);
    let m = mem();
    for (n, name) in names.iter().enumerate() {
        pad_log!("EnumDevices: pad {n}: {name}");
        m.slice(ddi, 0x244).fill(0);
        m.wr32(ddi, 0x244);
        m.slice(ddi + 4, 16).copy_from_slice(&pad_guid(n as u32));
        m.slice(ddi + 0x14, 16).copy_from_slice(&pad_guid(0));
        m.wr32(
            ddi + 0x24,
            DIDEVTYPE_JOYSTICK | DIDEVTYPEJOYSTICK_GAMEPAD << 8,
        );
        put_cstr(ddi + 0x28, name, 260);
        put_cstr(ddi + 0x12c, name, 260);
        if guest_call(c, cb, &[ddi, user]) == 0 {
            break;
        }
    }
    free(ddi);
    DI_OK
}

pub(super) fn ok(_: &mut Cpu) -> u32 {
    DI_OK
}

pub(super) fn not_impl(_: &mut Cpu) -> u32 {
    E_NOTIMPL
}

static DIRECT_INPUT: &[Import] = &[
    ("IDirectInputA::QueryInterface", 3, di_query),
    ("IDirectInputA::AddRef", 1, add_ref),
    ("IDirectInputA::Release", 1, release),
    ("IDirectInputA::CreateDevice", 4, create_device),
    ("IDirectInputA::EnumDevices", 5, enum_devices),
    ("IDirectInputA::GetDeviceStatus", 2, ok),
    ("IDirectInputA::RunControlPanel", 3, ok),
    ("IDirectInputA::Initialize", 3, ok),
];

// ---- IDirectInputDevice2A ---------------------------------------------------------------------
// object: vtable, references, pad number, X and Y: range (min, max), dead zone (0...10000)

const RANGE: u32 = 0xc;
const DEAD_ZONE: u32 = 0x1c;
const DEVICE_SIZE: u32 = 0x20;

fn dev_query(c: &mut Cpu) -> u32 {
    let (this, iid, out) = (arg(c, 0), guid_at(arg(c, 1)), arg(c, 2));
    if ![
        IID_IUNKNOWN,
        IID_IDIRECTINPUTDEVICEA,
        IID_IDIRECTINPUTDEVICE2A,
    ]
    .contains(&iid)
    {
        mem().wr32(out, 0);
        return E_NOINTERFACE;
    }
    add_ref(c);
    mem().wr32(out, this);
    DI_OK
}

/// GetCapabilities(DIDEVCAPS): attached, force feedback (the motors; a pad without them just
/// stays still), 2 axes, 15 buttons, no POV.
fn get_capabilities(c: &mut Cpu) -> u32 {
    let p = arg(c, 1);
    let m = mem();
    let size = m.rd32(p);
    if size < 24 {
        return E_INVALIDARG;
    }
    m.slice(p + 4, size as usize - 4).fill(0);
    for (k, v) in [
        DIDC_ATTACHED | DIDC_FORCEFEEDBACK,
        DIDEVTYPE_JOYSTICK | DIDEVTYPEJOYSTICK_GAMEPAD << 8,
        2,
        15,
        0,
    ]
    .into_iter()
    .enumerate()
    {
        m.wr32(p + 4 + 4 * k as u32, v);
    }
    DI_OK
}

/// The axes (0 X, 1 Y) a property header (dwObj +8, dwHow +0xc) names.
fn axes_of(h: u32) -> std::ops::Range<u32> {
    match (mem().rd32(h + 0xc), mem().rd32(h + 8)) {
        (DIPH_DEVICE, _) => 0..2,
        (DIPH_BYOFFSET, o @ (0 | 4)) => o / 4..o / 4 + 1,
        _ => 0..0,
    }
}

/// SetProperty(property, header): the range and the dead zone of X and Y; others are accepted.
fn set_property(c: &mut Cpu) -> u32 {
    let (d, prop, h) = (arg(c, 0), arg(c, 1), arg(c, 2));
    let m = mem();
    for axis in axes_of(h) {
        match prop {
            DIPROP_RANGE => {
                m.wr32(d + RANGE + 8 * axis, m.rd32(h + 0x10));
                m.wr32(d + RANGE + 8 * axis + 4, m.rd32(h + 0x14));
            }
            DIPROP_DEADZONE => m.wr32(d + DEAD_ZONE + 4 * axis, m.rd32(h + 0x10)),
            _ => {}
        }
    }
    pad_log!("SetProperty({prop}) of pad {}", m.rd32(d + 8));
    DI_OK
}

fn get_property(c: &mut Cpu) -> u32 {
    let (d, prop, h) = (arg(c, 0), arg(c, 1), arg(c, 2));
    let m = mem();
    let axis = axes_of(h).start.min(1);
    match prop {
        DIPROP_RANGE => {
            m.wr32(h + 0x10, m.rd32(d + RANGE + 8 * axis));
            m.wr32(h + 0x14, m.rd32(d + RANGE + 8 * axis + 4));
        }
        DIPROP_DEADZONE => m.wr32(h + 0x10, m.rd32(d + DEAD_ZONE + 4 * axis)),
        _ => return E_NOTIMPL,
    }
    DI_OK
}

fn acquire(c: &mut Cpu) -> u32 {
    pad_log!("Acquire: pad {}", mem().rd32(arg(c, 0) + 8));
    DI_OK
}

/// Unacquire: the pad's effects end.
fn unacquire(c: &mut Cpu) -> u32 {
    force_feedback::stop_pad(mem().rd32(arg(c, 0) + 8));
    DI_OK
}

/// An axis value in the device's range: the stick outside its dead zone (the game's or the
/// setting's, the larger: never one on top of the other), else exactly the centre (the game
/// tests the sign). A wheel's steering has only the game's.
fn axis_value(d: u32, axis: u32, p: &Pad) -> u32 {
    let m = mem();
    let (lo, hi) = (
        m.rd32(d + RANGE + 8 * axis) as i32 as f32,
        m.rd32(d + RANGE + 8 * axis + 4) as i32 as f32,
    );
    let dz = m.rd32(d + DEAD_ZONE + 4 * axis).min(9999) as f32 / 10000.0;
    let dz = if p.wheel {
        dz
    } else {
        dz.max(pad_dead_zone() as f32 / 100.0)
    };
    let s = p.stick[axis as usize].clamp(-1.0, 1.0);
    let v = if s.abs() > dz {
        s.signum() * (s.abs() - dz) / (1.0 - dz)
    } else {
        0.0
    };
    let centre = (lo + hi) / 2.0;
    if v == 0.0 {
        return centre.floor() as i32 as u32;
    }
    let x = centre + v * (hi - lo) / 2.0;
    // away from the centre, so a small push never reads as the centre
    (if v > 0.0 { x.ceil() } else { x.floor() }).clamp(lo, hi) as i32 as u32
}

/// GetDeviceState(size, DIJOYSTATE): lX, lY, the other axes centred, POVs centred, buttons.
fn get_device_state(c: &mut Cpu) -> u32 {
    let (d, size, out) = (arg(c, 0), arg(c, 1), arg(c, 2));
    let m = mem();
    let n = m.rd32(d + 8);
    let p = pad(n);
    let buttons = crate::game::game().pad_buttons(n, p.buttons);
    let mut s = [0u8; 0x50];
    s[0..4].copy_from_slice(&axis_value(d, 0, &p).to_le_bytes());
    s[4..8].copy_from_slice(&axis_value(d, 1, &p).to_le_bytes());
    s[0x20..0x30].fill(0xff);
    for b in 0..32 {
        s[0x30 + b] = if buttons >> b & 1 != 0 { 0x80 } else { 0 };
    }
    let n = (size as usize).min(s.len());
    m.slice(out, n).copy_from_slice(&s[..n]);
    DI_OK
}

static DEVICE: &[Import] = &[
    ("IDirectInputDevice2A::QueryInterface", 3, dev_query),
    ("IDirectInputDevice2A::AddRef", 1, add_ref),
    ("IDirectInputDevice2A::Release", 1, release),
    ("IDirectInputDevice2A::GetCapabilities", 2, get_capabilities),
    ("IDirectInputDevice2A::EnumObjects", 4, ok),
    ("IDirectInputDevice2A::GetProperty", 3, get_property),
    ("IDirectInputDevice2A::SetProperty", 3, set_property),
    ("IDirectInputDevice2A::Acquire", 1, acquire),
    ("IDirectInputDevice2A::Unacquire", 1, unacquire),
    ("IDirectInputDevice2A::GetDeviceState", 3, get_device_state),
    ("IDirectInputDevice2A::GetDeviceData", 5, not_impl),
    ("IDirectInputDevice2A::SetDataFormat", 2, ok),
    ("IDirectInputDevice2A::SetEventNotification", 2, ok),
    ("IDirectInputDevice2A::SetCooperativeLevel", 3, ok),
    ("IDirectInputDevice2A::GetObjectInfo", 4, not_impl),
    ("IDirectInputDevice2A::GetDeviceInfo", 2, not_impl),
    ("IDirectInputDevice2A::RunControlPanel", 3, ok),
    ("IDirectInputDevice2A::Initialize", 4, ok),
    (
        "IDirectInputDevice2A::CreateEffect",
        5,
        force_feedback::create_effect,
    ),
    (
        "IDirectInputDevice2A::EnumEffects",
        4,
        force_feedback::enum_effects,
    ),
    (
        "IDirectInputDevice2A::GetEffectInfo",
        3,
        force_feedback::effect_info,
    ),
    (
        "IDirectInputDevice2A::GetForceFeedbackState",
        2,
        force_feedback::state,
    ),
    (
        "IDirectInputDevice2A::SendForceFeedbackCommand",
        2,
        force_feedback::command,
    ),
    ("IDirectInputDevice2A::EnumCreatedEffectObjects", 4, ok),
    ("IDirectInputDevice2A::Escape", 2, not_impl),
    ("IDirectInputDevice2A::Poll", 1, ok),
    ("IDirectInputDevice2A::SendDeviceData", 5, not_impl),
];

/// The game's pad n as it is now.
pub fn current_pad(n: u32) -> Pad {
    let pads = PADS.lock().unwrap();
    game_pad(&pads, n)
}

/// Player p's own pad for the gamepad bindings: pad p or the one chosen (with one pad, player 2
/// has none; with `pads_as_one` all pads together).
pub fn player_pad(p: u32) -> Option<Pad> {
    let pads = PADS.lock().unwrap();
    let choices = *PLAYER_DEVICES.lock().unwrap();
    let ks = behind(&pads, p.min(1) as usize, choices, as_one(), false);
    (!ks.is_empty()).then(|| together(ks.into_iter().map(|k| &pads[k].pad)))
}

/// Whether player p's pad is a PlayStation pad (its button pictures, `options`).
pub fn player_is_sony(p: usize) -> bool {
    let pads = PADS.lock().unwrap();
    p < 2 && assigned(&pads, p, *PLAYER_DEVICES.lock().unwrap(), true).is_some_and(|k| pads[k].sony)
}

pub const IMPORTS: &[Import] = &[("DirectInputCreateA", 4, direct_input_create)];

// ---- winmm joysticks ------------------------------------------------------------------------------
// joyGetDevCapsA / joyGetPosEx: pad n is joystick n (with one pad there is no joystick 1).
// Axes 0...65535 (centre 32767), buttons A B X Y LB RB Back Start L3 R3 (1...10), the D-pad
// as the point of view hat. Which value goes on which axis: `Game::joystick_axes`.

const JOYERR_PARMS: u32 = 165;
const JOYERR_UNPLUGGED: u32 = 167;
const JOY_POVCENTERED: u32 = 0xffff;
/// the winmm buttons in order, as our button numbers (`CONTROLS`); Start is `Pad::start`
const JOY_BUTTONS: [u32; 10] = [3, 2, 4, 5, 6, 7, 8, u32::MAX, 10, 9];

/// The default axes for joyGetPosEx (X Y Z R U V, -1...1, 0 the centre): the left stick on
/// X and Y, the triggers on Z (RT towards +, LT towards -, as Windows reports an Xbox pad),
/// the right stick on R and U, the sticks less the dead zone (`out_of_dead_zone`).
pub fn joystick_axes(p: &Pad) -> [f32; 6] {
    let [x, y] = p.left_stick();
    let [r, u] = out_of_dead_zone([p.stick[2], p.stick[3]]);
    [
        x,
        y,
        p.triggers[0] - p.triggers[1],
        r,
        u,
        0.0,
    ]
}

/// Joystick n's pad, None when there is no pad n (with `pads_as_one` all pads together).
fn joystick_pad(n: u32) -> Option<Pad> {
    if GILRS.with(|g| g.borrow().is_some()) {
        update();
    }
    let pads = PADS.lock().unwrap();
    let e = pads.get(n as usize)?;
    Some(if as_one() {
        together(pads.iter().map(|e| &e.pad))
    } else {
        e.pad
    })
}

/// joyGetNumDevs: the joysticks the driver supports (Windows: 16), not the ones connected.
fn joy_get_num_devs(_: &mut Cpu) -> u32 {
    16
}

/// joyGetDevCapsA(id, JOYCAPSA*, size)
fn joy_get_dev_caps(c: &mut Cpu) -> u32 {
    let (id, p, size) = (arg(c, 0), arg(c, 1), arg(c, 2));
    if p == 0 || size < 0x194 {
        return JOYERR_PARMS;
    }
    // the window's thread reads the pads (a pump from the game's thread stopped the window)
    if super::window::on_main() {
        ensure_polled();
    }
    let Some(name) = PADS
        .lock()
        .unwrap()
        .get(id as usize)
        .map(|e| e.name.clone())
    else {
        return JOYERR_UNPLUGGED;
    };
    let m = mem();
    m.slice(p, 0x194).fill(0);
    put_cstr(p + 4, &name, 32);
    // X, Y, Z, then (after wNumButtons and the polling periods) R, U, V: 0...65535
    for k in 0..3 {
        m.wr32(p + 0x28 + 8 * k, 0xffff);
        m.wr32(p + 0x4c + 8 * k, 0xffff);
    }
    m.wr32(p + 0x3c, JOY_BUTTONS.len() as u32);
    m.wr32(p + 0x40, 10);
    m.wr32(p + 0x44, 1000);
    // JOYCAPS_HASZ | HASR | HASU | HASV | HASPOV | POV4DIR
    m.wr32(p + 0x60, 0x3f);
    m.wr32(p + 0x64, 6);
    m.wr32(p + 0x68, 6);
    m.wr32(p + 0x6c, 32);
    put_cstr(p + 0x70, "rust", 32);
    0
}

/// joyGetPosEx(id, JOYINFOEX*): every value, whatever dwFlags asks.
fn joy_get_pos_ex(c: &mut Cpu) -> u32 {
    let (id, p) = (arg(c, 0), arg(c, 1));
    if p == 0 {
        return JOYERR_PARMS;
    }
    let Some(pad) = joystick_pad(id) else {
        return JOYERR_UNPLUGGED;
    };
    let m = mem();
    let axes = crate::game::game().joystick_axes(id, &pad);
    for (k, v) in axes.into_iter().enumerate() {
        let v = ((v.clamp(-1.0, 1.0) + 1.0) * 32767.5).round() as u32;
        m.wr32(p + 8 + 4 * k as u32, v.min(0xffff));
    }
    let held = crate::game::game().pad_buttons(id, pad.buttons);
    let (mut buttons, mut count) = (0, 0);
    for (k, &b) in JOY_BUTTONS.iter().enumerate() {
        let on = if b == u32::MAX {
            pad.start
        } else {
            held & 1 << b != 0
        };
        buttons |= (on as u32) << k;
        count += on as u32;
    }
    m.wr32(p + 0x20, buttons);
    m.wr32(p + 0x24, count);
    let dir = |b: u32| (held >> b & 1) as i32;
    let pov = match (dir(14) - dir(13), dir(11) - dir(12)) {
        (0, 1) => 0,
        (1, 1) => 4500,
        (1, 0) => 9000,
        (1, -1) => 13500,
        (0, -1) => 18000,
        (-1, -1) => 22500,
        (-1, 0) => 27000,
        (-1, 1) => 31500,
        _ => JOY_POVCENTERED,
    };
    m.wr32(p + 0x28, pov);
    0
}

/// winmm's joystick functions (`misc.rs` lists them with the rest of winmm).
pub const JOY_IMPORTS: &[Import] = &[
    ("joyGetNumDevs", 0, joy_get_num_devs),
    ("joyGetDevCapsA", 3, joy_get_dev_caps),
    ("joyGetPosEx", 2, joy_get_pos_ex),
    // joyConfigChanged(flags): nothing to read again
    ("joyConfigChanged", 1, super::ret0),
];

// ---- the system keyboard and mouse ---------------------------------------------------------------
//
// From nuclear_rust_strike. Keys and buttons come from `user32::poll` (`key`, `button`, `wheel`),
// mouse motion from the window system's raw motion (`motion`): DirectInput's mouse is relative.
// Both are read as a state (GetDeviceState: 256 key bytes; DIMOUSESTATE) or as buffered events
// (GetDeviceData: DIDEVICEOBJECTDATA, after SetProperty(DIPROP_BUFFERSIZE)). Their devices have
// their own vtable (`KM_DEVICE`); `--pad-log` logs them too.

const DIPROP_BUFFERSIZE: u32 = 1;
const DIDEVTYPE_MOUSE: u32 = 2;
const DIDEVTYPE_KEYBOARD: u32 = 3;
const GUID_SYSMOUSE: [u8; 16] = guid(0x6f1d_2b60, 0xd5a0, 0x11cf, DI_D4);
const GUID_SYSKEYBOARD: [u8; 16] = guid(0x6f1d_2b61, 0xd5a0, 0x11cf, DI_D4);

/// Device kinds: index into `KM`'s queues.
const KEYBOARD: usize = 0;
const MOUSE: usize = 1;
const KM_NAMES: [&str; 2] = ["keyboard", "mouse"];

struct KmState {
    /// DIK codes: 0x80 while down
    keys: [u8; 256],
    /// mouse motion not yet read by GetDeviceState, wheel, buttons
    dx: i32,
    dy: i32,
    dz: i32,
    buttons: [u8; 4],
    /// buffered events per device object (its kind, then (offset, data, time)): each has its
    /// own buffer, as in DirectInput (Recoil reads the keyboard through two: one waits for a
    /// key to skip a video, one feeds the game; a shared buffer gave the key to either)
    events: std::collections::BTreeMap<u32, (usize, std::collections::VecDeque<(u32, u32, u32)>)>,
    sequence: u32,
    /// SetEventNotification: per device object its kind and the event set at each new input
    notify: std::collections::BTreeMap<u32, (usize, u32)>,
}

static KM: Mutex<KmState> = Mutex::new(KmState {
    keys: [0; 256],
    dx: 0,
    dy: 0,
    dz: 0,
    buttons: [0; 4],
    events: std::collections::BTreeMap::new(),
    sequence: 0,
    notify: std::collections::BTreeMap::new(),
});

/// Room in each device's buffer (more events than that are dropped, oldest first).
const BUFFER: usize = 256;

fn km_push(s: &mut KmState, kind: usize, ofs: u32, data: u32) {
    let time = super::kernel32::ms_since_start();
    for (_, q) in s.events.values_mut().filter(|(k, _)| *k == kind) {
        if q.len() >= BUFFER {
            q.pop_front();
        }
        q.push_back((ofs, data, time));
    }
    for &(k, h) in s.notify.values() {
        if k == kind {
            super::kernel32::set_event_state(h, true);
        }
    }
}

/// SetEventNotification(event): the event is set whenever the device gets new input (0: none).
/// POD's message loop waits for it (MsgWaitForMultipleObjects) and only then reads the keyboard
/// (GetDeviceData): never set, Escape in a race did nothing.
fn km_set_event_notification(c: &mut Cpu) -> u32 {
    let (d, h) = (arg(c, 0), arg(c, 1));
    let kind = km_kind(d);
    let mut s = KM.lock().unwrap();
    if h == 0 {
        s.notify.remove(&d);
    } else {
        s.notify.insert(d, (kind, h));
    }
    DI_OK
}

/// The DirectInput key code (DIK) of a Windows virtual key and its scan code: the scan code,
/// with 0x80 for the keys of the extended set (arrows, the block above them, keypad /).
pub fn dik(vk: u8, scan: u8) -> u8 {
    match vk {
        0x21..=0x28 | 0x2d | 0x2e | 0x6f => scan | 0x80,
        _ => scan,
    }
}

/// A DirectInput key code's name, for menus ("Up", "F1", "A", "Numpad 4"...).
pub fn dik_name(dik: u8) -> String {
    const ROW1: &[u8] = b"1234567890";
    const QWERTY: [&[u8]; 3] = [b"QWERTYUIOP", b"ASDFGHJKL", b"ZXCVBNM"];
    let named = match dik {
        0x01 => "Esc",
        0x0c => "Minus",
        0x0d => "Equals",
        0x0e => "Backspace",
        0x0f => "Tab",
        0x1a => "[",
        0x1b => "]",
        0x1c => "Enter",
        0x1d => "Ctrl",
        0x27 => ";",
        0x28 => "'",
        0x29 => "`",
        0x2a => "Shift",
        0x2b => "\\",
        0x33 => "Comma",
        0x34 => "Period",
        0x35 => "/",
        0x36 => "Right Shift",
        0x37 => "Numpad *",
        0x38 => "Alt",
        0x39 => "Space",
        0x3a => "Caps Lock",
        0x45 => "Num Lock",
        0x46 => "Scroll Lock",
        0x4a => "Numpad -",
        0x4e => "Numpad +",
        0x53 => "Numpad .",
        0x9c => "Numpad Enter",
        0x9d => "Right Ctrl",
        0xb5 => "Numpad /",
        0xb8 => "Right Alt",
        0xc7 => "Home",
        0xc8 => "Up",
        0xc9 => "Page Up",
        0xcb => "Left",
        0xcd => "Right",
        0xcf => "End",
        0xd0 => "Down",
        0xd1 => "Page Down",
        0xd2 => "Insert",
        0xd3 => "Delete",
        _ => "",
    };
    if !named.is_empty() {
        return named.into();
    }
    let ch = |s: &[u8], i: u8| (s[i as usize] as char).to_string();
    match dik {
        0x02..=0x0b => ch(ROW1, dik - 0x02),
        0x10..=0x19 => ch(QWERTY[0], dik - 0x10),
        0x1e..=0x26 => ch(QWERTY[1], dik - 0x1e),
        0x2c..=0x32 => ch(QWERTY[2], dik - 0x2c),
        0x3b..=0x44 => format!("F{}", dik - 0x3a),
        0x57 | 0x58 => format!("F{}", dik - 0x4c),
        // the keypad's digits: 7 8 9 / 4 5 6 / 1 2 3 / 0
        0x47..=0x49 => format!("Numpad {}", dik - 0x40),
        0x4b..=0x4d => format!("Numpad {}", dik - 0x47),
        0x4f..=0x51 => format!("Numpad {}", dik - 0x4e),
        0x52 => "Numpad 0".into(),
        _ => format!("Key {dik:#04x}"),
    }
}

/// A key went down or up (from `user32::poll`).
pub fn key(dik: u8, down: bool) {
    let mut s = KM.lock().unwrap();
    let v = if down { 0x80 } else { 0 };
    if s.keys[dik as usize] != v || down {
        s.keys[dik as usize] = v;
        km_push(&mut s, KEYBOARD, dik as u32, v as u32);
    }
}

/// Let every key go (the window lost the focus).
pub fn release_keys() {
    let mut s = KM.lock().unwrap();
    for k in 0..256 {
        if s.keys[k] != 0 {
            s.keys[k] = 0;
            km_push(&mut s, KEYBOARD, k as u32, 0);
        }
    }
}

/// A mouse button (0 left, 1 right, 2 middle, 3 X1) went down or up.
pub fn button(b: u8, down: bool) {
    let mut s = KM.lock().unwrap();
    let Some(k) = s.buttons.get_mut(b as usize) else {
        return;
    };
    *k = if down { 0x80 } else { 0 };
    km_push(&mut s, MOUSE, 12 + b as u32, if down { 0x80 } else { 0 });
}

/// Raw mouse motion in counts (any thread).
pub fn motion(dx: i32, dy: i32) {
    let mut s = KM.lock().unwrap();
    s.dx += dx;
    s.dy += dy;
    if dx != 0 {
        km_push(&mut s, MOUSE, 0, dx as u32);
    }
    if dy != 0 {
        km_push(&mut s, MOUSE, 4, dy as u32);
    }
}

/// The mouse wheel, in lines.
pub fn wheel(lines: i32) {
    let mut s = KM.lock().unwrap();
    s.dz += lines * 120;
    km_push(&mut s, MOUSE, 8, (lines * 120) as u32);
}

// keyboard/mouse device object: vtable, references, kind (KEYBOARD/MOUSE), buffered (0/1)
const KM_KIND: u32 = 8;
const KM_BUFFERED: u32 = 0xc;
const KM_SIZE: u32 = 0x10;

fn km_create(kind: usize, out: u32) -> u32 {
    let d = super::com_new(KM_DEVICE, KM_SIZE);
    let m = mem();
    m.wr32(d + 4, 1);
    m.wr32(d + KM_KIND, kind as u32);
    m.wr32(d + KM_BUFFERED, 0);
    KM.lock()
        .unwrap()
        .events
        .insert(d, (kind, std::collections::VecDeque::new()));
    m.wr32(out, d);
    pad_log!("CreateDevice: {}", KM_NAMES[kind]);
    DI_OK
}

/// EnumDevices for the keyboard and the mouse (DIDEVICEINSTANCEA of DirectX 5); false: the
/// callback stopped.
fn km_enum(c: &mut Cpu, kind: u32, cb: u32, user: u32) -> bool {
    let ddi = alloc(0x244);
    let m = mem();
    let mut go_on = true;
    for (g, t, name) in [
        (GUID_SYSKEYBOARD, DIDEVTYPE_KEYBOARD, "Keyboard"),
        (GUID_SYSMOUSE, DIDEVTYPE_MOUSE, "Mouse"),
    ] {
        if kind != 0 && kind != t {
            continue;
        }
        m.slice(ddi, 0x244).fill(0);
        m.wr32(ddi, 0x244);
        m.slice(ddi + 4, 16).copy_from_slice(&g);
        m.slice(ddi + 0x14, 16).copy_from_slice(&g);
        m.wr32(ddi + 0x24, t);
        put_cstr(ddi + 0x28, name, 260);
        put_cstr(ddi + 0x12c, name, 260);
        if guest_call(c, cb, &[ddi, user]) == 0 {
            go_on = false;
            break;
        }
    }
    free(ddi);
    go_on
}

fn km_kind(d: u32) -> usize {
    mem().rd32(d + KM_KIND) as usize
}

/// GetCapabilities(DIDEVCAPS): attached; the keyboard's 256 keys, the mouse's 3 axes and 4
/// buttons.
fn km_capabilities(c: &mut Cpu) -> u32 {
    let (d, p) = (arg(c, 0), arg(c, 1));
    let m = mem();
    let size = m.rd32(p).max(24);
    m.slice(p + 4, size as usize - 4).fill(0);
    let caps = if km_kind(d) == KEYBOARD {
        [DIDC_ATTACHED, DIDEVTYPE_KEYBOARD, 0, 256, 0]
    } else {
        [DIDC_ATTACHED, DIDEVTYPE_MOUSE, 3, 4, 0]
    };
    for (k, v) in caps.into_iter().enumerate() {
        m.wr32(p + 4 + 4 * k as u32, v);
    }
    DI_OK
}

/// SetProperty: DIPROP_BUFFERSIZE turns buffered data on; others are accepted.
fn km_set_property(c: &mut Cpu) -> u32 {
    let (d, prop, h) = (arg(c, 0), arg(c, 1), arg(c, 2));
    let v = mem().rd32(h + 0x10);
    pad_log!("SetProperty({prop}, {v}) of the {}", KM_NAMES[km_kind(d)]);
    if prop == DIPROP_BUFFERSIZE {
        mem().wr32(d + KM_BUFFERED, (v != 0) as u32);
    }
    DI_OK
}

fn km_get_property(c: &mut Cpu) -> u32 {
    let (prop, h) = (arg(c, 1), arg(c, 2));
    match prop {
        DIPROP_BUFFERSIZE => mem().wr32(h + 0x10, BUFFER as u32),
        _ => return E_NOTIMPL,
    }
    DI_OK
}

fn km_acquire(c: &mut Cpu) -> u32 {
    let d = arg(c, 0);
    let kind = km_kind(d);
    let mut s = KM.lock().unwrap();
    // what happened before belongs to no one (this device's buffer only)
    if let Some((_, q)) = s.events.get_mut(&d) {
        q.clear();
    }
    if kind == MOUSE {
        (s.dx, s.dy, s.dz) = (0, 0, 0);
    }
    DI_OK
}

/// GetDeviceState: the keyboard's 256 key bytes, or DIMOUSESTATE (motion since the last read,
/// 4 buttons).
fn km_device_state(c: &mut Cpu) -> u32 {
    // a game may wait for a key without reading messages (Recoil's briefing: Sleep and
    // GetDeviceData)
    super::user32::poll_input();
    let (d, size, out) = (arg(c, 0), arg(c, 1) as usize, arg(c, 2));
    let m = mem();
    let mut s = KM.lock().unwrap();
    if km_kind(d) == KEYBOARD {
        let n = size.min(256);
        m.slice(out, n).copy_from_slice(&s.keys[..n]);
    } else {
        let mut st = [0u8; 16];
        st[0..4].copy_from_slice(&s.dx.to_le_bytes());
        st[4..8].copy_from_slice(&s.dy.to_le_bytes());
        st[8..12].copy_from_slice(&s.dz.to_le_bytes());
        st[12..16].copy_from_slice(&s.buttons);
        (s.dx, s.dy, s.dz) = (0, 0, 0);
        let n = size.min(16);
        m.slice(out, n).copy_from_slice(&st[..n]);
    }
    DI_OK
}

/// GetDeviceData(object size, DIDEVICEOBJECTDATA[], in/out count, flags): buffered events
/// (offset, data, time, sequence); no array: only removes them (DIGDD_PEEK = 1 keeps them).
fn km_device_data(c: &mut Cpu) -> u32 {
    // a game may wait for a key without reading messages (Recoil's briefing: Sleep and
    // GetDeviceData)
    super::user32::poll_input();
    let (d, size, out, count_p, flags) = (arg(c, 0), arg(c, 1), arg(c, 2), arg(c, 3), arg(c, 4));
    let m = mem();
    let want = m.rd32(count_p) as usize;
    let mut s = KM.lock().unwrap();
    let KmState {
        events, sequence, ..
    } = &mut *s;
    let Some((_, q)) = events.get_mut(&d) else {
        m.wr32(count_p, 0);
        return DI_OK;
    };
    let n = want.min(q.len());
    for k in 0..n {
        let (ofs, data, time) = q[k];
        *sequence += 1;
        if out != 0 {
            let p = out + k as u32 * size.max(16);
            for (j, v) in [ofs, data, time, *sequence].into_iter().enumerate() {
                m.wr32(p + 4 * j as u32, v);
            }
        }
    }
    if flags & 1 == 0 {
        q.drain(..n);
    }
    m.wr32(count_p, n as u32);
    DI_OK
}

static KM_DEVICE: &[Import] = &[
    ("IDirectInputDevice2A::QueryInterface", 3, dev_query),
    ("IDirectInputDevice2A::AddRef", 1, add_ref),
    ("IDirectInputDevice2A::Release", 1, release),
    ("IDirectInputDevice2A::GetCapabilities", 2, km_capabilities),
    ("IDirectInputDevice2A::EnumObjects", 4, ok),
    ("IDirectInputDevice2A::GetProperty", 3, km_get_property),
    ("IDirectInputDevice2A::SetProperty", 3, km_set_property),
    ("IDirectInputDevice2A::Acquire", 1, km_acquire),
    ("IDirectInputDevice2A::Unacquire", 1, ok),
    ("IDirectInputDevice2A::GetDeviceState", 3, km_device_state),
    ("IDirectInputDevice2A::GetDeviceData", 5, km_device_data),
    ("IDirectInputDevice2A::SetDataFormat", 2, ok),
    (
        "IDirectInputDevice2A::SetEventNotification",
        2,
        km_set_event_notification,
    ),
    ("IDirectInputDevice2A::SetCooperativeLevel", 3, ok),
    ("IDirectInputDevice2A::GetObjectInfo", 4, not_impl),
    ("IDirectInputDevice2A::GetDeviceInfo", 2, not_impl),
    ("IDirectInputDevice2A::RunControlPanel", 3, ok),
    ("IDirectInputDevice2A::Initialize", 4, ok),
    ("IDirectInputDevice2A::CreateEffect", 5, not_impl),
    ("IDirectInputDevice2A::EnumEffects", 4, ok),
    ("IDirectInputDevice2A::GetEffectInfo", 3, not_impl),
    ("IDirectInputDevice2A::GetForceFeedbackState", 2, not_impl),
    (
        "IDirectInputDevice2A::SendForceFeedbackCommand",
        2,
        not_impl,
    ),
    ("IDirectInputDevice2A::EnumCreatedEffectObjects", 4, ok),
    ("IDirectInputDevice2A::Escape", 2, not_impl),
    ("IDirectInputDevice2A::Poll", 1, ok),
    ("IDirectInputDevice2A::SendDeviceData", 5, not_impl),
];

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(id: Option<usize>, pad: Pad, sony: bool) -> Entry {
        Entry {
            pad,
            pressed: 0,
            id,
            name: String::new(),
            sony,
        }
    }

    fn held(buttons: u32, x: f32) -> Pad {
        Pad {
            buttons,
            stick: [x, 0.0, 0.0, 0.0],
            ..Pad::default()
        }
    }

    #[test]
    fn players_pads() {
        let pads = [4, 7, 9].map(|id| entry(Some(id), Pad::default(), false));
        assert_eq!(assigned(&pads, 0, [None, None], false), Some(0));
        assert_eq!(assigned(&pads, 1, [None, None], false), Some(1));
        assert_eq!(assigned(&pads, 0, [Some(9), None], false), Some(2));
        assert_eq!(assigned(&pads, 1, [Some(9), None], false), Some(0));
        // a chosen pad away: none, never another
        assert_eq!(assigned(&pads, 0, [Some(99), None], false), None);
        assert_eq!(assigned(&pads, 1, [Some(99), None], false), Some(0));
        assert_eq!(assigned(&pads[..1], 1, [None, None], true), Some(0));
        assert_eq!(assigned(&pads[..1], 1, [None, None], false), None);
        assert_eq!(assigned(&pads, 0, [Some(DISABLED), None], false), None);
        assert_eq!(assigned(&pads, 1, [Some(DISABLED), None], false), Some(0));
        assert_eq!(assigned(&pads, 0, [None, Some(DISABLED)], false), Some(0));
    }

    #[test]
    fn pads_as_one() {
        let pads = [4, 7, 9].map(|id| entry(Some(id), Pad::default(), false));
        assert_eq!(behind(&pads, 0, [None, None], true, true), vec![0, 1, 2]);
        assert_eq!(behind(&pads, 1, [None, None], true, true), vec![0, 1, 2]);
        // a pad chosen in the menu stays the player's only one
        assert_eq!(behind(&pads, 0, [Some(9), None], true, true), vec![2]);
        assert_eq!(
            behind(&pads, 0, [Some(DISABLED), None], true, true),
            Vec::<usize>::new()
        );
        assert_eq!(behind(&pads, 0, [None, None], false, true), vec![0]);
        assert_eq!(
            behind(&pads[..0], 0, [None, None], true, true),
            Vec::<usize>::new()
        );
        // buttons from any, each stick and trigger from the pad that has it furthest
        let a = Pad {
            buttons: 1,
            stick: [0.3, 0.0, 0.0, -0.9],
            triggers: [0.2, 0.0],
            ..Pad::default()
        };
        let b = Pad {
            buttons: 4,
            stick: [-0.5, 0.5, 0.1, 0.0],
            triggers: [0.0, 0.7],
            start: true,
            ..Pad::default()
        };
        let p = together([&a, &b]);
        assert_eq!(p.buttons, 5);
        assert!(p.start);
        assert_eq!(p.stick, [-0.5, 0.5, 0.0, -0.9]);
        assert_eq!(p.triggers, [0.2, 0.7]);
        assert!(together([]) == Pad::default());
    }

    #[test]
    fn steam_duplicates_only_when_on_and_another_pad_is_there() {
        let mut mixed = vec![
            entry(Some(1), Pad::default(), true),
            entry(Some(2), Pad::default(), false),
            entry(None, Pad::default(), false),
        ];
        filter_steam_duplicates(&mut mixed, false);
        assert_eq!(mixed.len(), 3);
        filter_steam_duplicates(&mut mixed, true);
        assert_eq!(
            mixed.iter().map(|e| e.id).collect::<Vec<_>>(),
            [Some(2), None]
        );
        let mut sony = vec![entry(Some(1), Pad::default(), true)];
        filter_steam_duplicates(&mut sony, true);
        assert_eq!(sony.len(), 1);
        assert!(sony_name("Wireless DualSense Controller"));
        assert!(!sony_name("Xbox Controller"));
    }

    #[test]
    fn swapped_pads() {
        let mut one = [1];
        swap_pads(&mut one, true);
        assert_eq!(one, [1]);
        let mut three = [1, 2, 3];
        swap_pads(&mut three, true);
        assert_eq!(three, [2, 1, 3]);
        swap_pads(&mut three, false);
        assert_eq!(three, [2, 1, 3]);
    }

    #[test]
    fn one_pad_works_the_menus() {
        let mut owner = None;
        let mut pads = [
            entry(Some(4), held(1 << 3, 0.0), false),
            entry(Some(7), held(1 << 2, 0.9), false),
        ];
        assert_eq!(menu_pad(&pads, &mut owner, 0).buttons, 1 << 3);
        pads.swap(0, 1);
        assert_eq!(menu_pad(&pads, &mut owner, 0).buttons, 1 << 3);
        // let go: a released state, then the other pad
        pads[1].pad.buttons = 0;
        assert_eq!(menu_pad(&pads, &mut owner, 0).buttons, 0);
        assert_eq!(menu_pad(&pads, &mut owner, 0).buttons, 1 << 2);
        // its pad gone
        assert_eq!(menu_pad(&pads[1..], &mut owner, 0).buttons, 0);
        assert_eq!(owner, None);
    }

    #[test]
    fn menu_stick_hysteresis_and_extra_buttons() {
        let mut owner = None;
        let mut pads = [
            entry(None, held(0, 0.49), false),
            entry(Some(7), held(0, 0.0), false),
        ];
        assert_eq!(menu_pad(&pads, &mut owner, 0).stick[0], 0.0);
        pads[0].pad.stick[0] = 0.6;
        pads[1].pad.buttons = 1 << 3;
        assert_eq!(menu_pad(&pads, &mut owner, 0).stick[0], 0.6);
        assert_eq!(owner, Some(None));
        pads[0].pad.stick[0] = 0.4;
        assert_eq!(menu_pad(&pads, &mut owner, 0).stick[0], 0.4);
        pads[0].pad.stick[0] = 0.3;
        assert_eq!(menu_pad(&pads, &mut owner, 0).buttons, 0);
        assert_eq!(menu_pad(&pads, &mut owner, 0).buttons, 1 << 3);
        let lb = [entry(Some(1), held(1 << 6, 0.0), false)];
        let mut owner = None;
        assert_eq!(menu_pad(&lb, &mut owner, 0).buttons, 0);
        assert_eq!(menu_pad(&lb, &mut owner, 1 << 6).buttons, 1 << 6);
    }

    #[test]
    fn dead_zone_once_and_round() {
        assert_eq!(beyond([0.06, -0.06], 0.1), [0.0, 0.0]);
        assert_eq!(beyond([0.02, 0.0], 0.0), [0.02, 0.0]);
        assert_eq!(beyond([0.0, 0.0], 0.0), [0.0, 0.0]);
        let near = |a: [f32; 2], b: [f32; 2]| {
            assert!((a[0] - b[0]).abs() < 1e-5 && (a[1] - b[1]).abs() < 1e-5, "{a:?} {b:?}");
        };
        // from 0 at its edge to 1 fully out, the direction kept
        near(beyond([0.55, 0.0], 0.1), [0.5, 0.0]);
        near(beyond([-1.0, 0.0], 0.1), [-1.0, 0.0]);
        near(beyond([0.6, 0.8], 0.1), [0.6, 0.8]);
        near(beyond([1.0, -1.0], 0.1), [1.0, -1.0]);
    }

    /// A wheel turned and left there does not take the menus; its buttons do, without it.
    #[test]
    fn wheel_steers_no_menu() {
        let mut owner = None;
        let wheel = |buttons| Pad {
            wheel: true,
            ..held(buttons, 0.9)
        };
        let mut pads = [
            entry(Some(1), wheel(0), false),
            entry(Some(2), held(1 << 3, 0.0), false),
        ];
        assert_eq!(menu_pad(&pads, &mut owner, 0).buttons, 1 << 3);
        pads[1].pad = Pad::default();
        menu_pad(&pads, &mut owner, 0);
        pads[0].pad = wheel(1 << 3);
        let p = menu_pad(&pads, &mut owner, 0);
        assert_eq!((p.buttons, p.stick[0]), (1 << 3, 0.0));
    }

    #[test]
    fn wheel_and_pad_together() {
        let wheel = Pad {
            wheel: true,
            ..held(0, 0.04)
        };
        let p = together([&Pad::default(), &wheel]);
        assert!(p.wheel);
        assert_eq!(p.left_stick(), [0.04, 0.0]);
        assert!(!together([&wheel, &held(0, 0.5)]).wheel);
    }

    #[test]
    fn menu_start_from_its_pad() {
        let mut owner = None;
        let mut pads = [
            entry(Some(1), held(1 << 3, 0.0), false),
            entry(
                Some(2),
                Pad {
                    start: true,
                    ..Pad::default()
                },
                false,
            ),
        ];
        assert!(!menu_pad(&pads, &mut owner, 0).start);
        pads[0].pad.buttons = 0;
        assert!(!menu_pad(&pads, &mut owner, 0).start);
        assert!(menu_pad(&pads, &mut owner, 0).start);
        assert_eq!(owner, Some(Some(2)));
    }
}
