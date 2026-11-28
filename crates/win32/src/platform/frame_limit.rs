//! Vsync and the most pictures a second, two settings of the port's menu (`options::vsync`,
//! `options::max_fps`), and the pace that keeps to them (`pace`, at each buffer swap; a Glide
//! game from `GlideExt::before_shown`). For a game whose logic takes its time step from the
//! clock: one with a fixed logic rate draws pictures between its frames instead
//! (`tween::LogicClock`, GUIDE.md 8b).
//!
//! Saved in the game's key: `VSync` (on by default), `MaxFps` (pictures a second, 0 unlimited,
//! the default).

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

/// The menu's choices for the most pictures a second; 0 unlimited (with vsync: the display's
/// refresh).
pub const CHOICES: [u32; 10] = [30, 60, 75, 90, 120, 144, 165, 240, 360, 0];

/// The setting `MaxFps`, `u32::MAX` until read.
static MAX_FPS: AtomicU32 = AtomicU32::new(u32::MAX);

/// The most pictures a second, 0 unlimited.
pub fn max_fps() -> u32 {
    let v = MAX_FPS.load(Ordering::Relaxed);
    if v != u32::MAX {
        return v;
    }
    let v = advapi32::value("", "MaxFps")
        .and_then(|(_, d)| Some(u32::from_le_bytes(d.get(..4)?.try_into().ok()?)))
        .filter(|v| CHOICES.contains(v))
        .unwrap_or(0);
    MAX_FPS.store(v, Ordering::Relaxed);
    v
}

pub fn set_max_fps(v: u32) {
    MAX_FPS.store(v, Ordering::Relaxed);
    advapi32::set_value("", "MaxFps", 4, &v.to_le_bytes());
}

/// The shortest time between two pictures the setting allows (zero: unlimited).
pub fn min_period() -> Duration {
    match max_fps() {
        0 => Duration::ZERO,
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
    let refresh = super::window::vblank();
    let period = match refresh {
        // the fewest refreshes not shorter than the limit's period (a little shorter is fine:
        // 60 fps on a 60.01 Hz display)
        Some((_, every)) if !every.is_zero() => {
            every * (min.div_duration_f64(every) - 0.02).ceil().max(1.0) as u32
        }
        _ => min,
    };
    pacer.pace_on(period, refresh);
}
