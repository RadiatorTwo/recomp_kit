//! The game's DirectInput force feedback (IDirectInputEffect) on the pads' motors and, through
//! `wheel_force`, on a wheel: constant forces and ramps (a wheel's push: bumps, crashes) on the
//! big motor, periodic effects (a wheel's shaking: the engine, the road) on the small one, each
//! as strong as its magnitude times its gain, of several at once the strongest. Conditions (a
//! wheel's spring) have no motor; a pad has no direction, so the effects' directions are not
//! used. `dinput` adds what the port asks for itself (`dinput::rumble`).
//!
//! Many games shake a wheel a little all the time (Motorhead: 10%, standing too). Two things
//! keep that from a pad: an endless periodic effect's lowest strength while it plays is its
//! rest (only what goes beyond is felt), and the player can turn its steady part down
//! (`ROAD_RUMBLE`, `options::road_rumble`).
//!
//! An effect object: vtable, references, `Effect` (in guest memory: savestates have it).

use super::dinput::{add_ref, guid, guid_at, not_impl, ok, pad_log};
use super::setting::Choice;
use super::{Import, alloc, arg, free, guest_call, mem, put_cstr};
use recomp::rt::Cpu;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

const DI_OK: u32 = 0;
const E_INVALIDARG: u32 = 0x8007_0057;
const DIERR_DEVICENOTREG: u32 = 0x8004_0154;

/// GetCapabilities' flag: the device has force feedback.
pub const DIDC_FORCEFEEDBACK: u32 = 0x100;
const DIEFT_CONSTANTFORCE: u32 = 1;
const DIEFT_RAMPFORCE: u32 = 2;
const DIEFT_PERIODIC: u32 = 3;
const DIEFT_CONDITION: u32 = 4;
const DIEP_DURATION: u32 = 1;
const DIEP_GAIN: u32 = 4;
const DIEP_TYPESPECIFICPARAMS: u32 = 0x100;
const DIEP_ALLPARAMS: u32 = 0x1ff;
const DIEP_START: u32 = 0x2000_0000;
const DIES_SOLO: u32 = 1;
const DIEGES_PLAYING: u32 = 1;
const DISFFC_RESET: u32 = 1;
const DISFFC_STOPALL: u32 = 2;
const DISFFC_PAUSE: u32 = 4;
const DISFFC_CONTINUE: u32 = 8;
const DISFFC_SETACTUATORSON: u32 = 0x10;
const DISFFC_SETACTUATORSOFF: u32 = 0x20;
const DIGFFS_STOPPED: u32 = 2;
const DIGFFS_PAUSED: u32 = 4;
const DIGFFS_ACTUATORSON: u32 = 0x10;
const DIGFFS_ACTUATORSOFF: u32 = 0x20;
const DIGFFS_POWERON: u32 = 0x40;
const INFINITE: u32 = 0xffff_ffff;

/// The effects DirectInput knows, in the order of their GUIDs (GUID_ConstantForce + k).
const NAMES: [&str; 11] = [
    "Constant force",
    "Ramp force",
    "Square",
    "Sine",
    "Triangle",
    "Sawtooth up",
    "Sawtooth down",
    "Spring",
    "Damper",
    "Inertia",
    "Friction",
];

fn effect_guid(k: u32) -> [u8; 16] {
    guid(
        0x1354_1c20 + k,
        0x8e33,
        0x11d0,
        [0x9a, 0xd0, 0x00, 0xa0, 0xc9, 0xa0, 0x6e, 0x35],
    )
}

/// The effect a GUID names (its place in `NAMES`).
fn effect_of(g: [u8; 16]) -> Option<u32> {
    (0..NAMES.len() as u32).find(|&k| effect_guid(k) == g)
}

fn type_of(k: u32) -> u32 {
    match k {
        0 => DIEFT_CONSTANTFORCE,
        1 => DIEFT_RAMPFORCE,
        2..=6 => DIEFT_PERIODIC,
        _ => DIEFT_CONDITION,
    }
}

/// An effect the game made: its pad, which it is (`NAMES`), duration (µs), gain and magnitude
/// (0...1).
#[derive(Clone, Copy, Debug, PartialEq)]
struct Effect {
    pad: u32,
    which: u32,
    duration: u32,
    gain: f32,
    magnitude: f32,
    /// the lowest strength set while it played (`note_rest`; None: none yet)
    rest: Option<f32>,
}

/// An effect object's size after its vtable: references, then `Effect`.
const SIZE: u32 = 0x1c;
/// `Effect::rest` None in guest memory.
const NO_REST: f32 = -1.0;

impl Effect {
    fn load(o: u32) -> Effect {
        let m = mem();
        let f = |at: u32| f32::from_bits(m.rd32(o + at));
        Effect {
            pad: m.rd32(o + 8).min(1),
            which: m.rd32(o + 0xc),
            duration: m.rd32(o + 0x10),
            gain: f(0x14),
            magnitude: f(0x18),
            rest: Some(f(0x1c)).filter(|&r| r >= 0.0),
        }
    }

    fn store(&self, o: u32) {
        let m = mem();
        m.wr32(o + 8, self.pad);
        m.wr32(o + 0xc, self.which);
        m.wr32(o + 0x10, self.duration);
        m.wr32(o + 0x14, self.gain.to_bits());
        m.wr32(o + 0x18, self.magnitude.to_bits());
        m.wr32(o + 0x1c, self.rest.unwrap_or(NO_REST).to_bits());
    }

    /// The parameters `flags` names from a DIEFFECT (the magnitude: a constant force's
    /// lMagnitude, the larger end of a ramp, a periodic effect's dwMagnitude).
    fn set(&mut self, eff: u32, flags: u32) {
        let m = mem();
        if flags & DIEP_DURATION != 0 {
            self.duration = m.rd32(eff + 8);
        }
        if flags & DIEP_GAIN != 0 {
            self.gain = m.rd32(eff + 0x10).min(10000) as f32 / 10000.0;
        }
        if flags & DIEP_TYPESPECIFICPARAMS == 0 {
            return;
        }
        let (size, p) = (m.rd32(eff + 0x2c), m.rd32(eff + 0x30));
        if p == 0 {
            return;
        }
        let force = |at: u32| (m.rd32(p + at) as i32).unsigned_abs().min(10000) as f32 / 10000.0;
        match type_of(self.which) {
            DIEFT_CONSTANTFORCE | DIEFT_PERIODIC if size >= 4 => self.magnitude = force(0),
            DIEFT_RAMPFORCE if size >= 8 => self.magnitude = force(0).max(force(4)),
            _ => {}
        }
    }

    /// New parameters while it plays: an endless periodic effect's strength may be its rest.
    fn note_rest(&mut self) {
        if type_of(self.which) == DIEFT_PERIODIC && self.duration == INFINITE {
            let v = self.magnitude * self.gain;
            self.rest = Some(self.rest.map_or(v, |r| r.min(v)));
        }
    }

    /// How strong it is felt, 0...1: what goes beyond its rest (a condition: nothing).
    fn level(&self) -> f32 {
        if type_of(self.which) == DIEFT_CONDITION {
            return 0.0;
        }
        let v = self.magnitude * self.gain;
        let rest = self.rest.unwrap_or(0.0);
        ((v - rest) / (1.0 - rest).max(0.01)).clamp(0.0, 1.0)
    }
}

/// An effect that plays.
struct Play {
    /// its object, and the vtable there (`loaded`)
    object: u32,
    vtable: u32,
    pad: u32,
    /// on the small motor (else the big one)
    periodic: bool,
    level: f32,
    /// when it ends (None: never)
    ends: Option<Instant>,
}

/// What plays on the game's pads (conditions too: the game asks for their status).
static PLAYING: Mutex<Vec<Play>> = Mutex::new(Vec::new());
/// What the game switched off on each pad: `PAUSED`, `ACTUATORS_OFF`.
static OFF: Mutex<[u8; 2]> = Mutex::new([0; 2]);
const PAUSED: u8 = 1;
const ACTUATORS_OFF: u8 = 2;

/// The game stands still behind the port's menu: its effects move no motor.
static HELD: AtomicBool = AtomicBool::new(false);

/// The game stands still (the settings menu is open) or goes on.
pub fn hold(on: bool) {
    HELD.store(on, Ordering::Relaxed);
}

/// The effects still playing.
fn playing(plays: &mut Vec<Play>, now: Instant) -> &mut Vec<Play> {
    plays.retain(|p| p.ends.is_none_or(|t| now < t));
    plays
}

/// Start effect `o` for `iterations` times its duration.
fn start(o: u32, iterations: u32) {
    let e = Effect::load(o);
    let now = Instant::now();
    let ends = match (e.duration, iterations) {
        (INFINITE, _) | (_, INFINITE) => None,
        (d, n) => Some(now + Duration::from_micros(d as u64 * n.max(1) as u64)),
    };
    pad_log!(
        "Start: {} on pad {} at {:.2} for {}",
        NAMES[e.which as usize],
        e.pad,
        e.level(),
        ends.map_or("ever".into(), |t| format!("{} ms", (t - now).as_millis()))
    );
    let mut p = PLAYING.lock().unwrap();
    let p = playing(&mut p, now);
    p.retain(|p| p.object != o);
    p.push(Play {
        object: o,
        vtable: mem().rd32(o),
        pad: e.pad,
        periodic: type_of(e.which) == DIEFT_PERIODIC,
        level: e.level(),
        ends,
    });
}

fn stop(o: u32) {
    PLAYING.lock().unwrap().retain(|p| p.object != o);
}

/// Every effect of pad `n` ends (also when the game lets go of the device: Unacquire).
pub fn stop_pad(n: u32) {
    PLAYING.lock().unwrap().retain(|p| p.pad != n.min(1));
}

/// A savestate was loaded: an effect whose object is none any more ends (no motor left on for
/// good).
pub fn loaded() {
    let mut p = PLAYING.lock().unwrap();
    p.retain(|p| mem().rd32(p.object) == p.vtable);
}

// ---- onto the motors ----------------------------------------------------------------------------

/// How much of the periodic effects' steady part is felt, in percent (`options::road_rumble`).
pub static ROAD_RUMBLE: Choice = Choice::new("RoadRumble", &[0, 25, 50, 100], 100);

/// How fast the steady part follows the periodic effects (seconds).
const FOLLOW: f32 = 0.5;
/// A rise over the steady part felt as a bump (beyond it all): less is the speed's slow change
/// (Motorhead sets its road effect every 0.16 s: flat out a step 0.013, now and then a dip to
/// its rest for one step and back, 0.18).
const BUMP: f32 = 0.15;

/// The steady part of a pad's periodic effects and when it was last brought on.
struct Road {
    steady: f32,
    at: Option<Instant>,
}

impl Road {
    const fn new() -> Road {
        Road {
            steady: 0.0,
            at: None,
        }
    }

    /// The periodic effects at `level` as felt: `share` of it, and a bump (a rise beyond `BUMP`
    /// over the steady part) beyond that all.
    fn felt(&mut self, share: f32, level: f32, now: Instant) -> f32 {
        let dt = self.at.map_or(0.0, |t| (now - t).as_secs_f32());
        self.at = Some(now);
        let felt = (share * level).max(level - self.steady - BUMP).max(0.0);
        self.steady += (level - self.steady) * (1.0 - (-dt / FOLLOW).exp());
        felt
    }
}

static ROADS: Mutex<[Road; 2]> = Mutex::new([Road::new(), Road::new()]);

/// What the game's effects do to each of its pads' motors now: (weak, strong), 0...255 as
/// `dinput::rumble` takes them.
pub fn motors(now: Instant) -> [(u8, u8); 2] {
    // per pad: the big motor (strong), the small one (weak)
    let mut level = [[0.0f32; 2]; 2];
    for p in playing(&mut PLAYING.lock().unwrap(), now) {
        let l = &mut level[p.pad as usize][p.periodic as usize];
        *l = l.max(p.level);
    }
    let off = *OFF.lock().unwrap();
    let held = HELD.load(Ordering::Relaxed);
    let share = ROAD_RUMBLE.get() as f32 / 100.0;
    let mut roads = ROADS.lock().unwrap();
    std::array::from_fn(|n| {
        let silent = held || off[n] != 0;
        let [strong, weak] = if silent { [0.0; 2] } else { level[n] };
        let weak = roads[n].felt(share, weak, now);
        let byte = |v: f32| (v * 255.0).round() as u8;
        (byte(weak), byte(strong))
    })
}

// ---- IDirectInputDevice2A's part ------------------------------------------------------------------

/// DIEFFECTINFOA
const INFO_SIZE: u32 = 0x124;

/// DIEFFECTINFOA of effect `k` (its size, the first word, is the caller's).
fn fill_info(p: u32, k: u32) {
    let m = mem();
    m.slice(p + 4, INFO_SIZE as usize - 4).fill(0);
    m.slice(p + 4, 16).copy_from_slice(&effect_guid(k));
    m.wr32(p + 0x14, type_of(k));
    m.wr32(p + 0x18, DIEP_ALLPARAMS);
    m.wr32(p + 0x1c, DIEP_DURATION | DIEP_GAIN | DIEP_TYPESPECIFICPARAMS);
    put_cstr(p + 0x20, NAMES[k as usize], 260);
}

/// EnumEffects(callback, ref, type): DIEFFECTINFOA for each effect of the type asked for.
pub fn enum_effects(c: &mut Cpu) -> u32 {
    let (cb, user, kind) = (arg(c, 1), arg(c, 2), arg(c, 3) & 0xff);
    let info = alloc(INFO_SIZE);
    for k in (0..NAMES.len() as u32).filter(|&k| kind == 0 || kind == type_of(k)) {
        mem().wr32(info, INFO_SIZE);
        fill_info(info, k);
        if guest_call(c, cb, &[info, user]) == 0 {
            break;
        }
    }
    free(info);
    DI_OK
}

/// GetEffectInfo(DIEFFECTINFOA, guid).
pub fn effect_info(c: &mut Cpu) -> u32 {
    let (p, g) = (arg(c, 1), guid_at(arg(c, 2)));
    if mem().rd32(p) < INFO_SIZE {
        return E_INVALIDARG;
    }
    let Some(k) = effect_of(g) else {
        return DIERR_DEVICENOTREG;
    };
    fill_info(p, k);
    DI_OK
}

/// CreateEffect(guid, DIEFFECT, out, outer).
pub fn create_effect(c: &mut Cpu) -> u32 {
    let (d, g, eff, out) = (arg(c, 0), guid_at(arg(c, 1)), arg(c, 2), arg(c, 3));
    let m = mem();
    let Some(k) = effect_of(g) else {
        m.wr32(out, 0);
        return DIERR_DEVICENOTREG;
    };
    let o = super::com_new(EFFECT, SIZE);
    m.wr32(o + 4, 1);
    let mut e = Effect {
        pad: m.rd32(d + 8).min(1),
        which: k,
        duration: INFINITE,
        gain: 1.0,
        magnitude: 0.0,
        rest: None,
    };
    if eff != 0 {
        e.set(eff, DIEP_ALLPARAMS);
    }
    e.store(o);
    pad_log!("CreateEffect: {}: {e:?}", NAMES[k as usize]);
    m.wr32(out, o);
    DI_OK
}

/// GetForceFeedbackState(out): powered, motors on or off, paused, none playing.
pub fn state(c: &mut Cpu) -> u32 {
    let (d, out) = (arg(c, 0), arg(c, 1));
    let n = mem().rd32(d + 8).min(1);
    let mut p = PLAYING.lock().unwrap();
    let plays = playing(&mut p, Instant::now()).iter().any(|p| p.pad == n);
    drop(p);
    let off = OFF.lock().unwrap()[n as usize];
    let mut state = DIGFFS_POWERON;
    state |= if off & ACTUATORS_OFF != 0 {
        DIGFFS_ACTUATORSOFF
    } else {
        DIGFFS_ACTUATORSON
    };
    if off & PAUSED != 0 {
        state |= DIGFFS_PAUSED;
    }
    if !plays {
        state |= DIGFFS_STOPPED;
    }
    mem().wr32(out, state);
    DI_OK
}

/// SendForceFeedbackCommand(command): reset and stop all end the pad's effects (they stay made:
/// the game makes its own again after a reset), pause and motors off silence them.
pub fn command(c: &mut Cpu) -> u32 {
    let (d, cmd) = (arg(c, 0), arg(c, 1));
    let n = mem().rd32(d + 8).min(1);
    pad_log!("SendForceFeedbackCommand({cmd:#x}) to pad {n}");
    if cmd == DISFFC_RESET || cmd == DISFFC_STOPALL {
        stop_pad(n);
    }
    let off = &mut OFF.lock().unwrap()[n as usize];
    match cmd {
        DISFFC_RESET => *off = 0,
        // a stop ends a pause too
        DISFFC_STOPALL | DISFFC_CONTINUE => *off &= !PAUSED,
        DISFFC_PAUSE => *off |= PAUSED,
        DISFFC_SETACTUATORSON => *off &= !ACTUATORS_OFF,
        DISFFC_SETACTUATORSOFF => *off |= ACTUATORS_OFF,
        _ => return E_INVALIDARG,
    }
    DI_OK
}

// ---- IDirectInputEffect ---------------------------------------------------------------------------

/// Release: the last one ends the effect.
fn fx_release(c: &mut Cpu) -> u32 {
    let o = arg(c, 0);
    if mem().rd32(o + 4) <= 1 {
        stop(o);
    }
    super::dinput::release(c)
}

/// GetEffectGuid(out).
fn fx_guid(c: &mut Cpu) -> u32 {
    let (o, out) = (arg(c, 0), arg(c, 1));
    let g = effect_guid(Effect::load(o).which);
    mem().slice(out, 16).copy_from_slice(&g);
    DI_OK
}

/// SetParameters(DIEFFECT, flags): used at once while it plays; DIEP_START (re)starts it.
fn fx_set(c: &mut Cpu) -> u32 {
    let (o, eff, flags) = (arg(c, 0), arg(c, 1), arg(c, 2));
    let mut e = Effect::load(o);
    e.set(eff, flags);
    {
        let mut p = PLAYING.lock().unwrap();
        let now = playing(&mut p, Instant::now()).iter_mut().find(|p| p.object == o);
        if let Some(p) = now {
            e.note_rest();
            p.level = e.level();
        }
    }
    e.store(o);
    if flags & DIEP_START != 0 {
        start(o, 1);
    }
    DI_OK
}

/// Start(iterations, flags).
fn fx_start(c: &mut Cpu) -> u32 {
    let (o, iterations, flags) = (arg(c, 0), arg(c, 1), arg(c, 2));
    if flags & DIES_SOLO != 0 {
        stop_pad(Effect::load(o).pad);
    }
    start(o, iterations);
    DI_OK
}

/// Stop, and Unload (which stops it too).
fn fx_stop(c: &mut Cpu) -> u32 {
    stop(arg(c, 0));
    DI_OK
}

/// GetEffectStatus(out): playing or not.
fn fx_status(c: &mut Cpu) -> u32 {
    let (o, out) = (arg(c, 0), arg(c, 1));
    let mut p = PLAYING.lock().unwrap();
    let plays = playing(&mut p, Instant::now()).iter().any(|p| p.object == o);
    mem().wr32(out, if plays { DIEGES_PLAYING } else { 0 });
    DI_OK
}

static EFFECT: &[Import] = &[
    ("IDirectInputEffect::QueryInterface", 3, not_impl),
    ("IDirectInputEffect::AddRef", 1, add_ref),
    ("IDirectInputEffect::Release", 1, fx_release),
    ("IDirectInputEffect::Initialize", 4, ok),
    ("IDirectInputEffect::GetEffectGuid", 2, fx_guid),
    ("IDirectInputEffect::GetParameters", 3, not_impl),
    ("IDirectInputEffect::SetParameters", 3, fx_set),
    ("IDirectInputEffect::Start", 3, fx_start),
    ("IDirectInputEffect::Stop", 1, fx_stop),
    ("IDirectInputEffect::GetEffectStatus", 2, fx_status),
    ("IDirectInputEffect::Download", 1, ok),
    ("IDirectInputEffect::Unload", 1, fx_stop),
    ("IDirectInputEffect::Escape", 2, not_impl),
];

#[cfg(test)]
mod tests {
    use super::*;

    fn effect(which: u32, duration: u32, magnitude: f32) -> Effect {
        Effect {
            pad: 0,
            which,
            duration,
            gain: 1.0,
            magnitude,
            rest: None,
        }
    }

    /// Only an endless periodic effect has a rest, and only once it was set while playing: a
    /// short shake, or one started and stopped at one strength, is felt in full.
    #[test]
    fn rest_of_endless_shaking() {
        let mut road = effect(4, INFINITE, 0.1);
        assert_eq!(road.level(), 0.1);
        road.note_rest();
        assert_eq!(road.level(), 0.0);
        road.magnitude = 0.55;
        road.note_rest();
        assert!((road.level() - 0.5).abs() < 1e-5);
        for mut e in [effect(3, 200_000, 0.8), effect(0, INFINITE, 0.8)] {
            e.note_rest();
            assert_eq!(e.level(), 0.8);
        }
        assert_eq!(effect(7, INFINITE, 0.8).level(), 0.0);
    }

    /// A game's calls as it makes them (through guest memory), and what reaches the motors of
    /// its pad 1: a crash (a constant force) on the big one, the road (an endless triangle)
    /// beyond its rest on the small one; a pause, the device let go of.
    #[test]
    fn game_effects_on_the_motors() {
        super::super::reserve_memory();
        let m = mem();
        let mut c = Cpu::new(m);
        c.r[recomp::rt::ESP] = alloc(0x40);
        let mut call = |f: fn(&mut Cpu) -> u32, args: &[u32]| {
            for (k, &a) in args.iter().enumerate() {
                m.wr32(c.r[recomp::rt::ESP] + 4 + 4 * k as u32, a);
            }
            f(&mut c)
        };
        let device = alloc(0x20);
        m.wr32(device + 8, 1);
        let (guid, out, status) = (alloc(16), alloc(4), alloc(4));
        // a DIEFFECT with its magnitude (DICONSTANTFORCE / DIPERIODIC's first word)
        let eff = alloc(0x38);
        let params = alloc(16);
        m.wr32(eff + 0x10, 10000);
        m.wr32(eff + 0x2c, 16);
        m.wr32(eff + 0x30, params);
        let mut make = |which: u32, duration: u32, magnitude: u32| {
            m.slice(guid, 16).copy_from_slice(&effect_guid(which));
            m.wr32(eff + 8, duration);
            m.wr32(params, magnitude);
            assert_eq!(call(create_effect, &[device, guid, eff, out, 0]), DI_OK);
            m.rd32(out)
        };
        let crash = make(0, 150_000, 8000);
        let road = make(4, INFINITE, 1000);
        let weak_strong = || motors(Instant::now())[1];
        assert_eq!(weak_strong(), (0, 0));
        call(fx_start, &[road, 1, 0]);
        assert_eq!(weak_strong(), (26, 0));
        // set while it plays: its rest, then what goes beyond
        let mut set = |o: u32, magnitude: u32| {
            m.wr32(params, magnitude);
            call(fx_set, &[o, eff, DIEP_TYPESPECIFICPARAMS])
        };
        set(road, 1000);
        assert_eq!(weak_strong(), (0, 0));
        set(road, 5500);
        assert_eq!(weak_strong(), (128, 0));
        call(fx_start, &[crash, 1, 0]);
        assert_eq!(weak_strong(), (128, 204));
        call(fx_status, &[crash, status]);
        assert_eq!(m.rd32(status), DIEGES_PLAYING);
        // the crash ends after its 150 ms
        assert_eq!(motors(Instant::now() + Duration::from_millis(200))[1].1, 0);
        // paused: still; continued: as before
        call(command, &[device, DISFFC_PAUSE]);
        assert_eq!(weak_strong(), (0, 0));
        call(command, &[device, DISFFC_CONTINUE]);
        assert_eq!(weak_strong().0, 128);
        // let go of: all ends
        stop_pad(1);
        call(fx_status, &[road, status]);
        assert_eq!(m.rd32(status), 0);
        assert_eq!(weak_strong(), (0, 0));
        // released while it plays: it ends
        call(fx_start, &[road, 1, 0]);
        assert_eq!(weak_strong().0, 128);
        assert_eq!(call(fx_release, &[road]), 0);
        assert_eq!(weak_strong(), (0, 0));
    }

    /// The road: the share of it, its slow changes and short dips no more, a bump all.
    #[test]
    fn road_steady_and_rises() {
        let mut r = Road::new();
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        r.felt(0.25, 0.0, at(0));
        // speeding up: a step every 0.16 s, felt as the share
        for k in 1..=14 {
            let level = 0.013 * k as f32;
            for f in 0..10 {
                let v = r.felt(0.25, level, at(160 * k + 16 * f));
                assert!(v <= 0.25 * level + 0.001, "{k} {v}");
            }
        }
        // a dip to the rest for one step and back: no burst
        for f in 0..10 {
            r.felt(0.25, 0.0, at(3000 + 16 * f));
        }
        assert!(r.felt(0.25, 0.18, at(3160)) <= 0.046);
        // a bump: felt
        for f in 0..100 {
            r.felt(0.25, 0.18, at(3200 + 16 * f));
        }
        assert!(r.felt(0.25, 0.7, at(5000)) > 0.35);
        // all of it: as it is
        assert_eq!(r.felt(1.0, 0.7, at(5016)), 0.7);
    }
}
