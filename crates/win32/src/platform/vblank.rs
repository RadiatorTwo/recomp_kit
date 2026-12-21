//! The refreshes of the display the window is on, from the display itself: a thread waits for
//! its vertical blanks (`D3DKMTWaitForVerticalBlankEvent`, any display, not only the main one)
//! and keeps a grid of them (`Grid`), numbered. The pace of the pictures (`tween::Pacer`) and
//! the time each picture is shown at count on it.
//!
//! Never from the ends of the swaps: a swap waits for a refresh only when another is still
//! pending, so at 120 pictures a second on 240 Hz they fell anywhere, the grid was lost and
//! found again every 30 swaps and the pace changed with it (POD's issue #22: 101 pictures a
//! second, 8.3 and 12.3 ms apart). Nor from the compositor: its times are the main display's,
//! and half a refresh off while the pictures go straight to the display.
//!
//! No grid (`grid` None): not Windows, the display's rate unknown, or a variable refresh
//! (G-Sync, FreeSync), whose blanks follow the pictures.

#![cfg_attr(not(windows), allow(dead_code))]

use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Blanks on the grid (less those off it) before it is used.
const GOOD: u32 = 30;

/// Refreshes at even times, numbered: number `n` was at `at`, `every` seconds apart.
#[derive(Clone, Copy, Debug)]
pub struct Grid {
    at: Instant,
    n: i64,
    every: f64,
    good: u32,
    locked: bool,
}

impl Grid {
    fn new(at: Instant, n: i64, every: f64) -> Grid {
        Grid {
            at,
            n,
            every,
            good: 0,
            locked: false,
        }
    }

    /// A display with refreshes `every` apart from `at` on.
    #[cfg(test)]
    pub fn steady(at: Instant, every: Duration) -> Grid {
        Grid::new(at, 0, every.as_secs_f64())
    }

    /// The time between two refreshes.
    pub fn every(&self) -> Duration {
        Duration::from_secs_f64(self.every)
    }

    /// Where `t` is, in refreshes: 7.5 is halfway from number 7 to number 8.
    pub fn position(&self, t: Instant) -> f64 {
        let d = if t >= self.at {
            (t - self.at).as_secs_f64()
        } else {
            -(self.at - t).as_secs_f64()
        };
        self.n as f64 + d / self.every
    }

    /// When position `p` is.
    pub fn time(&self, p: f64) -> Instant {
        let d = (p - self.n as f64) * self.every;
        let by = Duration::from_secs_f64(d.abs());
        if d >= 0.0 {
            self.at + by
        } else {
            self.at.checked_sub(by).unwrap_or(self.at)
        }
    }

    /// A blank was seen at `t` on a display said to have `nominal` seconds a refresh (Windows
    /// says 59 Hz for 59.94): the grid moves a little towards it, one off it counts against it.
    fn note(&mut self, t: Instant, nominal: f64) {
        let p = self.position(t);
        let k = p.round();
        let off = p - k;
        let steps = k - self.n as f64;
        if steps < 1.0 && off.abs() < 0.25 {
            // the same blank again (some drivers wake twice)
            return;
        }
        if off.abs() < 0.25 && (self.every / nominal - 1.0).abs() < 0.03 {
            self.at = self.time(k + 0.1 * off);
            self.n = k as i64;
            self.every += 0.01 * off * self.every / steps;
            self.good = (self.good + 1).min(4 * GOOD);
            self.locked |= self.good >= GOOD;
            return;
        }
        self.good = self.good.saturating_sub(1);
        if self.good == 0 {
            // (the numbers go on)
            *self = Grid::new(t, k as i64 + 1, nominal);
        }
    }
}

struct State {
    grid: Option<Grid>,
    /// `grid` was last asked for: the thread waits for blanks only while it is
    asked: Option<Instant>,
    running: bool,
}

static STATE: Mutex<State> = Mutex::new(State {
    grid: None,
    asked: None,
    running: false,
});

/// The refreshes of the window's display (None: see above, or too few seen yet).
pub fn grid() -> Option<Grid> {
    let now = Instant::now();
    let mut s = STATE.lock().unwrap();
    s.asked = Some(now);
    if cfg!(windows) && !s.running {
        s.running = true;
        #[cfg(windows)]
        std::thread::Builder::new()
            .name("vblank".into())
            .spawn(watch)
            .expect("vblank thread");
    }
    s.grid
        .filter(|g| g.locked && now.saturating_duration_since(g.at) < Duration::from_millis(200))
}

#[cfg(windows)]
mod d3dkmt {
    #[repr(C)]
    pub struct OpenAdapter {
        pub name: [u16; 32],
        pub adapter: u32,
        pub luid: [u32; 2],
        pub source: u32,
    }
    #[repr(C)]
    pub struct WaitBlank {
        pub adapter: u32,
        pub device: u32,
        pub source: u32,
    }
    #[link(name = "gdi32")]
    unsafe extern "system" {
        pub fn D3DKMTOpenAdapterFromGdiDisplayName(o: *mut OpenAdapter) -> i32;
        pub fn D3DKMTWaitForVerticalBlankEvent(w: *const WaitBlank) -> i32;
        pub fn D3DKMTCloseAdapter(adapter: *const u32) -> i32;
    }
}

/// The thread: the blanks of the window's display while somebody asks, ends a second after.
#[cfg(windows)]
fn watch() {
    use d3dkmt::*;
    use windows_sys::Win32::System::Threading::{
        GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_TIME_CRITICAL,
    };
    // (it only sleeps and notes the time: a late wake is a blank seen late)
    unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_TIME_CRITICAL) };
    let mut open: Option<(String, WaitBlank)> = None;
    let close = |o: &mut Option<(String, WaitBlank)>| {
        if let Some((_, w)) = o.take() {
            unsafe { D3DKMTCloseAdapter(&w.adapter) };
        }
    };
    loop {
        {
            let mut s = STATE.lock().unwrap();
            if s.asked.is_none_or(|t| t.elapsed() > Duration::from_secs(1)) {
                s.grid = None;
                s.running = false;
                close(&mut open);
                return;
            }
        }
        let shown = super::window::display_name().zip(super::window::refresh_hz());
        if open.as_ref().map(|(n, _)| n) != shown.as_ref().map(|(n, _)| n) {
            // the window is on another display
            close(&mut open);
            STATE.lock().unwrap().grid = None;
            if let Some((name, _)) = &shown {
                let mut o: OpenAdapter = unsafe { std::mem::zeroed() };
                for (to, c) in o.name[..31].iter_mut().zip(name.encode_utf16()) {
                    *to = c;
                }
                if unsafe { D3DKMTOpenAdapterFromGdiDisplayName(&mut o) } == 0 {
                    let w = WaitBlank {
                        adapter: o.adapter,
                        device: 0,
                        source: o.source,
                    };
                    open = Some((name.clone(), w));
                }
            }
        }
        let (Some((_, w)), Some((_, hz))) = (&open, shown) else {
            std::thread::sleep(Duration::from_millis(100));
            continue;
        };
        if unsafe { D3DKMTWaitForVerticalBlankEvent(w) } != 0 {
            // the display is off, or its mode changed: opened again
            close(&mut open);
            STATE.lock().unwrap().grid = None;
            std::thread::sleep(Duration::from_millis(100));
            continue;
        }
        let t = Instant::now();
        let mut s = STATE.lock().unwrap();
        match s.grid.as_mut() {
            Some(g) => g.note(t, 1.0 / hz),
            None => s.grid = Some(Grid::new(t, 0, 1.0 / hz)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(start: Instant, s: f64) -> Instant {
        start + Duration::from_secs_f64(s)
    }

    #[test]
    fn keeps_to_the_display() {
        // 59.94 Hz called 59, blanks seen up to 0.3 ms late, some twice, some missed
        let start = Instant::now();
        let every = 1.0 / 59.94;
        let mut g = Grid::new(start, 0, 1.0 / 59.0);
        for k in 1..1200 {
            if k % 97 == 0 {
                continue;
            }
            let late = (k * 7 % 13) as f64 * 0.000_025;
            g.note(at(start, k as f64 * every + late), 1.0 / 59.0);
            if k % 5 == 0 {
                g.note(at(start, k as f64 * every + late + 0.0004), 1.0 / 59.0);
            }
        }
        assert!(g.locked);
        assert!((1.0 / g.every - 59.94).abs() < 0.05, "{}", 1.0 / g.every);
        let p = g.position(at(start, 1300.0 * every));
        assert!((p - 1300.0).abs() < 0.05, "{p}");
        let t = g.time(p);
        assert!(g.position(t) - p < 1e-6);
    }

    #[test]
    fn no_grid_of_a_variable_refresh() {
        // the blanks follow pictures of uneven length
        let start = Instant::now();
        let mut g = Grid::new(start, 0, 1.0 / 144.0);
        let mut t = 0.0;
        for k in 0..2000u32 {
            t += (7.0 + (k * 7919 % 100) as f64 * 0.05) / 1000.0;
            g.note(at(start, t), 1.0 / 144.0);
            assert!(!g.locked, "{k}");
        }
    }
}
