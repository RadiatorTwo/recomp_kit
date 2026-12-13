//! Vsync and the most pictures a second, two settings of the port's menu (`options::vsync`,
//! `options::max_fps`), and the pace that keeps to them (`pace`, at each buffer swap; a Glide
//! game from `GlideExt::before_shown`). For a game whose logic takes its time step from the
//! clock: one with a fixed logic rate draws pictures between its frames instead
//! (`tween::LogicClock`, GUIDE.md 8b).
//!
//! Saved in the game's key: `VSync` (on by default), `MaxFps` (pictures a second, 0 unlimited,
//! `DISPLAY` the display's refresh rate, the default).

use super::advapi32;
use super::setting::Setting;
use super::tween::Pacer;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

static VSYNC: Setting = Setting::new("VSync", "VSYNC", true);

/// Pictures change at the display's refresh (no tearing).
pub fn vsync() -> bool {
    VSYNC.get()
}

pub fn set_vsync(on: bool) {
    VSYNC.set(on)
}

static DISPLAY_PACE: Setting = Setting::new("DisplayPace", "DISPLAY_PACE", true);

/// With vsync each swap waits for its refresh and the pictures keep to the refreshes the swaps
/// show (`gl::swap_grid`) where the compositor's are another display's. Off: the pictures by
/// our clock alone there, a picture now and then a refresh early or late (a periodic stutter).
pub fn display_pace() -> bool {
    DISPLAY_PACE.get()
}

pub fn set_display_pace(on: bool) {
    DISPLAY_PACE.set(on)
}

/// `MaxFps` for the display's refresh rate: as many pictures a second as the display the window
/// is on shows (also without vsync), the default.
pub const DISPLAY: u32 = 1;

/// The menu's choices for the most pictures a second: `DISPLAY`, numbers, 0 unlimited (with
/// vsync: the display's refresh).
pub const CHOICES: [u32; 11] = [DISPLAY, 30, 60, 75, 90, 120, 144, 165, 240, 360, 0];

/// The setting `MaxFps`, `u32::MAX` until read.
static MAX_FPS: AtomicU32 = AtomicU32::new(u32::MAX);

/// The setting: the most pictures a second, `DISPLAY` the display's refresh rate, 0 unlimited.
pub fn max_fps() -> u32 {
    let v = MAX_FPS.load(Ordering::Relaxed);
    if v != u32::MAX {
        return v;
    }
    let v = advapi32::value("", "MaxFps")
        .and_then(|(_, d)| Some(u32::from_le_bytes(d.get(..4)?.try_into().ok()?)))
        .filter(|v| CHOICES.contains(v))
        .unwrap_or(DISPLAY);
    MAX_FPS.store(v, Ordering::Relaxed);
    v
}

pub fn set_max_fps(v: u32) {
    MAX_FPS.store(v, Ordering::Relaxed);
    advapi32::set_value("", "MaxFps", 4, &v.to_le_bytes());
}

/// The shortest time between two pictures the setting allows (zero: unlimited; `DISPLAY` while
/// the display's rate is not known yet).
pub fn min_period() -> Duration {
    match max_fps() {
        0 => Duration::ZERO,
        DISPLAY => super::window::refresh_hz()
            .map_or(Duration::ZERO, |hz| Duration::from_secs_f64(1.0 / hz)),
        f => Duration::from_secs(1) / f,
    }
}

/// At a buffer swap: vsync set as chosen, and the wait for this picture's turn, at least
/// `shortest` after the last (a game whose time step has a smallest unit: POD's whole
/// milliseconds). With vsync the turns keep to the display's refreshes, a picture every n
/// refreshes (unlimited: every refresh); without, they come at the limit.
pub fn pace(pacer: &Pacer, shortest: Duration) {
    let min = min_period().max(shortest);
    if !vsync() {
        super::gl::set_vsync(false);
        return pacer.pace(min);
    }
    super::gl::set_vsync(true);
    // the window's display's refreshes: the compositor's (only for the main display) or as
    // the swaps show them; else its rate alone
    let refresh =
        super::window::vblank().or_else(|| display_pace().then(super::gl::swap_grid).flatten());
    let every = refresh
        .map(|(_, every)| every)
        .or_else(|| super::window::refresh_hz().map(|hz| Duration::from_secs_f64(1.0 / hz)));
    let period = match every {
        // the fewest refreshes not shorter than the limit's period (a little shorter is fine:
        // 60 fps on a 60.01 Hz display)
        Some(every) if !every.is_zero() => {
            every * (min.div_duration_f64(every) - 0.02).ceil().max(1.0) as u32
        }
        _ => min,
    };
    pacer.pace_on(period, refresh);
}
