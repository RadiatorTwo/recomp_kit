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

/// The time between two pictures on a display with a refresh `every`: the limit's (`limit`, zero
/// unlimited) and no less than `shortest`.
///
/// `shortest` in whole refreshes: a picture every refresh now, every second one then is uneven.
/// The limit too while that keeps near it (75 on 144 Hz: 72); else its own time, each picture at
/// the refresh next to its turn. (Always whole, 144 on 480 Hz was 120, on 165 Hz 82. A picture
/// shows the game at the time it is shown, so refreshes of 3, 3 and 4 move evenly.)
fn period_on(limit: Duration, shortest: Duration, every: Duration) -> Duration {
    let whole = |d: Duration| every * (d.div_duration_f64(every) - 0.02).ceil().max(1.0) as u32;
    let limited = whole(limit);
    let limited = if limited.div_duration_f64(limit.max(every)) > 1.05 {
        limit.max(every)
    } else {
        limited
    };
    limited.max(whole(shortest))
}

/// The time between two pictures as `pace` keeps it (zero: unlimited).
pub fn period(shortest: Duration) -> Duration {
    let limit = min_period();
    match super::window::refresh_hz() {
        Some(hz) if vsync() => period_on(limit, shortest, Duration::from_secs_f64(1.0 / hz)),
        _ => limit.max(shortest),
    }
}

/// Refreshes shorter than this may have a picture ready ahead (`gl::set_queue`: a refresh of
/// delay, below 100 Hz more than 10 ms).
const QUEUE_BELOW: Duration = Duration::from_millis(10);

/// At a buffer swap: vsync set as chosen, and the wait for this picture's turn, at least
/// `shortest` after the last (a game whose time step has a smallest unit: POD's whole
/// milliseconds). With vsync each picture has a refresh of the display it is shown at
/// (`vblank::grid`); without, or where the refreshes are not known, they come by the clock.
pub fn pace(pacer: &Pacer, shortest: Duration) {
    super::gl::set_vsync(vsync());
    let period = period(shortest);
    if !vsync() {
        return pacer.pace(period);
    }
    // the picture before is on its way to the display: with one each refresh its swap paces
    super::window::present_wait();
    let every = super::window::refresh_hz().map(|hz| Duration::from_secs_f64(1.0 / hz));
    let each = every.is_some_and(|e| period.div_duration_f64(e) < 1.02);
    let filled = super::window::fills_display();
    let queue = each && filled && every.is_some_and(|e| e < QUEUE_BELOW);
    super::gl::set_queue(queue);
    match super::vblank::grid() {
        Some(g) => pacer.pace_on(period.div_duration_f64(g.every()), &g, each && filled, queue),
        // a variable refresh, or not Windows: the swap holds back what is too fast
        None if each => pacer.follow(period),
        None => pacer.pace(period),
    }
}

/// Whether a logic of `fps` frames a second runs a frame each refresh of the display instead of
/// by the clock, no pictures between: vsync on a display of about that rate (2.5 %; a 59.94 Hz
/// display may say 59). 60 Hz logic by our clock beside a 59.94 Hz TV's showed a picture now
/// twice, now not at all. The game runs as fast as the display (59.94 Hz: 0.1 % slower).
///
/// While true: `LogicClock::step` in place of `LogicClock::frame`, each picture the newest frame
/// as it is (no `alpha`), `pace_locked` at the buffer swap in place of `pace`.
pub fn locked(fps: f64) -> bool {
    vsync() && super::window::refresh_hz().is_some_and(|hz| near(hz, fps))
}

fn near(hz: f64, fps: f64) -> bool {
    (hz / fps - 1.0).abs() <= 0.025
}

/// At a buffer swap while `locked`: the swap paces. The clock only holds the game back (2 %
/// above the display's rate) if the driver ignores vsync.
pub fn pace_locked(pacer: &Pacer) {
    super::gl::set_queue(false);
    super::gl::set_vsync(true);
    let hz = super::window::refresh_hz().unwrap_or(60.0);
    pacer.pace(Duration::from_secs_f64(1.0 / (hz * 1.02)));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn displays_near_the_logic() {
        for hz in [59.0, 59.94, 60.0, 61.0] {
            assert!(near(hz, 60.0), "{hz}");
        }
        for hz in [50.0, 75.0, 120.0] {
            assert!(!near(hz, 60.0), "{hz}");
        }
    }

    #[test]
    fn limit_on_a_display() {
        let fps = |limit: f64, shortest_ms: f64, hz: f64| {
            let d = |fps: f64| {
                if fps == 0.0 {
                    Duration::ZERO
                } else {
                    Duration::from_secs_f64(1.0 / fps)
                }
            };
            let shortest = Duration::from_secs_f64(shortest_ms / 1000.0);
            (1.0 / period_on(d(limit), shortest, d(hz)).as_secs_f64()).round()
        };
        // not a whole number of refreshes: the limit all the same
        assert_eq!(fps(144.0, 0.0, 480.0), 144.0);
        assert_eq!(fps(144.0, 0.0, 165.0), 144.0);
        assert_eq!(fps(120.0, 0.0, 144.0), 120.0);
        // whole, or nearly
        assert_eq!(fps(240.0, 0.0, 480.0), 240.0);
        assert_eq!(fps(60.0, 0.0, 59.94), 60.0);
        assert_eq!(fps(75.0, 0.0, 144.0), 72.0);
        // unlimited, or above the display: every refresh (`DISPLAY`: its rate)
        assert_eq!(fps(165.0, 0.0, 165.0), 165.0);
        assert_eq!(fps(0.0, 0.0, 480.0), 480.0);
        assert_eq!(fps(144.0, 0.0, 60.0), 60.0);
        // pictures that take longer than a refresh: every second one
        assert_eq!(fps(0.0, 2.4, 480.0), 240.0);
        assert_eq!(fps(360.0, 2.4, 480.0), 240.0);
    }
}
