//! The setting "ShowFps" (REG_DWORD in the game's key, default off; `Game::fps_key` switches
//! it, F12 unless the game names another; `--stats=0/1` over it; on with
//! `--sample` too): frames a second and frame times,
//! drawn by us in the window's top left corner, so no overlay tool (RivaTuner) has to hook into
//! our GL. Counted are the new pictures shown (`picture`: Glide's and 2D frames), not the
//! window's repaints. The text is the last half second's: frames a second and the mean frame
//! time, then the longest and the 99th percentile frame time of the last second. The graph
//! goes by time, as RivaTuner's: one column per 1/60 s, 4 s across, a fixed range of 0 to 20
//! ms. Each column shows the mean frame time of the frames ending in it and the two columns
//! before (50 ms), or, taller, a frame longer than a column that it lies within (a hitch stays
//! as tall as it was). Yellow above 8.3 ms (under 120 fps), red above 16.7 ms (under 60 fps).
//! Redrawn 60 times a second; not in --shot's pictures.
use super::dialog::draw::glyph;
use super::log;
use std::collections::VecDeque;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

static SHOW: super::setting::Setting = super::setting::Setting::new("ShowFps", "STATS", false);

pub fn on() -> bool {
    static SAMPLE: OnceLock<bool> = OnceLock::new();
    SHOW.get() || *SAMPLE.get_or_init(|| recomp::config::env_on("SAMPLE"))
}

/// `Game::fps_key`: the display on or off, saved. Shown again, it starts anew (the frames while it was
/// off were not counted).
pub fn toggle() {
    let on = !SHOW.get();
    if on {
        let s = &mut *STATS.lock().unwrap();
        s.start = None;
        s.last = None;
        s.times.clear();
        s.total = 0.0;
        s.cols.clear();
        s.col = 0;
        s.text = [String::new(), String::new()];
        s.text_at = None;
        s.drawn = None;
    }
    SHOW.set(on);
}

/// Columns of the graph, one pixel each: the picture's width.
pub const W: usize = 240;
const COL_MS: f32 = 1000.0 / 60.0;
/// The graph's fixed range: 0 to 20 ms.
const TOP_MS: f32 = 20.0;
const LINE: usize = 10;
const GRAPH: usize = 48;
/// The picture's height: two lines of text, a gap, the graph.
pub const H: usize = 2 * LINE + 2 + GRAPH;

struct Stats {
    start: Option<Instant>,
    last: Option<Instant>,
    /// frame times in ms of the last second, oldest first, and their sum
    times: VecDeque<f32>,
    total: f32,
    /// the graph's columns, oldest first; `col`: the number of columns made so far
    cols: VecDeque<Col>,
    col: u64,
    text: [String; 2],
    text_at: Option<Instant>,
    drawn: Option<Instant>,
}

/// A column of the graph: the frames ending in it (sum of their times, count), and the
/// longest frame it lies within.
#[derive(Clone, Copy, Default)]
struct Col {
    sum: f32,
    n: u32,
    long: f32,
}

static STATS: Mutex<Stats> = Mutex::new(Stats {
    start: None,
    last: None,
    times: VecDeque::new(),
    total: 0.0,
    cols: VecDeque::new(),
    col: 0,
    text: [String::new(), String::new()],
    text_at: None,
    drawn: None,
});

/// The speed in the log: every `PERF_EVERY` a line ("perf:") with the pictures a second, the
/// mean frame time, the 1 % low (the 99th percentile frame time as pictures a second), the
/// longest frame and the frames over 50 ms, and where the game was (`Game::place`). Always on:
/// a slow computer's log says how slow and where.
const PERF_EVERY: Duration = Duration::from_secs(10);

struct Perf {
    start: Option<Instant>,
    last: Option<Instant>,
    /// of the pictures since `start` (where the time is known, `shown`): waited for the pace,
    /// handed to the window
    paced: Duration,
    handed: Duration,
    /// a report was written already
    reported: bool,
    /// frame times (ms) since `start`
    times: Vec<f32>,
    /// the places seen since `start`
    places: Vec<&'static str>,
}

static PERF: Mutex<Perf> = Mutex::new(Perf {
    start: None,
    last: None,
    paced: Duration::ZERO,
    handed: Duration::ZERO,
    reported: false,
    times: Vec::new(),
    places: Vec::new(),
});

fn perf(now: Instant) {
    let p = &mut *PERF.lock().unwrap();
    let start = *p.start.get_or_insert(now);
    if let Some(t) = p.last.replace(now) {
        p.times.push((now - t).as_secs_f32() * 1000.0);
    }
    let place = crate::game::game().place();
    if !place.is_empty() && !p.places.contains(&place) {
        p.places.push(place);
    }
    if now - start < PERF_EVERY || p.times.is_empty() {
        return;
    }
    let secs = super::kernel32::start_time().elapsed().as_secs();
    let places = if p.places.is_empty() {
        String::new()
    } else {
        format!(" ({})", p.places.join(", "))
    };
    let n = p.times.len() as f64;
    let split = if p.paced.is_zero() && p.handed.is_zero() {
        String::new()
    } else {
        let ms = |d: Duration| d.as_secs_f64() * 1000.0 / n;
        let all = Duration::from_secs_f64(p.times.iter().map(|&t| t as f64).sum::<f64>() / 1000.0);
        format!(
            "; a picture waits {:.2} ms for the pace, {:.2} ms handing over, {:.2} ms the game \
             and drawing",
            ms(p.paced),
            ms(p.handed),
            ms(all.saturating_sub(p.paced + p.handed))
        )
    };
    if !std::mem::replace(&mut p.reported, true) {
        super::sysinfo::pictures_began();
    }
    log!("perf: {secs} s{places}: {}{split}", perf_summary(&mut p.times));
    p.start = Some(now);
    p.paced = Duration::ZERO;
    p.handed = Duration::ZERO;
    p.times.clear();
    p.places.clear();
}

/// The picture about to be shown waited `paced` for its turn and took `handed` to hand to the
/// window (Glide's buffer swap): the speed report splits the pictures' time by them.
pub fn shown(paced: Duration, handed: Duration) {
    let mut p = PERF.lock().unwrap();
    p.paced += paced;
    p.handed += handed;
}

/// Frame times (ms, sorted here) as the "perf:" line tells them.
fn perf_summary(times: &mut [f32]) -> String {
    let n = times.len();
    let total: f32 = times.iter().sum();
    times.sort_unstable_by(f32::total_cmp);
    let p99 = times[((n - 1) as f32 * 0.99).round() as usize];
    let long = times[n - 1];
    let hitches = times.iter().filter(|&&t| t > 50.0).count();
    format!(
        "{:.0} fps, {:.2} ms mean, 1% low {:.0} fps ({p99:.2} ms), longest {long:.1} ms, \
         {hitches} over 50 ms",
        n as f32 * 1000.0 / total.max(1.0),
        total / n as f32,
        1000.0 / p99.max(0.01),
    )
}

/// A new picture is shown now.
pub fn picture() {
    perf(Instant::now());
    if !on() {
        return;
    }
    let s = &mut *STATS.lock().unwrap();
    let now = Instant::now();
    let start = *s.start.get_or_insert(now);
    let col_of = |t: Instant| ((t - start).as_secs_f32() * 1000.0 / COL_MS) as u64;
    let c = col_of(now);
    while s.col <= c {
        s.cols.push_back(Col::default());
        s.col += 1;
        if s.cols.len() > W {
            s.cols.pop_front();
        }
    }
    let Some(t) = s.last.replace(now) else { return };
    let ms = (now - t).as_secs_f32() * 1000.0;
    s.times.push_back(ms);
    s.total += ms;
    while s.total - s.times[0] >= 1000.0 {
        s.total -= s.times.pop_front().unwrap();
    }
    // the column it ends in, and every column before it lasted
    let n = s.cols.len() as u64;
    let last = s.cols.back_mut().unwrap();
    last.sum += ms;
    last.n += 1;
    for k in col_of(t).max(s.col - n)..s.col - 1 {
        let i = (n - (s.col - k)) as usize;
        s.cols[i].long = s.cols[i].long.max(ms);
    }
}

/// The last second's frames a second, mean and longest frame time (the sampler's log).
pub fn summary() -> String {
    let s = STATS.lock().unwrap();
    let n = s.times.len();
    if n == 0 {
        return "no pictures".into();
    }
    let long = s.times.iter().copied().fold(0.0, f32::max);
    format!(
        "{:.0} fps, {:.2} ms mean, {:.2} ms longest",
        n as f32 * 1000.0 / s.total.max(1.0),
        s.total / n as f32,
        long
    )
}

/// The display's new pixels (ARGB words, W x H) when they are due.
pub fn pixels() -> Option<Vec<u32>> {
    let s = &mut *STATS.lock().unwrap();
    let now = Instant::now();
    if s.drawn.is_some_and(|d| now - d < Duration::from_millis(16)) {
        return None;
    }
    s.drawn = Some(now);
    if s.text_at
        .is_none_or(|d| now - d >= Duration::from_millis(500))
    {
        s.text_at = Some(now);
        text_of(s);
    }
    Some(render(s))
}

/// The text: frames a second and mean over the last half second, longest and 99th percentile
/// over the last second.
fn text_of(s: &mut Stats) {
    let (mut sum, mut n) = (0.0, 0);
    for &t in s.times.iter().rev() {
        if sum >= 500.0 {
            break;
        }
        sum += t;
        n += 1;
    }
    if n == 0 {
        return;
    }
    let mut second: Vec<f32> = s.times.iter().copied().collect();
    second.sort_unstable_by(f32::total_cmp);
    let max = second[second.len() - 1];
    let p99 = second[((second.len() - 1) as f32 * 0.99).round() as usize];
    s.text[0] = format!(
        "{:.0} fps  {:.2} ms",
        n as f32 * 1000.0 / sum,
        sum / n as f32
    );
    s.text[1] = format!("max {max:.2}  99% {p99:.2} ms");
}

fn render(s: &Stats) -> Vec<u32> {
    let mut px = vec![0xa000_0000u32; W * H];
    text(&mut px, 2, 1, &s.text[0], 0xffff_ffff);
    text(&mut px, 2, 1 + LINE, &s.text[1], 0xffc0_c0c0);
    let cols: Vec<Col> = s.cols.iter().copied().collect();
    let skip = W - cols.len();
    for (x, c) in cols.iter().enumerate() {
        // the mean of the frames ending in this column and the two before, or the hitch it
        // lies within
        let (sum, n) = cols[x.saturating_sub(2)..=x]
            .iter()
            .fold((0.0, 0), |(s, n), c| (s + c.sum, n + c.n));
        let t = if n == 0 {
            c.long
        } else {
            (sum / n as f32).max(c.long)
        };
        if t == 0.0 {
            continue;
        }
        let bar = ((t / TOP_MS).min(1.0) * GRAPH as f32).round().max(1.0) as usize;
        let (line, fill) = if t > 1000.0 / 60.0 {
            (0xffff_5050, 0x80c0_3030)
        } else if t > 1000.0 / 120.0 {
            (0xffff_e050, 0x80c0_a030)
        } else {
            (0xff60_ff60, 0x8030_a030)
        };
        for y in H - bar..H {
            px[y * W + x + skip] = if y == H - bar { line } else { fill };
        }
    }
    px
}

fn text(px: &mut [u32], x: usize, y: usize, s: &str, c: u32) {
    let mut x = x as i32;
    for ch in s.chars() {
        let Some((g, l, w)) = glyph(ch) else {
            x += 3;
            continue;
        };
        for (row, bits) in g.iter().enumerate() {
            for col in l..l + w {
                let px_x = x + col - l;
                if bits >> col & 1 != 0 && (0..W as i32).contains(&px_x) {
                    px[(y + row) * W + px_x as usize] = c;
                }
            }
        }
        x += w + 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn perf_line() {
        let mut t = vec![10.0; 99];
        t.push(60.0);
        assert_eq!(
            perf_summary(&mut t),
            "95 fps, 10.50 ms mean, 1% low 100 fps (10.00 ms), longest 60.0 ms, 1 over 50 ms"
        );
    }
}
