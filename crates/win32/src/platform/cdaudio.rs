//! CD audio through MCI (`mciSendCommandA`, device type "cdaudio"): the game plays its music
//! from the CD's audio tracks. They are read straight from the player's CD image: a `.cue`
//! sheet in the game folder, in the folder above it (`game_files`, or a folder in it) or next
//! to our program (where `setup` also looks for the image), with its `.bin` files (raw sectors of 2352 bytes: 588 frames of 16-bit
//! stereo at 44.1 kHz, little-endian). Nothing is extracted; a track is read when it is played
//! and mixed by `dsound.rs`.
//! Without a cue sheet there is no device (the game goes on without music).
//!
//! What games do (Hogs of War 0x45f880...): open the device, set the time format to TMSF (track,
//! minute, second, frame), ask whether a CD is there, the number of tracks, each track's type
//! (audio or data) and length, then play from a track to the end of a track, and poll the mode
//! to start the next piece when one ends.

use super::{arg, log, mem};
use recomp::rt::Cpu;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

const MCIERR_DEVICE_NOT_INSTALLED: u32 = 256 + 50;
const MCIERR_UNRECOGNIZED_COMMAND: u32 = 256 + 5;
const MCIERR_OUTOFRANGE: u32 = 256 + 26;

const MCI_OPEN: u32 = 0x803;
const MCI_CLOSE: u32 = 0x804;
const MCI_PLAY: u32 = 0x806;
const MCI_SEEK: u32 = 0x807;
const MCI_STOP: u32 = 0x808;
const MCI_PAUSE: u32 = 0x809;
const MCI_SET: u32 = 0x80d;
const MCI_SYSINFO: u32 = 0x810;
const MCI_SYSINFO_QUANTITY: u32 = 0x100;
const MCI_SYSINFO_NAME: u32 = 0x400;
const MCI_STATUS: u32 = 0x814;
const MCI_RESUME: u32 = 0x855;

const MCI_FROM: u32 = 4;
const MCI_TO: u32 = 8;
const MCI_TRACK: u32 = 0x10;
const MCI_STATUS_ITEM: u32 = 0x100;
const MCI_SET_TIME_FORMAT: u32 = 0x400;

const MODE_STOP: u32 = 525;
const MODE_PLAY: u32 = 526;
const MODE_PAUSE: u32 = 529;

/// The time format TMSF: track | minute << 8 | second << 16 | frame << 24.
const FORMAT_TMSF: u32 = 10;
/// The time format MSF: minute | second << 8 | frame << 16.
const FORMAT_MSF: u32 = 2;

/// Frames (sectors) per second.
const FPS: u32 = 75;
const SECTOR: u64 = 2352;

/// The device ID we hand out.
const DEVICE: u32 = 1;

struct Track {
    file: PathBuf,
    /// where its sectors start in the file (INDEX 01), in bytes
    start: u64,
    /// its length in sectors
    sectors: u32,
    audio: bool,
}

/// The CD image's tracks (track 1 first), None without a cue sheet.
fn tracks() -> Option<&'static [Track]> {
    static T: OnceLock<Option<Vec<Track>>> = OnceLock::new();
    T.get_or_init(|| {
        let dir = super::game_dir();
        let home = std::env::current_exe().ok();
        let home = home.as_deref().and_then(Path::parent);
        let cue = find_cue(dir, 0)
            .or_else(|| find_cue(dir.parent()?, 2))
            .or_else(|| find_cue(home?, 0))?;
        let t = parse_cue(&cue);
        log!("CD audio: {} ({} tracks)", cue.display(), t.len());
        (!t.is_empty()).then_some(t)
    })
    .as_deref()
}

/// The first cue sheet in `dir` or below it, at most `depth` folders down.
fn find_cue(dir: &Path, depth: u32) -> Option<PathBuf> {
    let mut paths: Vec<PathBuf> = std::fs::read_dir(dir)
        .ok()?
        .flatten()
        .map(|e| e.path())
        .collect();
    paths.sort();
    let cue =
        |p: &&PathBuf| p.is_file() && p.extension().is_some_and(|e| e.eq_ignore_ascii_case("cue"));
    if let Some(p) = paths.iter().find(cue) {
        return Some(p.clone());
    }
    if depth == 0 {
        return None;
    }
    paths
        .iter()
        .filter(|p| p.is_dir())
        .find_map(|p| find_cue(p, depth - 1))
}

/// Read a cue sheet: FILE "name" BINARY, TRACK nn AUDIO|MODE1/2352, INDEX 01 mm:ss:ff. A track
/// ends where the next one in the same file begins (its INDEX 00 or 01), or at the file's end.
fn parse_cue(cue: &Path) -> Vec<Track> {
    let Ok(text) = std::fs::read_to_string(cue) else {
        return Vec::new();
    };
    let dir = cue.parent().unwrap_or(Path::new("."));
    let msf = |s: &str| -> Option<u64> {
        let v: Vec<u64> = s
            .split(':')
            .map(|x| x.parse().ok())
            .collect::<Option<_>>()?;
        (v.len() == 3).then(|| (v[0] * 60 + v[1]) * FPS as u64 + v[2])
    };
    // (file, audio, first sector of INDEX 00 or 01, sector of INDEX 01)
    let mut raw: Vec<(PathBuf, bool, Option<u64>, Option<u64>)> = Vec::new();
    let mut file = PathBuf::new();
    for line in text.lines() {
        let line = line.trim();
        let word = line
            .split_whitespace()
            .next()
            .unwrap_or("")
            .to_ascii_uppercase();
        match word.as_str() {
            "FILE" => {
                let name = line
                    .split('"')
                    .nth(1)
                    .map(str::to_string)
                    .or_else(|| line.split_whitespace().nth(1).map(str::to_string));
                file = dir.join(name.unwrap_or_default());
            }
            "TRACK" => {
                let audio = line.to_ascii_uppercase().contains("AUDIO");
                raw.push((file.clone(), audio, None, None));
            }
            "INDEX" => {
                let mut it = line.split_whitespace().skip(1);
                let (Some(n), Some(at)) = (it.next(), it.next().and_then(msf)) else {
                    continue;
                };
                if let Some(t) = raw.last_mut() {
                    if t.2.is_none() {
                        t.2 = Some(at);
                    }
                    if n == "01" {
                        t.3 = Some(at);
                    }
                }
            }
            _ => {}
        }
    }
    let mut out = Vec::new();
    for (k, (file, audio, first, start)) in raw.iter().enumerate() {
        let start = start.or(*first).unwrap_or(0);
        let end = match raw.get(k + 1) {
            Some((f, _, Some(next), _)) if f == file => *next,
            _ => std::fs::metadata(file).map_or(start, |m| m.len() / SECTOR),
        };
        out.push(Track {
            file: file.clone(),
            start: start * SECTOR,
            sectors: end.saturating_sub(start) as u32,
            audio: *audio,
        });
    }
    out
}

/// What MCI was told and what plays.
struct State {
    open: bool,
    format: u32,
    /// the track playing (1-based) and the sector of it where the samples start
    from: (u32, u32),
    /// the window told when the play ends (MCI_NOTIFY): MM_MCINOTIFY
    notify: Option<u32>,
}

static STATE: Mutex<State> = Mutex::new(State {
    open: false,
    format: FORMAT_MSF,
    from: (1, 0),
    notify: None,
});

const MCI_NOTIFY: u32 = 1;
const MM_MCINOTIFY: u32 = 0x3b9;
const MCI_NOTIFY_SUCCESSFUL: u32 = 1;
const MCI_NOTIFY_SUPERSEDED: u32 = 2;
const MCI_NOTIFY_ABORTED: u32 = 4;

/// Tell the window waiting for the play's end (if one is) how it ended.
fn notify(st: &mut State, how: u32) {
    if let Some(hwnd) = st.notify.take() {
        super::user32::post(hwnd, MM_MCINOTIFY, how, DEVICE);
    }
}

/// From the message loop: a play with MCI_NOTIFY that has reached its end tells its window
/// (Recoil plays its music one track at a time and starts it again on this).
pub fn poll() {
    let mut st = state();
    if st.notify.is_some() && super::dsound::cd_state().is_none_or(|(pos, len, _)| pos >= len) {
        notify(&mut st, MCI_NOTIFY_SUCCESSFUL);
    }
}

fn state() -> std::sync::MutexGuard<'static, State> {
    STATE.lock().unwrap_or_else(|e| e.into_inner())
}

fn msf(sectors: u32) -> u32 {
    let (m, s, f) = (sectors / FPS / 60, sectors / FPS % 60, sectors % FPS);
    m | s << 8 | f << 16
}

/// A position in the time format as (track, sector of that track).
fn position(format: u32, v: u32, tracks: &[Track]) -> (u32, u32) {
    let b = |k: u32| (v >> (8 * k)) & 0xff;
    if format == FORMAT_TMSF {
        (b(0).max(1), (b(1) * 60 + b(2)) * FPS + b(3))
    } else {
        // MSF or milliseconds on the whole disc: find the track
        let mut at = if format == FORMAT_MSF {
            (b(0) * 60 + b(1)) * FPS + b(2)
        } else {
            v * FPS / 1000
        };
        for (k, t) in tracks.iter().enumerate() {
            if at < t.sectors {
                return (k as u32 + 1, at);
            }
            at -= t.sectors;
        }
        (tracks.len() as u32 + 1, 0)
    }
}

/// The samples from (track, sector) to (track, sector), audio tracks only.
fn read(tracks: &[Track], from: (u32, u32), to: (u32, u32)) -> Vec<i16> {
    let mut out = Vec::new();
    for t in from.0..=to.0.min(tracks.len() as u32) {
        let tr = &tracks[t as usize - 1];
        let first = if t == from.0 { from.1 } else { 0 };
        let last = if t == to.0 {
            to.1.min(tr.sectors)
        } else {
            tr.sectors
        };
        if !tr.audio || first >= last {
            continue;
        }
        use std::io::{Read, Seek, SeekFrom};
        let mut buf = vec![0u8; (last - first) as usize * SECTOR as usize];
        let ok = std::fs::File::open(&tr.file).and_then(|mut f| {
            f.seek(SeekFrom::Start(tr.start + first as u64 * SECTOR))?;
            f.read_exact(&mut buf)
        });
        if let Err(e) = ok {
            log!("CD audio: track {t}: {}: {e}", tr.file.display());
            continue;
        }
        out.extend(
            buf.chunks_exact(2)
                .map(|b| i16::from_le_bytes([b[0], b[1]])),
        );
    }
    out
}

/// The sector of the playing track the play is at now.
fn now(st: &State) -> u32 {
    let played = super::dsound::cd_state().map_or(0, |(pos, _, _)| pos as u32 / 588);
    st.from.1 + played
}

fn mode() -> u32 {
    match super::dsound::cd_state() {
        Some((pos, len, paused)) if pos < len => {
            if paused {
                MODE_PAUSE
            } else {
                MODE_PLAY
            }
        }
        _ => MODE_STOP,
    }
}

/// Play from (track, sector) to (track, sector); `window`: the one told when it ends.
fn play(
    mut st: std::sync::MutexGuard<'static, State>,
    tracks: &[Track],
    from: (u32, u32),
    to: (u32, u32),
    window: Option<u32>,
) -> u32 {
    if from.0 == 0 || from.0 as usize > tracks.len() {
        return MCIERR_OUTOFRANGE;
    }
    log!(
        "CD audio: play track {} at {} to track {} at {} ({} s)",
        from.0,
        from.1,
        to.0,
        to.1,
        super::kernel32::ms_since_start() / 1000
    );
    st.from = from;
    notify(
        &mut st,
        if window.is_some() {
            MCI_NOTIFY_SUPERSEDED
        } else {
            MCI_NOTIFY_ABORTED
        },
    );
    // read without the lock: a whole track takes a while (other threads poll meanwhile)
    drop(st);
    super::dsound::cd_play(Arc::new(read(tracks, from, to)));
    state().notify = window;
    0
}

/// mciSendCommandA(device, message, flags, parameters)
pub fn mci_send_command(c: &mut Cpu) -> u32 {
    let (msg, flags, p) = (arg(c, 1), arg(c, 2), arg(c, 3));
    let Some(tracks) = tracks() else {
        if super::trace_api() {
            log!("mciSendCommandA(message {msg:#x}, flags {flags:#x}): no CD image");
        }
        return MCIERR_DEVICE_NOT_INSTALLED;
    };
    let m = mem();
    let mut st = state();
    if super::trace_api() {
        log!("CD audio: MCI message {msg:#x} flags {flags:#x}");
    }
    match msg {
        MCI_OPEN => {
            st.open = true;
            st.format = FORMAT_MSF;
            m.wr32(p + 4, DEVICE);
        }
        MCI_CLOSE => {
            st.open = false;
            notify(&mut st, MCI_NOTIFY_ABORTED);
            super::dsound::cd_stop();
        }
        MCI_SET => {
            if flags & MCI_SET_TIME_FORMAT != 0 {
                st.format = m.rd32(p + 4);
            }
        }
        MCI_PLAY => {
            let from = if flags & MCI_FROM != 0 {
                position(st.format, m.rd32(p + 4), tracks)
            } else {
                // on from where it is
                (st.from.0, now(&st))
            };
            let to = if flags & MCI_TO != 0 {
                position(st.format, m.rd32(p + 8), tracks)
            } else {
                (tracks.len() as u32, u32::MAX)
            };
            let window = (flags & MCI_NOTIFY != 0).then(|| m.rd32(p));
            return play(st, tracks, from, to, window);
        }
        MCI_SEEK | MCI_STOP => {
            notify(&mut st, MCI_NOTIFY_ABORTED);
            super::dsound::cd_stop();
        }
        MCI_PAUSE => super::dsound::cd_pause(true),
        MCI_RESUME => super::dsound::cd_pause(false),
        MCI_STATUS if flags & MCI_STATUS_ITEM != 0 => {
            let track = m.rd32(p + 12);
            let tr = (flags & MCI_TRACK != 0)
                .then(|| tracks.get((track as usize).wrapping_sub(1)))
                .flatten();
            let v = match m.rd32(p + 8) {
                // length: of a track, or of the disc
                1 => msf(tr.map_or_else(|| tracks.iter().map(|t| t.sectors).sum(), |t| t.sectors)),
                // position: where a track starts, or where it plays
                2 => match tr {
                    Some(_) => track,
                    None => {
                        let at = now(&st);
                        let (mm, s, f) = (at / FPS / 60, at / FPS % 60, at % FPS);
                        st.from.0 | mm << 8 | s << 16 | f << 24
                    }
                },
                3 => tracks.len() as u32,
                4 => mode(),
                // media present, ready
                5 | 7 => 1,
                6 => st.format,
                8 => st.from.0,
                // track type: audio or other
                0x4001 => {
                    if tr.is_some_and(|t| t.audio) {
                        0x440
                    } else {
                        0x441
                    }
                }
                item => {
                    log!("warn: MCI status item {item:#x} not supported");
                    0
                }
            };
            m.wr32(p + 4, v);
        }
        // MCI_SYSINFO_PARMS: callback, return buffer, its size, number, device type: one CD
        // drive ("cdaudio")
        MCI_SYSINFO if flags & MCI_SYSINFO_QUANTITY != 0 => m.wr32(m.rd32(p + 4), 1),
        MCI_SYSINFO if flags & MCI_SYSINFO_NAME != 0 => {
            super::put_cstr(m.rd32(p + 4), "cdaudio", m.rd32(p + 8));
        }
        _ => {
            log!("warn: MCI message {msg:#x} (flags {flags:#x}) not supported");
            return MCIERR_UNRECOGNIZED_COMMAND;
        }
    }
    // the other commands are done at once
    if flags & MCI_NOTIFY != 0 {
        super::user32::post(m.rd32(p), MM_MCINOTIFY, MCI_NOTIFY_SUCCESSFUL, DEVICE);
    }
    0
}

/// mciSendStringA(command, return buffer, its size, window for notify): the same device,
/// told in words (Ignition: "open cdaudio", "set cdaudio time format msf", "status cdaudio
/// position track 3", "play cdaudio from 12:34:56 to 15:00:00"). Positions are written and
/// read in the time format set, on the whole disc for MSF and milliseconds.
pub fn mci_send_string(c: &mut Cpu) -> u32 {
    let (cmd, ret, size, hwnd) = (super::cstr(arg(c, 0)), arg(c, 1), arg(c, 2), arg(c, 3));
    let answer = |s: &str| {
        if ret != 0 && size != 0 {
            super::put_cstr(ret, s, size);
        }
    };
    answer("");
    let Some(tracks) = tracks() else {
        if super::trace_api() {
            log!("mciSendStringA({cmd:?}): no CD image");
        }
        return MCIERR_DEVICE_NOT_INSTALLED;
    };
    if super::trace_api() {
        log!("CD audio: {cmd:?}");
    }
    let lower = cmd.to_ascii_lowercase();
    let w: Vec<&str> = lower.split_whitespace().collect();
    // the one CD device, by its type (no aliases)
    if w.len() < 2 || w[1] != "cdaudio" {
        log!("warn: mciSendStringA({cmd:?}): only \"cdaudio\" is known");
        return MCIERR_UNRECOGNIZED_COMMAND;
    }
    let rest = &w[2..];
    let after = |key: &str| {
        rest.iter()
            .position(|&x| x == key)
            .and_then(|k| rest.get(k + 1).copied())
    };
    let window = (rest.contains(&"notify") && hwnd != 0).then_some(hwnd);
    let mut st = state();
    match w[0] {
        "open" => {
            st.open = true;
            st.format = FORMAT_MSF;
        }
        "close" => {
            st.open = false;
            notify(&mut st, MCI_NOTIFY_ABORTED);
            super::dsound::cd_stop();
        }
        "stop" | "seek" => {
            notify(&mut st, MCI_NOTIFY_ABORTED);
            super::dsound::cd_stop();
            if let Some(to) = after("to").and_then(|v| parse_time(st.format, v)) {
                st.from = position(st.format, to, tracks);
            }
        }
        "pause" => super::dsound::cd_pause(true),
        "resume" => super::dsound::cd_pause(false),
        "set" => {
            if rest.starts_with(&["time", "format"]) {
                st.format = match rest.get(2) {
                    Some(&"tmsf") => FORMAT_TMSF,
                    Some(&"milliseconds") | Some(&"ms") => 0,
                    _ => FORMAT_MSF,
                };
            }
            // "audio all on|off", "door open|closed": nothing to do
        }
        "play" => {
            let at = |key| after(key).and_then(|v| parse_time(st.format, v));
            let from = match at("from") {
                Some(v) => position(st.format, v, tracks),
                None => (st.from.0, now(&st)),
            };
            let to = match at("to") {
                Some(v) => position(st.format, v, tracks),
                None => (tracks.len() as u32, u32::MAX),
            };
            return play(st, tracks, from, to, window);
        }
        "status" => {
            let track = after("track").and_then(|t| t.parse::<u32>().ok());
            let tr = track.and_then(|t| tracks.get((t as usize).wrapping_sub(1)));
            let v = match rest.first().copied().unwrap_or("") {
                "length" => {
                    let n =
                        tr.map_or_else(|| tracks.iter().map(|t| t.sectors).sum(), |t| t.sectors);
                    show_length(st.format, n)
                }
                "position" => match track {
                    Some(t) => show_position(st.format, tracks, (t, 0)),
                    None => show_position(st.format, tracks, (st.from.0, now(&st))),
                },
                "number" => tracks.len().to_string(),
                "current" => st.from.0.to_string(),
                "mode" => match mode() {
                    MODE_PLAY => "playing",
                    MODE_PAUSE => "paused",
                    _ => "stopped",
                }
                .into(),
                "media" | "ready" => "true".into(),
                "time" => match st.format {
                    FORMAT_TMSF => "tmsf",
                    0 => "milliseconds",
                    _ => "msf",
                }
                .into(),
                "type" => if tr.is_some_and(|t| t.audio) {
                    "audio"
                } else {
                    "other"
                }
                .into(),
                _ => {
                    log!("warn: mciSendStringA({cmd:?}): status item not supported");
                    return MCIERR_UNRECOGNIZED_COMMAND;
                }
            };
            answer(&v);
        }
        _ => {
            log!("warn: mciSendStringA({cmd:?}) not supported");
            return MCIERR_UNRECOGNIZED_COMMAND;
        }
    }
    // the other commands are done at once
    if let Some(w) = window {
        super::user32::post(w, MM_MCINOTIFY, MCI_NOTIFY_SUCCESSFUL, DEVICE);
    }
    0
}

/// A position as text in the time format, packed as `position` reads it: "mm:ss:ff" (MSF),
/// "tt:mm:ss:ff" (TMSF), milliseconds. Fields missing at the end are 0.
fn parse_time(format: u32, v: &str) -> Option<u32> {
    let f: Vec<u32> = v
        .split(':')
        .map(|x| x.parse().ok())
        .collect::<Option<_>>()?;
    let at = |k: usize| f.get(k).copied().unwrap_or(0) & 0xff;
    Some(match format {
        0 => *f.first()?,
        FORMAT_TMSF => at(0) | at(1) << 8 | at(2) << 16 | at(3) << 24,
        _ => at(0) | at(1) << 8 | at(2) << 16,
    })
}

/// A length in sectors as text in the time format (TMSF lengths are MSF).
fn show_length(format: u32, n: u32) -> String {
    if format == 0 {
        return (n * 1000 / FPS).to_string();
    }
    let (m, s, f) = (n / FPS / 60, n / FPS % 60, n % FPS);
    format!("{m:02}:{s:02}:{f:02}")
}

/// (track, sector of it) as text in the time format: on the whole disc for MSF and
/// milliseconds (the inverse of `position`).
fn show_position(format: u32, tracks: &[Track], (t, at): (u32, u32)) -> String {
    if format == FORMAT_TMSF {
        let (m, s, f) = (at / FPS / 60, at / FPS % 60, at % FPS);
        return format!("{t:02}:{m:02}:{s:02}:{f:02}");
    }
    let before: u32 = tracks
        .iter()
        .take(t.saturating_sub(1) as usize)
        .map(|t| t.sectors)
        .sum();
    show_length(format, before + at)
}

// ---- aux: the CD audio device's volume ----------------------------------------------------------
//
// Recoil reads the CD volume at start and sets it from its music volume option.

/// The volume, left in the low word, right in the high word (0...0xffff each).
static AUX_VOLUME: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(u32::MAX);

/// auxGetNumDevs: one device, the CD's (none without a CD image).
pub fn aux_get_num_devs(_: &mut Cpu) -> u32 {
    tracks().is_some() as u32
}

/// auxGetDevCapsA(device, AUXCAPSA*, size): CD audio with a left and right volume.
pub fn aux_get_dev_caps(c: &mut Cpu) -> u32 {
    let (p, size) = (arg(c, 1), arg(c, 2));
    if tracks().is_none() {
        return 2; // MMSYSERR_BADDEVICEID
    }
    let m = mem();
    m.slice(p, size.min(48) as usize).fill(0);
    if size >= 48 {
        let name = b"CD Audio";
        m.slice(p + 8, name.len()).copy_from_slice(name);
        m.wr16(p + 40, 1); // AUXCAPS_CDAUDIO
        m.wr32(p + 44, 3); // AUXCAPS_VOLUME | AUXCAPS_LRVOLUME
    }
    0
}

/// auxGetVolume(device, out volume)
pub fn aux_get_volume(c: &mut Cpu) -> u32 {
    let p = arg(c, 1);
    if p != 0 {
        mem().wr32(p, AUX_VOLUME.load(std::sync::atomic::Ordering::Relaxed));
    }
    0
}

/// auxSetVolume(device, volume): the music's volume, both channels' average.
pub fn aux_set_volume(c: &mut Cpu) -> u32 {
    let v = arg(c, 1);
    AUX_VOLUME.store(v, std::sync::atomic::Ordering::Relaxed);
    if super::trace_api() {
        log!("CD volume {v:#x}");
    }
    super::dsound::cd_volume(((v & 0xffff) + (v >> 16)) as f32 / 2.0 / 65535.0);
    0
}

// ---- the mixer: speakers with two sources, wave out and CD audio, each with a volume ---------
//
// Games open mixer 0 and find a source line by its component type ("compact disc": the music's
// volume; rustschweine, Motorhead) or by going through the speakers' sources (Motorhead 1.0:
// "wave out" for its sounds, "compact disc" for its music), take its volume control
// (0...65535) and set it from their volume options.

const MIXERR_INVALLINE: u32 = 1024;
const MIXERR_INVALCONTROL: u32 = 1025;
const MIXERLINE_COMPONENTTYPE_DST_SPEAKERS: u32 = 4;
const MIXERLINE_COMPONENTTYPE_SRC_COMPACTDISC: u32 = 0x1005;
const MIXERLINE_COMPONENTTYPE_SRC_WAVEOUT: u32 = 0x1008;
const MIXERCONTROL_CONTROLTYPE_VOLUME: u32 = 0x5003_0001;
const MIXER_HANDLE: u32 = 0x4d58;
/// The speakers' line id (destination 0, as Windows numbers them).
const SPEAKERS: u32 = 0xffff_0000;

/// A source of the speakers: its line id (its volume control's id too), component type and
/// names.
struct Source {
    id: u32,
    kind: u32,
    short: &'static str,
    name: &'static str,
    control: &'static str,
}

/// The speakers' sources, by index: wave out (the sounds), CD audio (the music).
const SOURCES: [Source; 2] = [
    Source {
        id: 2,
        kind: MIXERLINE_COMPONENTTYPE_SRC_WAVEOUT,
        short: "Wave",
        name: "Wave",
        control: "Wave Volume",
    },
    Source {
        id: 1,
        kind: MIXERLINE_COMPONENTTYPE_SRC_COMPACTDISC,
        short: "CD",
        name: "CD Audio",
        control: "CD Volume",
    },
];

/// The volume controls' values (by `SOURCES`' index), 0...65535. They start full and are not
/// kept: a game reads the value at start as its share (rustschweine 0x4398e0: value / 655 as a
/// percentage), then sets it to master volume x that share x its fades (0x43e060: fading out to
/// 0 while a mission loads), and puts the start value back when it quits. A kept value would
/// keep a fade (or a crash's last value) and mute the music from then on.
static VOLUMES: [std::sync::atomic::AtomicU32; 2] = [
    std::sync::atomic::AtomicU32::new(0xffff),
    std::sync::atomic::AtomicU32::new(0xffff),
];

fn put_str(p: u32, max: u32, s: &str) {
    let m = mem();
    m.slice(p, max as usize).fill(0);
    m.slice(p, s.len().min(max as usize - 1))
        .copy_from_slice(&s.as_bytes()[..s.len().min(max as usize - 1)]);
}

pub fn mixer_get_num_devs(_: &mut Cpu) -> u32 {
    1
}

/// mixerOpen(out handle, id, callback, instance, flags)
pub fn mixer_open(c: &mut Cpu) -> u32 {
    if arg(c, 0) != 0 {
        mem().wr32(arg(c, 0), MIXER_HANDLE);
    }
    0
}

pub fn mixer_close(_: &mut Cpu) -> u32 {
    0
}

/// mixerGetDevCapsA(id, MIXERCAPSA*, size): one destination.
pub fn mixer_get_dev_caps(c: &mut Cpu) -> u32 {
    let (p, size) = (arg(c, 1), arg(c, 2));
    let m = mem();
    m.slice(p, size.min(48) as usize).fill(0);
    if size >= 48 {
        put_str(p + 8, 32, "Mixer");
        m.wr32(p + 44, 1);
    }
    0
}

/// mixerGetLineInfoA(handle, MIXERLINEA*, flags): the speakers (destination 0) or one of their
/// sources (by index, line id or component type).
pub fn mixer_get_line_info(c: &mut Cpu) -> u32 {
    let (p, flags) = (arg(c, 1), arg(c, 2));
    let m = mem();
    let by = |f: &dyn Fn(&Source) -> bool| SOURCES.iter().find(|s| f(s));
    // None: the speakers
    let source = match flags & 0xf {
        // a destination by index
        0 if m.rd32(p + 4) == 0 => None,
        // a source by index
        1 if m.rd32(p + 4) == 0 => match SOURCES.get(m.rd32(p + 8) as usize) {
            Some(s) => Some(s),
            None => return MIXERR_INVALLINE,
        },
        // by line id
        2 if m.rd32(p + 0xc) == SPEAKERS => None,
        2 => match by(&|s| s.id == m.rd32(p + 0xc)) {
            Some(s) => Some(s),
            None => return MIXERR_INVALLINE,
        },
        // by component type
        3 if m.rd32(p + 0x18) == MIXERLINE_COMPONENTTYPE_DST_SPEAKERS => None,
        3 => match by(&|s| s.kind == m.rd32(p + 0x18)) {
            Some(s) => Some(s),
            None => return MIXERR_INVALLINE,
        },
        _ => return MIXERR_INVALLINE,
    };
    m.slice(p + 4, 0xa8 - 4).fill(0);
    m.wr32(p + 0x10, 1); // active
    m.wr32(p + 0x1c, 2); // channels
    match source {
        None => {
            m.wr32(p + 0xc, SPEAKERS);
            m.wr32(p + 0x18, MIXERLINE_COMPONENTTYPE_DST_SPEAKERS);
            m.wr32(p + 0x20, SOURCES.len() as u32); // connections
            put_str(p + 0x28, 16, "Speakers");
            put_str(p + 0x38, 64, "Speakers");
        }
        Some(s) => {
            let index = SOURCES.iter().position(|x| x.id == s.id).unwrap();
            m.wr32(p + 8, index as u32);
            m.wr32(p + 0xc, s.id);
            m.wr32(p + 0x18, s.kind);
            m.wr32(p + 0x24, 1); // controls
            put_str(p + 0x28, 16, s.short);
            put_str(p + 0x38, 64, s.name);
        }
    }
    0
}

/// mixerGetLineControlsA(handle, MIXERLINECONTROLSA*, flags): a source's volume control (all
/// of its line's, one by id or one by type).
pub fn mixer_get_line_controls(c: &mut Cpu) -> u32 {
    let (p, flags) = (arg(c, 1), arg(c, 2));
    let m = mem();
    // the line's id (all, by type) or the control's (by id): the same here
    let Some(s) = SOURCES.iter().find(|s| s.id == m.rd32(p + 4)) else {
        return MIXERR_INVALCONTROL;
    };
    // one by type (2): only the volume
    if flags & 0xf == 2 && m.rd32(p + 8) != MIXERCONTROL_CONTROLTYPE_VOLUME {
        return MIXERR_INVALCONTROL;
    }
    let ctl = m.rd32(p + 0x14);
    if ctl == 0 {
        return MIXERR_INVALCONTROL;
    }
    m.slice(ctl, 0x94).fill(0);
    m.wr32(ctl, 0x94);
    m.wr32(ctl + 4, s.id);
    m.wr32(ctl + 8, MIXERCONTROL_CONTROLTYPE_VOLUME);
    m.wr32(ctl + 0xc, 1); // uniform
    put_str(ctl + 0x14, 16, "Volume");
    put_str(ctl + 0x24, 64, s.control);
    m.wr32(ctl + 0x68, 0xffff); // maximum
    m.wr32(ctl + 0x7c, 0x10000); // steps
    0
}

/// The volume control with this id: its index in `SOURCES`.
fn control(id: u32) -> Option<usize> {
    SOURCES.iter().position(|s| s.id == id)
}

/// mixerGetControlDetailsA(handle, MIXERCONTROLDETAILS*, flags): a volume, per channel.
pub fn mixer_get_control_details(c: &mut Cpu) -> u32 {
    let p = arg(c, 1);
    let m = mem();
    let Some(k) = control(m.rd32(p + 4)) else {
        return MIXERR_INVALCONTROL;
    };
    let (n, values) = (m.rd32(p + 8).max(1), m.rd32(p + 0x14));
    let v = VOLUMES[k].load(std::sync::atomic::Ordering::Relaxed);
    for i in 0..n.min(2) {
        m.wr32(values + 4 * i, v);
    }
    0
}

/// mixerSetControlDetails(handle, MIXERCONTROLDETAILS*, flags): a volume (both channels'
/// average when given two), the sounds' or the music's.
pub fn mixer_set_control_details(c: &mut Cpu) -> u32 {
    let p = arg(c, 1);
    let m = mem();
    let Some(k) = control(m.rd32(p + 4)) else {
        return MIXERR_INVALCONTROL;
    };
    let (n, values) = (m.rd32(p + 8).clamp(1, 2), m.rd32(p + 0x14));
    let v = ((0..n)
        .map(|i| m.rd32(values + 4 * i).min(0xffff))
        .sum::<u32>()
        / n)
        .min(0xffff);
    VOLUMES[k].store(v, std::sync::atomic::Ordering::Relaxed);
    if super::trace_api() {
        log!("{} {v:#x}", SOURCES[k].control);
    }
    let gain = v as f32 / 65535.0;
    if SOURCES[k].kind == MIXERLINE_COMPONENTTYPE_SRC_WAVEOUT {
        super::dsound::wave_volume(gain);
    } else {
        super::dsound::cd_volume(gain);
    }
    0
}
