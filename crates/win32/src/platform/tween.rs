//! Pictures between a game's logic frames: the frame rate of the display, the game's logic at
//! the rate it was made for. Taken from Nuclear Strike (`pictures.rs`, `frames.rs`) and Future
//! Cop (`fps.rs`); GUIDE.md "Bildrate" says how a port puts it together.
//!
//! Never shorten a game's logic frame: logic that counts frames, or takes whole frames from a
//! time step (`dt >> 8`, `dt / step` with the rest dropped), breaks above the rate it was made
//! for (explosions that never end, an autopilot that never moves). Instead:
//!
//! - [`LogicClock`]: the game's loop calls [`LogicClock::frame`] at the start of each logic
//!   frame (a hook of its clock read or frame wait). It draws pictures while the frame is not
//!   yet due, then waits (the turn handed over), and gives the frame's time on a steady grid.
//! - Every picture, the frame's own drawing too, shows the game a little more than a frame
//!   late, between the last two logic frames ([`LogicClock::alpha`]): what moves (objects, the
//!   camera) is put where it was at that time while it is drawn ([`Hist`], [`lerp`],
//!   [`lerp_angle`], [`mix_rotation`]) and put back after.
//! - A picture runs only the drawing part of the game's loop. What drawing changes besides the
//!   picture must be put back ([`Statics`]: the game's static data, with exceptions such as a
//!   memory manager's lists whose records live elsewhere); while it draws, no other guest
//!   thread may run ([`super::hold_turn`]), or their changes are undone too.
//! - Drawing code that prepares the next frame's data as it draws (a terrain renderer with two
//!   buffers) must draw pictures from the data as it was before the frame's own drawing.

use super::mem;
use super::vblank::Grid;
use recomp::rt::{Cpu, EAX, EBX, ECX, EDX};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

// ---- the logic's clock --------------------------------------------------------------------------

/// The logic's frames at a fixed rate from a start.
pub struct LogicClock {
    /// nanoseconds a frame
    frame_ns: u64,
    /// (start, frames since)
    state: Mutex<Option<(Instant, u64)>>,
}

impl LogicClock {
    pub const fn new(fps: u32) -> Self {
        LogicClock {
            frame_ns: 1_000_000_000 / fps as u64,
            state: Mutex::new(None),
        }
    }

    pub fn frame_time(&self) -> Duration {
        Duration::from_nanos(self.frame_ns)
    }

    /// Out of the loop (a menu): the next `frame` starts anew.
    pub fn reset(&self) {
        *self.state.lock().unwrap() = None;
    }

    /// The newest logic frame: the time it was due, and its number.
    pub fn newest(&self) -> Option<(Instant, u64)> {
        let s = *self.state.lock().unwrap();
        s.map(|(start, n)| (start + Duration::from_nanos(self.frame_ns * n), n))
    }

    /// At the start of a logic frame: pictures (`picture`) while one drawn now is shown before
    /// the frame is due, then the wait (the turn handed over). `pacer` paces the pictures (its
    /// `pace` at each buffer swap) at `period` (zero: unlimited). Returns the frame's number
    /// and its time since the first frame: a whole number of frames (a computer too slow for
    /// the rate runs fewer frames, each a whole number of frames long).
    ///
    /// A picture drawn now is shown at the swap after the one pending (`Pacer::next_shown`):
    /// one whose swap came after the frame is due showed the game later than the newest logic
    /// frame and was drawn at the newest frame's places instead (Nuclear Strike at 120 Hz:
    /// steps of 0.69 and 0.31 frame alternating, a double image). Such a swap gets the new
    /// frame instead: the logic runs at once, up to a period before it is due (its clock does
    /// not change). A swap shown before the frame is due still gets a picture: given the new
    /// frame, it showed the game earlier than `alpha` can (cut to 0), and the steps were uneven
    /// (Recoil at 120 Hz: 1.80 and 1.54 degrees a picture alternating, 1.67 now).
    ///
    /// `swaps_first`: `picture` and the frame's own drawing swap first (show the one before) and
    /// draw after, so what they draw is shown a period after `Pacer::next_shown` at the check
    /// (GUIDE 8b, point 16). Checked with the pending swap's time, the frame's own drawing was
    /// shown up to two periods after the frame was due: more than a frame after it above the
    /// logic's rate, where there is nothing newer to show yet, so it stood at the newest frame
    /// (POD's issue #22 at 120 pictures and 90 frames: steps of 0.75, 0.41, 1.0 and 0.84 frame).
    pub fn frame(
        &self,
        mut picture: impl FnMut(),
        pacer: &Pacer,
        period: Duration,
        swaps_first: bool,
    ) -> (u64, Duration) {
        let lead = if swaps_first { period } else { Duration::ZERO };
        let frame = self.frame_time();
        let due = {
            let mut s = self.state.lock().unwrap();
            match *s {
                None => {
                    *s = Some((Instant::now(), 0));
                    return (0, Duration::ZERO);
                }
                Some((start, n)) => start + frame * (n + 1) as u32,
            }
        };
        // up to 64 pictures a logic frame (the time due ends them first). (Paced it was 16: a
        // 30 Hz game at 480 Hz with pictures of 2 ms has room for 16.7, the 17th was left out
        // and the logic frame's start had 7 ms without a picture: Pandemonium!.)
        let most = 64;
        let period = if period.is_zero() { frame / 4 } else { period };
        for _ in 0..most {
            if pacer.next_shown() + lead >= due {
                break;
            }
            picture();
        }
        // (with a picture kept ready the next is shown a refresh later: a wait up to one period
        // before the frame is due emptied the queue at every logic frame)
        // Half a period more: the frame's own drawing has its turn up to that long before
        // (`Pacer::pace_on` waits halfway between two refreshes), and a frame that started
        // after it swapped late, some logic frames by 2.6 ms at 120 Hz (which ones depends on
        // where the clock started between two refreshes: other after each pause).
        let ahead = if pacer.ahead.load(Ordering::Relaxed) { 2 } else { 1 };
        let start = due.checked_sub(ahead * period + period / 2).unwrap_or(due);
        let now = Instant::now();
        if now < start {
            super::without_turn(|| std::thread::sleep(start - now));
        }
        let mut s = self.state.lock().unwrap();
        let (start, n) = s.as_mut().unwrap();
        *n += 1;
        let now = Instant::now();
        if now > due + frame {
            // behind: on to the frame of now
            *n = ((now - *start).as_nanos() / frame.as_nanos()) as u64;
        }
        (*n, Duration::from_nanos(self.frame_ns * *n))
    }

    /// A logic frame paced by the display instead (one each refresh, `frame_limit::locked`;
    /// `frame` not called): counted, and due now. Returns as `frame` does.
    pub fn step(&self) -> (u64, Duration) {
        let mut s = self.state.lock().unwrap();
        let n = s.map_or(0, |(_, n)| n + 1);
        let since = Duration::from_nanos(self.frame_ns * n);
        let now = Instant::now();
        *s = Some((now.checked_sub(since).unwrap_or(now), n));
        (n, since)
    }

    /// The fraction (in 1/256) of the way from the last logic frame's places to the newest
    /// at which a picture shown at `shown` is: a frame behind. None outside the loop.
    pub fn alpha(&self, shown: Instant) -> Option<u32> {
        let (due, _) = self.newest()?;
        let d = shown.saturating_duration_since(due).as_nanos() * 256 / self.frame_ns as u128;
        Some(d.min(256) as u32)
    }
}

/// The pace of the pictures, called at each buffer swap: by the clock (`pace`), on the display's
/// refreshes (`pace_on`) or as the swaps let it (`follow`). A sleep may last a millisecond longer
/// than asked: the last part before the due time is spun (Nuclear Strike at 240 fps: pictures 3.7
/// to 4.7 ms apart with a sleep, ~4.2 with the spin).
pub struct Pacer {
    /// when the picture drawn after this swap is shown
    next: Mutex<Option<Instant>>,
    /// when that picture is swapped at the best (`next_swap`)
    swap: Mutex<Option<Instant>>,
    turns: Mutex<Option<Turns>>,
    /// the driver keeps a picture ready: the next is shown up to two periods from now
    ahead: AtomicBool,
}

impl Pacer {
    pub const fn new() -> Self {
        Pacer {
            next: Mutex::new(None),
            swap: Mutex::new(None),
            turns: Mutex::new(None),
            ahead: AtomicBool::new(false),
        }
    }

    /// Wait for this swap's turn, the next `period` later (zero: unlimited, no wait).
    pub fn pace(&self, period: Duration) {
        *self.turns.lock().unwrap() = None;
        self.ahead.store(false, Ordering::Relaxed);
        if period.is_zero() {
            *self.next.lock().unwrap() = None;
            *self.swap.lock().unwrap() = None;
            return;
        }
        let mut next = self.next.lock().unwrap();
        let (at, then) = clock_turn(*next, Instant::now(), period);
        *next = Some(then);
        drop(next);
        *self.swap.lock().unwrap() = Some(then);
        sleep_until(at);
    }

    /// The swaps pace (one picture each refresh, the refreshes not known): no wait here, the
    /// next picture `period` after this one, the times drawn towards the swaps' own.
    pub fn follow(&self, period: Duration) {
        *self.turns.lock().unwrap() = None;
        self.ahead.store(false, Ordering::Relaxed);
        let now = Instant::now();
        let mut next = self.next.lock().unwrap();
        let at = match *next {
            Some(t) if t > now && t - now < 2 * period => t - (t - now) / 8,
            Some(t) if t <= now && now - t < 2 * period => t + (now - t) / 8,
            _ => now,
        };
        *next = Some(at + period);
        *self.swap.lock().unwrap() = *next;
    }

    /// Each picture has its refresh of the display (`grid`), `step` refreshes after the one
    /// before: this swap waits until only that refresh is ahead, and the next picture is shown
    /// at the next one's time. `queue`: the driver keeps one ready (`gl::set_queue`).
    pub fn pace_on(&self, step: f64, grid: &Grid, queue: bool) {
        self.ahead.store(queue, Ordering::Relaxed);
        let mut turns = self.turns.lock().unwrap();
        let now = grid.position(Instant::now());
        let (t, refresh) = Turns::next(*turns, now, step, queue);
        *turns = Some(t);
        // halfway from the refresh before: clear of both, a little early or late does not
        // matter (a compositor picks its picture up right after a refresh). With one kept ready
        // (`queue`) right after its turn's refresh, it is shown at the next. Also where the swap
        // itself waits (a picture each refresh in fullscreen): one held back by the driver comes
        // here after that time, and one the driver lets through must not run ahead. That was
        // left to the driver, and after a pause in POD's race it let them all through
        // (the wait for the swap before, 8.1 ms at 120 Hz until then, took 0.2 ms): nothing
        // paced, the pictures came with the logic's frames, 2, 8, 11 and 11 ms apart (POD's
        // issue #22).
        let wait = if queue { 0.1 } else { -0.5 };
        sleep_until(grid.time(refresh as f64 + wait));
        let next = t.after(step);
        let shown = next + queue as i64;
        *self.next.lock().unwrap() = Some(grid.time(shown as f64));
        // (where this swap's own wait ends, a turn on)
        let swap = next as f64 + wait;
        *self.swap.lock().unwrap() = Some(grid.time(swap));
    }

    /// When a picture drawn now is best swapped, or now: before `next_shown` (half a refresh on
    /// the display's refreshes, nearly a whole one with a picture kept ready). A port that waits before it
    /// draws a picture (with the turn handed over) begins it as long before this as it takes;
    /// begun that long before `next_shown`, every picture would miss its refresh.
    pub fn next_swap(&self) -> Instant {
        let now = Instant::now();
        self.swap
            .lock()
            .unwrap()
            .filter(|&t| t > now)
            .unwrap_or(now)
    }

    /// When a picture drawn now will be shown: at the next swap's turn, or now.
    pub fn next_shown(&self) -> Instant {
        let now = Instant::now();
        self.next
            .lock()
            .unwrap()
            .filter(|&t| t > now)
            .unwrap_or(now)
    }
}

impl Default for Pacer {
    fn default() -> Self {
        Self::new()
    }
}

/// The turn of the swap at `now` by the clock (not before it), and the next one `period` later.
/// The turns keep to the period on average: one that is late does not move the ones after it
/// (each a period after the last one shown, 120 pictures a second became 115). More than a
/// period behind they start again from now, without a burst to catch up.
fn clock_turn(next: Option<Instant>, now: Instant, period: Duration) -> (Instant, Instant) {
    let want = next.filter(|&t| t + period > now).unwrap_or(now);
    (want.max(now), want + period)
}

/// The refreshes the pictures are shown at.
#[derive(Clone, Copy, Debug)]
struct Turns {
    /// the last picture's refresh
    refresh: i64,
    /// where it was wanted: a step that is no whole number of refreshes keeps its average
    want: f64,
}

impl Turns {
    /// The refresh of the picture after this one.
    fn after(&self, step: f64) -> i64 {
        ((self.want + step).round() as i64).max(self.refresh + 1)
    }

    /// The turn of the picture shown now (position `now`), after `last`, and its refresh. One too
    /// late for its refresh gets the next it can make; with `queue` the one the driver kept ready
    /// is shown meanwhile, so it may be a refresh late.
    fn next(last: Option<Turns>, now: f64, step: f64, queue: bool) -> (Turns, i64) {
        // a tenth of a refresh to draw it into the window
        let soonest = (now + 0.1).floor() as i64 + 1 - queue as i64;
        let at = |refresh: i64| Turns {
            refresh,
            want: refresh as f64,
        };
        let t = match last {
            // (far ahead: the grid was counted anew)
            Some(l) if l.after(step) <= soonest + step.ceil() as i64 + 2 => {
                let refresh = l.after(step);
                let want = l.want + step;
                if refresh >= soonest {
                    Turns { refresh, want }
                } else if soonest as f64 - want < step {
                    // the turns after it stay where they were
                    Turns {
                        refresh: soonest,
                        want,
                    }
                } else {
                    at(soonest)
                }
            }
            _ => at(soonest),
        };
        (t, t.refresh)
    }
}

/// Wait until `t`: asleep up to 1.5 ms before it (the turn kept: call from host code or within
/// `without_turn` for long waits), the rest spun.
pub fn sleep_until(t: Instant) {
    const SPIN: Duration = Duration::from_micros(1500);
    let now = Instant::now();
    if t > now + SPIN {
        std::thread::sleep(t - now - SPIN);
    }
    while Instant::now() < t {
        std::hint::spin_loop();
    }
}

/// Something's values at the last two logic frames.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Hist<T> {
    pub frame: u64,
    pub cur: T,
    pub prev: Option<T>,
}

impl<T: Copy> Hist<T> {
    /// The value `v` at logic frame `f`, after `h` (None: first seen, or something new at the
    /// same address: no previous).
    pub fn note(h: Option<&Self>, f: u64, v: T) -> Self {
        match h {
            Some(h) if h.frame == f => Hist { cur: v, ..*h },
            Some(h) if h.frame + 1 == f => Hist {
                frame: f,
                cur: v,
                prev: Some(h.cur),
            },
            _ => Hist {
                frame: f,
                cur: v,
                prev: None,
            },
        }
    }
}

// ---- interpolation ------------------------------------------------------------------------------

/// `a` to `b` by `alpha` / 256.
pub fn lerp(a: i64, b: i64, alpha: u32) -> i64 {
    a + ((b - a) * alpha as i64 >> 8)
}

/// Angles of `bits` bits for a full turn, the short way round.
pub fn lerp_angle(a: u32, b: u32, alpha: u32, bits: u32) -> u32 {
    let full = 1i64 << bits;
    let d = ((b as i64 - a as i64 + full / 2) & (full - 1)) - full / 2;
    ((a as i64 + (d * alpha as i64 >> 8)) & (full - 1)) as u32
}

/// Whether a matrix is a rotation (rows of length 1 within `tol`).
pub fn is_rotation(m: &[f64; 9], tol: f64) -> bool {
    (0..3).all(|r| {
        ((m[3 * r] * m[3 * r] + m[3 * r + 1] * m[3 * r + 1] + m[3 * r + 2] * m[3 * r + 2]).sqrt()
            - 1.0)
            .abs()
            < tol
    })
}

/// A rotation matrix's quaternion (w, x, y, z).
pub fn quat(m: &[f64; 9]) -> [f64; 4] {
    let (t, q);
    if m[8] < 0.0 {
        if m[0] > m[4] {
            t = 1.0 + m[0] - m[4] - m[8];
            q = [m[7] - m[5], t, m[1] + m[3], m[6] + m[2]];
        } else {
            t = 1.0 - m[0] + m[4] - m[8];
            q = [m[2] - m[6], m[1] + m[3], t, m[5] + m[7]];
        }
    } else if m[0] < -m[4] {
        t = 1.0 - m[0] - m[4] + m[8];
        q = [m[3] - m[1], m[6] + m[2], m[5] + m[7], t];
    } else {
        t = 1.0 + m[0] + m[4] + m[8];
        q = [t, m[7] - m[5], m[2] - m[6], m[3] - m[1]];
    }
    let n = 0.5 / t.sqrt();
    q.map(|v| v * n)
}

/// A unit quaternion's rotation matrix.
pub fn from_quat(q: [f64; 4]) -> [f64; 9] {
    let [w, x, y, z] = q;
    [
        1.0 - 2.0 * (y * y + z * z),
        2.0 * (x * y - w * z),
        2.0 * (x * z + w * y),
        2.0 * (x * y + w * z),
        1.0 - 2.0 * (x * x + z * z),
        2.0 * (y * z - w * x),
        2.0 * (x * z - w * y),
        2.0 * (y * z + w * x),
        1.0 - 2.0 * (x * x + y * y),
    ]
}

/// The most a part may turn in a frame to be interpolated (cos of half the turn: 60°). A rotor
/// turns more: which way it turned cannot be told, element-wise mixing made it a fan.
const MAX_TURN_COS: f64 = 0.866;

/// A fixed-point 3x3 matrix (`one` = 1.0, e.g. 4096 for 4.12) at `alpha` / 256 between `a`
/// and `b`: rotations the short way (quaternions); scaled matrices (something growing)
/// element by element. None: it turned too far in a frame (take `b`).
pub fn mix_rotation(a: &[i16; 9], b: &[i16; 9], one: f64, alpha: u32) -> Option<[i16; 9]> {
    if a == b {
        return Some(*b);
    }
    let (ma, mb) = (a.map(|v| v as f64 / one), b.map(|v| v as f64 / one));
    if !(is_rotation(&ma, 0.02) && is_rotation(&mb, 0.02)) {
        return Some(std::array::from_fn(|k| {
            lerp(a[k] as i64, b[k] as i64, alpha) as i16
        }));
    }
    let (qa, mut qb) = (quat(&ma), quat(&mb));
    let mut dot: f64 = (0..4).map(|i| qa[i] * qb[i]).sum();
    if dot < 0.0 {
        qb = qb.map(|v| -v);
        dot = -dot;
    }
    if dot < MAX_TURN_COS {
        return None;
    }
    let t = alpha as f64 / 256.0;
    let q: [f64; 4] = std::array::from_fn(|i| qa[i] + (qb[i] - qa[i]) * t);
    let n = q.iter().map(|v| v * v).sum::<f64>().sqrt();
    let m = from_quat(q.map(|v| v / n));
    Some(m.map(|v| (v * one).round().clamp(-32768.0, 32767.0) as i16))
}

// ---- what drawing changes -----------------------------------------------------------------------

/// Guest memory put back after a picture: `range` except `left` (kept as the picture left it:
/// a memory manager's lists whose records are elsewhere; anything other threads may change).
///
/// Fast: one buffer is kept for all pictures (a new one of 625 KB each time came fresh from the
/// system: page faults and system calls), brought up to date at `save` by the pages written
/// since the last picture, and `restore` writes back only the pages the picture wrote (guest
/// memory has a write watch, `Memory::written`; copying all of it there and back was ~3% of
/// Nuclear Strike's game thread). The watch over a range is reset at each call. A game may have
/// several, each with its buffer (POD: two; with one buffer between them the sizes never
/// matched and all 2.3 MB were copied there and back each picture, ~9% of the game thread).
pub struct Statics {
    pub range: (u32, u32),
    pub left: &'static [(u32, u32)],
}

thread_local! {
    /// by range start: the range as the last `restore` left it
    static KEPT: std::cell::RefCell<Vec<(u32, Vec<u8>)>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

impl Statics {
    /// The range as it is now (to be given to `restore`).
    pub fn save(&self) -> Vec<u8> {
        let (lo, hi) = self.range;
        let m = mem();
        let mut kept = KEPT.with_borrow_mut(|k| {
            k.iter_mut()
                .find(|e| e.0 == lo)
                .map(|e| std::mem::take(&mut e.1))
                .unwrap_or_default()
        });
        let len = (hi - lo) as usize;
        match m.written(lo, hi) {
            Some(pages) if kept.len() == len => {
                for p in pages {
                    let (a, b) = (p.max(lo), (p + 0x1000).min(hi));
                    let at = (a - lo) as usize;
                    kept[at..at + (b - a) as usize].copy_from_slice(m.slice(a, (b - a) as usize));
                }
            }
            _ => {
                kept.clear();
                kept.extend_from_slice(m.slice(lo, len));
            }
        }
        kept
    }

    /// Put the range back as `save` found it, except `left`.
    pub fn restore(&self, mut saved: Vec<u8>) {
        let (lo, hi) = self.range;
        let m = mem();
        for &(a, b) in self.left {
            let at = (a - lo) as usize;
            saved[at..at + (b - a) as usize].copy_from_slice(m.slice(a, (b - a) as usize));
        }
        // (the watch starts after the putting back, which writes too: started before it, every
        // page put back was a page fault)
        match m.written_so_far(lo, hi) {
            Some(pages) => {
                for p in pages {
                    let (a, b) = (p.max(lo), (p + 0x1000).min(hi));
                    let at = (a - lo) as usize;
                    m.slice(a, (b - a) as usize)
                        .copy_from_slice(&saved[at..at + (b - a) as usize]);
                }
                m.watch_again(lo, hi);
            }
            None => m.slice(lo, saved.len()).copy_from_slice(&saved),
        }
        KEPT.with_borrow_mut(|k| match k.iter_mut().find(|e| e.0 == lo) {
            Some(e) => e.1 = saved,
            None => k.push((lo, saved)),
        });
    }
}

// ---- calls ------------------------------------------------------------------------------------

/// Registers and x87 state, kept around our own calls into guest code from a hook.
pub struct Saved {
    r: [u32; 8],
    flags: [u8; 6],
    st: [f64; 8],
    st_int: [i64; 8],
    st_int_of: [u64; 8],
    top: u32,
    fsw: u16,
    fcw: u16,
}

pub fn save(c: &Cpu) -> Saved {
    Saved {
        r: c.r,
        flags: [c.cf, c.pf, c.zf, c.sf, c.of, c.df],
        st: c.st,
        st_int: c.st_int,
        st_int_of: c.st_int_of,
        top: c.top,
        fsw: c.fsw,
        fcw: c.fcw,
    }
}

pub fn restore(c: &mut Cpu, s: &Saved) {
    c.r = s.r;
    [c.cf, c.pf, c.zf, c.sf, c.of, c.df] = s.flags;
    c.st = s.st;
    c.st_int = s.st_int;
    c.st_int_of = s.st_int_of;
    c.top = s.top;
    c.fsw = s.fsw;
    c.fcw = s.fcw;
}

/// Call a register-convention function (Watcom: eax, edx, ebx, ecx) from a hook; the
/// caller's registers and x87 state are kept. Returns eax.
pub fn call_regs(c: &mut Cpu, addr: u32, args: [u32; 4]) -> u32 {
    let s = save(c);
    (c.r[EAX], c.r[EDX], c.r[EBX], c.r[ECX]) = (args[0], args[1], args[2], args[3]);
    let r = super::guest_call(c, addr, &[]);
    restore(c, &s);
    r
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rot(ax: [f64; 3], a: f64) -> [f64; 9] {
        let (s, c) = a.sin_cos();
        let [x, y, z] = ax;
        let t = 1.0 - c;
        [
            t * x * x + c,
            t * x * y - s * z,
            t * x * z + s * y,
            t * x * y + s * z,
            t * y * y + c,
            t * y * z - s * x,
            t * x * z - s * y,
            t * y * z + s * x,
            t * z * z + c,
        ]
    }

    #[test]
    fn quaternion_round_trip() {
        let n = 14f64.sqrt();
        for ax in [
            [1.0, 0.0, 0.0],
            [0.0, 1.0, 0.0],
            [0.0, 0.0, 1.0],
            [1.0 / n, 2.0 / n, -3.0 / n],
        ] {
            for k in 0..24 {
                let m = rot(ax, k as f64 * 0.27);
                let back = from_quat(quat(&m));
                assert!((0..9).all(|i| (m[i] - back[i]).abs() < 1e-9), "{ax:?} {k}");
            }
        }
    }

    fn fixed(m: [f64; 9]) -> [i16; 9] {
        m.map(|v| (v * 4096.0).round() as i16)
    }

    #[test]
    fn rotation_halfway() {
        let (a, b) = (
            fixed(rot([0.0, 1.0, 0.0], 0.0)),
            fixed(rot([0.0, 1.0, 0.0], 0.4)),
        );
        let mid = mix_rotation(&a, &b, 4096.0, 128).unwrap();
        let want = fixed(rot([0.0, 1.0, 0.0], 0.2));
        assert!(
            (0..9).all(|i| (mid[i] - want[i]).abs() <= 2),
            "{mid:?} {want:?}"
        );
        // a rotor's turn: not interpolated
        assert_eq!(
            mix_rotation(&a, &fixed(rot([0.0, 1.0, 0.0], 2.0)), 4096.0, 128),
            None
        );
        // scaled: element by element
        let s = [8192, 0, 0, 0, 8192, 0, 0, 0, 8192];
        assert_eq!(mix_rotation(&a, &s, 4096.0, 128).unwrap()[0], 6144);
    }

    #[test]
    fn angles_short_way() {
        assert_eq!(lerp_angle(4000, 100, 128, 12), (4000 + 98) & 4095);
        assert_eq!(lerp_angle(100, 300, 64, 12), 150);
    }

    #[test]
    fn history() {
        let h = Hist::note(None, 5, 1);
        assert_eq!(h.prev, None);
        let h = Hist::note(Some(&h), 6, 2);
        assert_eq!((h.prev, h.cur), (Some(1), 2));
        let h2 = Hist::note(Some(&h), 6, 3);
        assert_eq!((h2.prev, h2.cur), (Some(1), 3));
        assert_eq!(Hist::note(Some(&h), 9, 4).prev, None);
    }

    #[test]
    fn clock_alpha() {
        let c = LogicClock::new(60);
        assert_eq!(c.alpha(Instant::now()), None);
        c.frame(|| {}, &Pacer::new(), Duration::ZERO, false);
        let (due, _) = c.newest().unwrap();
        assert_eq!(c.alpha(due), Some(0));
        assert_eq!(c.alpha(due + c.frame_time() / 2), Some(128));
        assert_eq!(c.alpha(due + c.frame_time() * 3), Some(256));
    }

    /// The refreshes of `n` pictures, the k-th swapped `late(k)` refreshes after it could be.
    fn turns(n: usize, step: f64, queue: bool, late: impl Fn(usize) -> f64) -> Vec<i64> {
        let (mut last, mut now, mut out) = (None, 10.0, Vec::new());
        for k in 0..n {
            now += late(k);
            let (t, r) = Turns::next(last, now, step, queue);
            last = Some(t);
            out.push(r);
            // the swap returns, or its turn comes, just after the refresh before
            now = now.max(r as f64 - if queue { 0.0 } else { 0.5 });
        }
        out
    }

    fn steps(r: &[i64]) -> Vec<i64> {
        r.windows(2).map(|w| w[1] - w[0]).collect()
    }

    #[test]
    fn pictures_on_refreshes() {
        // every refresh, every second one
        assert!(steps(&turns(50, 1.0, false, |_| 0.3)).iter().all(|&s| s == 1));
        assert!(steps(&turns(50, 2.0, false, |_| 0.3)).iter().all(|&s| s == 2));
        // 144 on 240 Hz: one or two apart, 144 on average
        let r = turns(145, 240.0 / 144.0, false, |_| 0.3);
        assert!(steps(&r).iter().all(|&s| s == 1 || s == 2));
        assert_eq!(r[144] - r[0], 240);
    }

    #[test]
    fn late_pictures() {
        // every second refresh, one a refresh too late: only it is moved
        let r = turns(12, 2.0, false, |k| if k == 5 { 2.6 } else { 0.3 });
        assert_eq!(steps(&r), [2, 2, 2, 2, 3, 1, 2, 2, 2, 2, 2]);
        // every refresh with one ready: 1.5 refreshes for a picture are not seen
        let late = |k| if k == 5 { 1.5 } else { 0.3 };
        assert!(steps(&turns(12, 1.0, true, late)).iter().all(|&s| s == 1));
        // a hitch of ten refreshes: on from there, not in a burst
        let r = turns(12, 1.0, true, |k| if k == 5 { 10.0 } else { 0.3 });
        let s = steps(&r);
        assert!(s[4] >= 9 && s.iter().enumerate().all(|(k, &s)| k == 4 || s == 1), "{s:?}");
    }

    #[test]
    fn grid_counted_anew() {
        let last = Some(Turns {
            refresh: 5000,
            want: 5000.0,
        });
        assert_eq!(Turns::next(last, 3.2, 1.0, false).1, 4);
    }

    #[test]
    fn next_picture_at_a_refresh() {
        let every = Duration::from_micros(4167);
        let g = Grid::steady(Instant::now(), every);
        let p = Pacer::new();
        for _ in 0..5 {
            p.pace_on(2.0, &g, false);
            let at = g.position(p.next_shown());
            assert!((at - at.round()).abs() < 0.01, "{at}");
            assert!(at - g.position(Instant::now()) > 1.9);
        }
    }

    #[test]
    fn next_picture_swapped_before_its_refresh() {
        let g = Grid::steady(Instant::now(), Duration::from_millis(20));
        let p = Pacer::new();
        // every second refresh: swapped halfway before the one it is shown at
        p.pace_on(2.0, &g, false);
        let ahead = g.position(p.next_shown()) - g.position(p.next_swap());
        assert!((ahead - 0.5).abs() < 0.01, "{ahead}");
        // every refresh with one kept ready: right after the refresh before (or now, when
        // that is past)
        p.pace_on(1.0, &g, true);
        let swap = p.next_swap();
        let ahead = g.position(p.next_shown()) - g.position(swap);
        assert!(ahead < 0.91 && ahead > 0.0, "{ahead}");
        // by the clock the turn is the swap's
        p.pace(Duration::from_millis(50));
        assert_eq!(p.next_shown(), p.next_swap());
    }

    #[test]
    fn steps_count_the_frames() {
        let c = LogicClock::new(60);
        for k in 0..5 {
            let (n, since) = c.step();
            assert_eq!((n, since), (k, c.frame_time() * k as u32));
        }
        // due now, whatever the steps took
        assert!(c.newest().unwrap().0.elapsed() < Duration::from_millis(5));
    }

    #[test]
    fn clock_turns() {
        let (t0, p) = (Instant::now(), Duration::from_millis(10));
        assert_eq!(clock_turn(None, t0, p), (t0, t0 + p));
        // on time: a period later
        assert_eq!(clock_turn(Some(t0 + p), t0 + p / 2, p), (t0 + p, t0 + 2 * p));
        // half a period late: at once, the next where it was
        let late = t0 + p * 3 / 2;
        assert_eq!(clock_turn(Some(t0 + p), late, p), (late, t0 + 2 * p));
        // a second later: at once, the next a period after it
        let t = t0 + Duration::from_secs(1);
        assert_eq!(clock_turn(Some(t0 + p), t, p), (t, t + p));
    }
}
