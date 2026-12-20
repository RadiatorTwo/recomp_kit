//! `--picture-log=file` (a test switch): one line per picture shown, to find out why the frame
//! rate drops now and then. A line (tab-separated, a header first): the time since the first
//! picture, the picture's time (since the one before), waited for the pace, handed over, Glide's
//! draws and vertices, then the game's kind of picture and its own counters. From
//! motorhead_rust, where it showed that the drops follow the geometry the game draws.
//!
//! The game adds what only it knows: a letter for the kind of picture (`kind`: a logic frame, a
//! picture between...) and counters (`columns` names them once, `count` adds to them for the
//! picture being drawn: points projected, calls of its renderer, microseconds in its drawing).

use std::io::Write;
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering::Relaxed};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

/// The game's counters: at most this many.
pub const COUNTERS: usize = 6;

struct Log {
    out: std::io::BufWriter<std::fs::File>,
    start: Instant,
    last: Instant,
    lines: u64,
    /// written out last (the process ends without dropping it)
    flushed: Instant,
}

fn log() -> Option<&'static Mutex<Log>> {
    static LOG: OnceLock<Option<Mutex<Log>>> = OnceLock::new();
    LOG.get_or_init(|| {
        let path = recomp::config::env("PICTURE_LOG")?;
        let file = std::fs::File::create(&path)
            .map_err(|e| super::log!("picture log: cannot write {path}: {e}"))
            .ok()?;
        let now = Instant::now();
        Some(Mutex::new(Log {
            out: std::io::BufWriter::new(file),
            start: now,
            last: now,
            lines: 0,
            flushed: now,
        }))
    })
    .as_ref()
}

/// The picture log is written (`count` and `kind` cost nothing otherwise).
pub fn on() -> bool {
    log().is_some()
}

static DRAWS: AtomicU64 = AtomicU64::new(0);
static VERTICES: AtomicU64 = AtomicU64::new(0);
static GAME: [AtomicU64; COUNTERS] = [const { AtomicU64::new(0) }; COUNTERS];
static KIND: AtomicU8 = AtomicU8::new(b'-');
static NAMES: OnceLock<Vec<&'static str>> = OnceLock::new();

/// The game's counters' names (their order is `count`'s index), once, before the first
/// picture they count in (later: left out until the next log).
pub fn columns(names: &[&'static str]) {
    let _ = NAMES.set(names[..names.len().min(COUNTERS)].to_vec());
}

/// The game's counter `i` goes up by `n` for the picture being drawn.
pub fn count(i: usize, n: u64) {
    if let Some(g) = GAME.get(i) {
        g.fetch_add(n, Relaxed);
    }
}

/// The kind of the picture being drawn (a letter of the game's own).
pub fn kind(k: u8) {
    KIND.store(k, Relaxed);
}

/// Glide drew `vertices` in one draw.
pub(super) fn draw(vertices: usize) {
    DRAWS.fetch_add(1, Relaxed);
    VERTICES.fetch_add(vertices as u64, Relaxed);
}

/// A picture was shown, after waiting `paced` for its turn and `handed` handing it to the
/// window: one line.
pub(super) fn picture(paced: Duration, handed: Duration) {
    let Some(log) = log() else { return };
    let l = &mut *log.lock().unwrap();
    let now = Instant::now();
    let ms = |d: Duration| d.as_secs_f64() * 1000.0;
    let names = NAMES.get().map_or(&[][..], |n| &n[..]);
    if l.lines == 0 {
        let _ = writeln!(
            l.out,
            "t_ms\tms\tpaced\thanded\tdraws\tvertices\tkind\t{}",
            names.join("\t")
        );
        // the first picture's time: from the start of the log
        l.start = now;
        l.last = now;
    }
    let _ = write!(
        l.out,
        "{:.3}\t{:.3}\t{:.3}\t{:.3}\t{}\t{}\t{}",
        ms(now - l.start),
        ms(now - l.last),
        ms(paced),
        ms(handed),
        DRAWS.swap(0, Relaxed),
        VERTICES.swap(0, Relaxed),
        KIND.swap(b'-', Relaxed) as char
    );
    for g in &GAME[..names.len()] {
        let _ = write!(l.out, "\t{}", g.swap(0, Relaxed));
    }
    let _ = writeln!(l.out);
    l.last = now;
    l.lines += 1;
    if now - l.flushed >= Duration::from_secs(1) {
        let _ = l.out.flush();
        l.flushed = now;
    }
}
