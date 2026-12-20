//! A wheel's forces, on the wheel whose steering was learned (`wheel::steering`):
//! - its centring: a spring that pulls it back to its middle (a wheel's own centring, by its
//!   maker's software, often does not work);
//! - the effects: what a pad's motors do (`dinput::rumble`, `force_feedback`: crashes and bumps
//!   on the big one, the road on the small one) shakes the wheel.
//!
//! Each as strong as chosen on the settings menu. gilrs moves only a pad's rumble motors, so the
//! forces go to the wheel past it: on Windows through DirectInput (exclusive, while the game's
//! window is in front), on Linux through evdev. The wheel is found by its vendor and product id.

use super::log;
use super::setting::Choice;
use std::cell::RefCell;
use std::time::{Duration, Instant};

/// The strengths offered (percent of the wheel's strongest force; 0: off).
const STRENGTHS: &[u32] = &[0, 10, 25, 50, 75, 100];
/// The centring spring's strength.
pub static CENTRING: Choice = Choice::new("WheelCentring", STRENGTHS, 50);
/// The effects' strength.
pub static EFFECTS: Choice = Choice::new("WheelEffects", STRENGTHS, 50);

/// The road's shaking on the wheel, of its strength (the road rumbles nearly all the time).
const ROAD_SHARE: f32 = 0.5;

/// What the forces are made for: the wheel's vendor and product id, the strengths in percent.
#[derive(Clone, Copy, PartialEq)]
struct Target {
    vendor: u16,
    product: u16,
    centring: u32,
    effects: u32,
}

struct State {
    /// The target of the forces made (or tried: `force` None when it failed).
    target: Target,
    force: Option<imp::Force>,
    /// When the forces were last looked after (`imp::Force::keep`).
    kept: Instant,
}

thread_local! {
    static STATE: RefCell<Option<State>> = const { RefCell::new(None) };
}

/// Look after the forces (main thread, at every pad read): `wheel` is the learned steering
/// wheel's vendor and product id when it is connected, with what a pad's motors would do now
/// (big, small: 0...1). Returns whether the wheel is driven here (then not by gilrs too). A
/// failed try is not repeated until the wheel or a strength changes.
pub fn update(wheel: Option<(u16, u16, [f32; 2])>) -> bool {
    let target = wheel
        .map(|(vendor, product, _)| Target {
            vendor,
            product,
            centring: CENTRING.get(),
            effects: EFFECTS.get(),
        })
        .filter(|t| t.centring > 0 || t.effects > 0);
    STATE.with(|s| {
        let mut s = s.borrow_mut();
        if s.as_ref().map(|s| s.target) != target {
            // the old forces go first (a wheel takes one exclusive user)
            *s = None;
            // (our window not in front yet: at a later read)
            if let Some(t) = target.filter(|_| imp::ready()) {
                let force = imp::Force::new(t.vendor, t.product, t.centring as f32 / 100.0);
                log!(
                    "wheel {:04x}:{:04x}: centring {}%, effects {}%: {}",
                    t.vendor,
                    t.product,
                    t.centring,
                    t.effects,
                    if force.is_some() { "on" } else { "not possible" }
                );
                *s = Some(State {
                    target: t,
                    force,
                    kept: Instant::now(),
                });
            }
        }
        let Some(s) = s.as_mut() else {
            return false;
        };
        let Some(f) = s.force.as_mut() else {
            return false;
        };
        if s.kept.elapsed() > Duration::from_millis(500) {
            s.kept = Instant::now();
            f.keep();
        }
        let motors = wheel.map_or([0.0; 2], |w| w.2);
        let k = s.target.effects as f32 / 100.0;
        f.shake([motors[0] * k, motors[1] * k * ROAD_SHARE]);
        true
    })
}

/// The shakes' periods: a crash's slow and strong, the road's fast.
const PERIODS: [Duration; 2] = [Duration::from_millis(70), Duration::from_millis(30)];

#[cfg(windows)]
mod imp {
    //! DirectInput 8: the wheel's device, exclusive in the foreground (force feedback wants
    //! that), on its x axis a spring condition and two sines (the shakes, their magnitude set
    //! as they change). DirectInput takes the device away when the window leaves the front:
    //! `keep` takes it back and starts the effects again.

    use super::{PERIODS, log};
    use std::ffi::c_void;
    use windows::Win32::Devices::HumanInterfaceDevice::*;
    use windows::Win32::Foundation::HWND;
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::Input::KeyboardAndMouse::GetActiveWindow;
    use windows::core::{BOOL, GUID, Interface};

    pub struct Force {
        device: IDirectInputDevice8W,
        /// The spring's strength (0: none).
        centring: f32,
        spring: Option<IDirectInputEffect>,
        shakes: Option<[IDirectInputEffect; 2]>,
        /// The shakes' magnitudes set (0...1).
        shaking: [f32; 2],
    }

    const DI8DEVCLASS_GAMECTRL: u32 = 4;
    const DIEDFL_ATTACHEDONLY: u32 = 1;
    const DIEDFL_FORCEFEEDBACK: u32 = 0x100;
    const DIDFT_AXIS: u32 = 3;
    const DIDFT_ANYINSTANCE: u32 = 0x00ff_ff00;
    const DIDF_ABSAXIS: u32 = 1;
    const DISCL_EXCLUSIVE: u32 = 1;
    const DISCL_FOREGROUND: u32 = 4;
    const DIEFF_OBJECTOFFSETS: u32 = 2;
    const DIEFF_CARTESIAN: u32 = 0x10;
    const DIEB_NOTRIGGER: u32 = 0xffff_ffff;
    const DIEGES_PLAYING: u32 = 1;
    const DIEP_TYPESPECIFICPARAMS: u32 = 0x100;
    const INFINITE: u32 = 0xffff_ffff;
    const FULL: u32 = 10_000;

    /// The x axis' offset in our data format (the only object in it).
    const X: u32 = 0;

    /// Our data format: the x axis only (the wheel is read through gilrs; DirectInput wants a
    /// format before it gives the device).
    fn format() -> DIDATAFORMAT {
        static mut OBJECT: DIOBJECTDATAFORMAT = DIOBJECTDATAFORMAT {
            pguid: &GUID_XAxis,
            dwOfs: X,
            dwType: DIDFT_AXIS | DIDFT_ANYINSTANCE,
            dwFlags: 0,
        };
        DIDATAFORMAT {
            dwSize: size_of::<DIDATAFORMAT>() as u32,
            dwObjSize: size_of::<DIOBJECTDATAFORMAT>() as u32,
            dwFlags: DIDF_ABSAXIS,
            dwDataSize: 4,
            dwNumObjs: 1,
            rgodf: &raw mut OBJECT,
        }
    }

    /// The first attached force feedback game controller of this vendor and product.
    fn find(di: &IDirectInput8W, vendor: u16, product: u16) -> Option<GUID> {
        struct Search {
            product: u32,
            found: Option<GUID>,
        }
        unsafe extern "system" fn each(d: *mut DIDEVICEINSTANCEW, s: *mut c_void) -> BOOL {
            let (d, s) = unsafe { (&*d, &mut *(s as *mut Search)) };
            // a HID device's product guid starts with its product and vendor id
            if d.guidProduct.data1 == s.product {
                s.found = Some(d.guidInstance);
                return BOOL(0);
            }
            BOOL(1)
        }
        let mut s = Search {
            product: (product as u32) << 16 | vendor as u32,
            found: None,
        };
        unsafe {
            di.EnumDevices(
                DI8DEVCLASS_GAMECTRL,
                Some(each),
                &mut s as *mut Search as *mut c_void,
                DIEDFL_ATTACHEDONLY | DIEDFL_FORCEFEEDBACK,
            )
            .ok()?;
        }
        s.found
    }

    /// A DIEFFECT on our x axis, endless, with `params` (a DICONDITION or DIPERIODIC).
    fn effect<T>(params: &mut T) -> DIEFFECT {
        static mut AXES: [u32; 1] = [X];
        static mut DIRECTION: [i32; 1] = [0];
        DIEFFECT {
            dwSize: size_of::<DIEFFECT>() as u32,
            dwFlags: DIEFF_CARTESIAN | DIEFF_OBJECTOFFSETS,
            dwDuration: INFINITE,
            dwSamplePeriod: 0,
            dwGain: FULL,
            dwTriggerButton: DIEB_NOTRIGGER,
            dwTriggerRepeatInterval: 0,
            cAxes: 1,
            rgdwAxes: &raw mut AXES as *mut u32,
            rglDirection: &raw mut DIRECTION as *mut i32,
            lpEnvelope: std::ptr::null_mut(),
            cbTypeSpecificParams: size_of::<T>() as u32,
            lpvTypeSpecificParams: params as *mut T as *mut c_void,
            dwStartDelay: 0,
        }
    }

    /// A shake (a sine) of `period` at `level` (0...1).
    fn periodic(period: std::time::Duration, level: f32) -> DIPERIODIC {
        DIPERIODIC {
            dwMagnitude: (level.clamp(0.0, 1.0) * FULL as f32) as u32,
            lOffset: 0,
            dwPhase: 0,
            dwPeriod: period.as_micros() as u32,
        }
    }

    /// Our window is in front (DirectInput gives the wheel to it).
    pub fn ready() -> bool {
        unsafe { GetActiveWindow() != HWND::default() }
    }

    impl Force {
        pub fn new(vendor: u16, product: u16, centring: f32) -> Option<Force> {
            let hwnd = unsafe { GetActiveWindow() };
            let warn = |what: &str, e: windows::core::Error| {
                log!("warn: wheel force: {what}: {e}");
            };
            unsafe {
                let module = GetModuleHandleW(None).map_err(|e| warn("module", e)).ok()?;
                let mut di: Option<IDirectInput8W> = None;
                DirectInput8Create(
                    module.into(),
                    0x0800,
                    &IDirectInput8W::IID,
                    &mut di as *mut _ as *mut *mut c_void,
                    None,
                )
                .map_err(|e| warn("DirectInput", e))
                .ok()?;
                let di = di?;
                let Some(guid) = find(&di, vendor, product) else {
                    log!("warn: wheel force: DirectInput has no force feedback on it");
                    return None;
                };
                let mut device = None;
                di.CreateDevice(&guid, &mut device, None)
                    .map_err(|e| warn("device", e))
                    .ok()?;
                let device: IDirectInputDevice8W = device?;
                device
                    .SetDataFormat(&mut format())
                    .map_err(|e| warn("data format", e))
                    .ok()?;
                device
                    .SetCooperativeLevel(hwnd, DISCL_EXCLUSIVE | DISCL_FOREGROUND)
                    .map_err(|e| warn("exclusive use", e))
                    .ok()?;
                let mut f = Force {
                    device,
                    centring,
                    spring: None,
                    shakes: None,
                    shaking: [0.0; 2],
                };
                f.keep();
                Some(f)
            }
        }

        /// Make sure the effects play: the device acquired (lost when the window left the
        /// front), the effects made (they need the device acquired) and started.
        pub fn keep(&mut self) {
            unsafe {
                let playing = |e: &IDirectInputEffect| {
                    let mut status = 0;
                    e.GetEffectStatus(&mut status).is_ok() && status & DIEGES_PLAYING != 0
                };
                let spring_ok = self.centring == 0.0 || self.spring.as_ref().is_some_and(playing);
                let shakes_ok = self.shakes.as_ref().is_some_and(|s| s.iter().all(playing));
                if spring_ok && shakes_ok {
                    return;
                }
                if self.device.Acquire().is_err() {
                    // not in front: again later
                    return;
                }
                if self.spring.is_none() && self.centring > 0.0 {
                    self.spring = self.spring();
                }
                if self.shakes.is_none() {
                    self.shakes = self.shakes();
                }
                for e in self.spring.iter().chain(self.shakes.iter().flatten()) {
                    let _ = e.Start(1, 0);
                }
            }
        }

        fn create(&self, kind: &GUID, mut fx: DIEFFECT, what: &str) -> Option<IDirectInputEffect> {
            let mut effect = None;
            unsafe { self.device.CreateEffect(kind, &mut fx, &mut effect, None) }
                .map_err(|e| log!("warn: wheel force: {what}: {e}"))
                .ok()?;
            effect
        }

        fn spring(&self) -> Option<IDirectInputEffect> {
            let k = (self.centring * FULL as f32) as i32;
            let mut condition = DICONDITION {
                lOffset: 0,
                lPositiveCoefficient: k,
                lNegativeCoefficient: k,
                dwPositiveSaturation: FULL,
                dwNegativeSaturation: FULL,
                lDeadBand: 0,
            };
            self.create(&GUID_Spring, effect(&mut condition), "spring")
        }

        fn shakes(&self) -> Option<[IDirectInputEffect; 2]> {
            let make = |k: usize| {
                let mut p = periodic(PERIODS[k], self.shaking[k]);
                self.create(&GUID_Sine, effect(&mut p), "shake")
            };
            Some([make(0)?, make(1)?])
        }

        /// The shakes at `levels` (0...1; set only as they change).
        pub fn shake(&mut self, levels: [f32; 2]) {
            let Some(shakes) = &self.shakes else {
                return;
            };
            for (k, e) in shakes.iter().enumerate() {
                let changed = (levels[k] - self.shaking[k]).abs() > 0.01;
                if changed || (levels[k] == 0.0) != (self.shaking[k] == 0.0) {
                    self.shaking[k] = levels[k];
                    let mut p = periodic(PERIODS[k], levels[k]);
                    let mut fx = effect(&mut p);
                    let _ = unsafe { e.SetParameters(&mut fx, DIEP_TYPESPECIFICPARAMS) };
                }
            }
        }
    }

    impl Drop for Force {
        fn drop(&mut self) {
            unsafe {
                for e in self.spring.take().into_iter().chain(self.shakes.take().into_iter().flatten()) {
                    let _ = e.Stop();
                    let _ = e.Unload();
                }
                let _ = self.device.Unacquire();
            }
        }
    }
}

#[cfg(target_os = "linux")]
mod imp {
    //! evdev: the wheel's event device (vendor and product as gilrs saw them). The centring is
    //! its autocentre (EV_FF FF_AUTOCENTER, 0...0xffff), the shakes one constant force turned
    //! from side to side here (Linux' Logitech driver knows neither springs nor periodic
    //! effects, only these two). Put back to 0 when dropped.

    use super::{PERIODS, log};
    use std::fs::{File, OpenOptions};
    use std::io::Write;
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::OpenOptionsExt;
    use std::time::Instant;

    const EV_FF: u16 = 0x15;
    const FF_CONSTANT: u16 = 0x52;
    const FF_AUTOCENTER: u16 = 0x61;
    /// A force's direction: to the side (the level's sign says which).
    const SIDEWAYS: u16 = 0x4000;

    /// ioctl number `_IOC(dir, 'E', nr, size)`.
    const fn ioc(dir: u32, nr: u32, size: usize) -> u32 {
        dir << 30 | (size as u32) << 16 | (b'E' as u32) << 8 | nr
    }
    const EVIOCGID: u32 = ioc(2, 0x02, size_of::<libc::input_id>());
    /// EVIOCGBIT(EV_FF, 16): the force feedback kinds the device knows (128 bits).
    const EVIOCGBIT_FF: u32 = ioc(2, 0x20 + EV_FF as u32, 16);
    const EVIOCSFF: u32 = ioc(1, 0x80, size_of::<libc::ff_effect>());

    pub struct Force {
        file: File,
        autocentre: bool,
        /// The constant force's id (None: the device has none).
        constant: Option<i16>,
        /// The level set last (to send only changes).
        level: i16,
        since: Instant,
    }

    pub fn ready() -> bool {
        true
    }

    impl Force {
        pub fn new(vendor: u16, product: u16, centring: f32) -> Option<Force> {
            let mut found = None;
            for e in std::fs::read_dir("/dev/input").ok()?.flatten() {
                if !e.file_name().to_string_lossy().starts_with("event") {
                    continue;
                }
                let Ok(file) = OpenOptions::new()
                    .read(true)
                    .write(true)
                    .custom_flags(libc::O_NONBLOCK)
                    .open(e.path())
                else {
                    continue;
                };
                let mut id: libc::input_id = unsafe { std::mem::zeroed() };
                let mut bits = [0u8; 16];
                let fd = file.as_raw_fd();
                let ok = unsafe {
                    libc::ioctl(fd, EVIOCGID as _, &mut id) >= 0
                        && libc::ioctl(fd, EVIOCGBIT_FF as _, bits.as_mut_ptr()) >= 0
                };
                if ok && id.vendor == vendor && id.product == product {
                    let has = |k: u16| bits[k as usize / 8] >> (k % 8) & 1 != 0;
                    found = Some((file, has(FF_AUTOCENTER), has(FF_CONSTANT)));
                    break;
                }
            }
            let Some((file, autocentre, constant)) = found else {
                log!("warn: wheel force: no event device of it to write to");
                return None;
            };
            if centring > 0.0 && !autocentre {
                log!("warn: wheel force: it has no autocentre");
            }
            // the centring Off: the wheel's own autocentre is left alone
            let autocentre = autocentre && centring > 0.0;
            let mut f = Force {
                file,
                autocentre,
                constant: None,
                level: 0,
                since: Instant::now(),
            };
            if autocentre {
                f.send(FF_AUTOCENTER, (centring * 65535.0) as i32)?;
            }
            if constant {
                f.constant = f.upload(None, 0);
                if let Some(id) = f.constant {
                    f.send(id as u16, 1)?;
                } else {
                    log!("warn: wheel force: no constant force");
                }
            } else {
                log!("warn: wheel force: it has no constant force (no effects)");
            }
            Some(f)
        }

        /// Write an EV_FF event: `code` (an effect's id, or FF_AUTOCENTER) at `value`.
        fn send(&mut self, code: u16, value: i32) -> Option<()> {
            let mut ev: libc::input_event = unsafe { std::mem::zeroed() };
            ev.type_ = EV_FF;
            ev.code = code;
            ev.value = value;
            let bytes = unsafe {
                std::slice::from_raw_parts(
                    &ev as *const _ as *const u8,
                    size_of::<libc::input_event>(),
                )
            };
            self.file
                .write_all(bytes)
                .map_err(|e| log!("warn: wheel force: {e}"))
                .ok()
        }

        /// Upload the constant force at `level` (as effect `id`, None: a new one); its id.
        fn upload(&mut self, id: Option<i16>, level: i16) -> Option<i16> {
            let mut fx: libc::ff_effect = unsafe { std::mem::zeroed() };
            fx.type_ = FF_CONSTANT;
            fx.id = id.unwrap_or(-1);
            fx.direction = SIDEWAYS;
            // endless (length 0); the union's constant force: its level first
            let c = &raw mut fx.u as *mut libc::ff_constant_effect;
            unsafe { (*c).level = level };
            let r = unsafe { libc::ioctl(self.file.as_raw_fd(), EVIOCSFF as _, &mut fx) };
            (r >= 0).then_some(fx.id)
        }

        /// Nothing to look after: the effects stay set.
        pub fn keep(&mut self) {}

        /// The shakes at `levels` (0...1): each a square wave of its period, added.
        pub fn shake(&mut self, levels: [f32; 2]) {
            let Some(id) = self.constant else {
                return;
            };
            let t = self.since.elapsed();
            let v: f32 = (0..2)
                .map(|k| {
                    let half = (t.as_micros() / (PERIODS[k].as_micros() / 2)) % 2;
                    if half == 0 { levels[k] } else { -levels[k] }
                })
                .sum();
            let level = (v.clamp(-1.0, 1.0) * 32767.0) as i16;
            if level != self.level {
                self.level = level;
                self.upload(Some(id), level);
            }
        }
    }

    impl Drop for Force {
        fn drop(&mut self) {
            if let Some(id) = self.constant {
                let _ = self.send(id as u16, 0);
            }
            if self.autocentre {
                let _ = self.send(FF_AUTOCENTER, 0);
            }
        }
    }
}

#[cfg(not(any(windows, target_os = "linux")))]
mod imp {
    pub struct Force;

    pub fn ready() -> bool {
        true
    }

    impl Force {
        pub fn new(_: u16, _: u16, _: f32) -> Option<Force> {
            None
        }

        pub fn keep(&mut self) {}

        pub fn shake(&mut self, _: [f32; 2]) {}
    }
}
