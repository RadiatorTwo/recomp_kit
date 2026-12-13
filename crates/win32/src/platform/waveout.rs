//! waveOut: one output device that plays into the mixer's stream (`dsound::stream_*`). Smacker
//! (SMACKW32.DLL) plays a video's sound this way, POD its videos' (MS ADPCM, decoded here as
//! Windows' ACM would, `adpcm.rs`).
//!
//! A written header is marked done when the mixer has played its last frame: a host thread
//! looks every few ms and then tells the game as asked at the open (nothing, an event, a
//! function called with WOM_DONE or MM_WOM_DONE posted to a thread).

use super::{Import, adpcm, arg, dsound, guest_call, mem};
use recomp::rt::Cpu;
use std::collections::VecDeque;
use std::sync::Mutex;
use std::time::Duration;

const HANDLE: u32 = 0x5a5a_0001;
const WHDR_DONE: u32 = 1;
const WHDR_PREPARED: u32 = 2;
const WHDR_INQUEUE: u32 = 0x10;
const WOM_OPEN: u32 = 0x3bb;
const WOM_CLOSE: u32 = 0x3bc;
const WOM_DONE: u32 = 0x3bd;
const NOERROR: u32 = 0;
const INVALHANDLE: u32 = 5;
const BADFORMAT: u32 = 32;

#[derive(Clone, Copy)]
enum Callback {
    None,
    Event(u32),
    Function(u32, u32),
    /// MM_WOM_* posted to a thread's queue (POD's sound thread waits in GetMessageA)
    Thread(u32),
    /// MM_WOM_* posted to a window (POD's videos)
    Window(u32),
}

struct Device {
    channels: u32,
    /// bits per sample of what the mixer gets (ADPCM: 16)
    bits: u32,
    /// MS ADPCM: written blocks are decoded first
    adpcm: Option<adpcm::Format>,
    callback: Callback,
    rate: u32,
    /// headers written and not done: (guest address, the stream's frame count at their end)
    queue: VecDeque<(u32, u64)>,
}

static DEV: Mutex<Option<Device>> = Mutex::new(None);
static EPOCH: Mutex<u32> = Mutex::new(0);

/// The game is told a header is done (outside the lock: a callback may call waveOut again).
fn notify(cb: Callback, tc: Option<&mut Cpu>, msg: u32, hdr: u32) {
    match cb {
        Callback::None => {}
        Callback::Event(h) => {
            super::kernel32::set_event_state(h, true);
        }
        // MM_WOM_OPEN, MM_WOM_CLOSE, MM_WOM_DONE have the WOM_* numbers
        Callback::Thread(tid) => super::user32::post_to_thread(tid, msg, HANDLE, hdr),
        Callback::Window(hwnd) => super::user32::post(hwnd, msg, HANDLE, hdr),
        Callback::Function(f, user) => {
            if let Some(tc) = tc {
                guest_call(tc, f, &[HANDLE, msg, user, hdr, 0]);
            }
        }
    }
}

/// Headers the mixer has played: marked done, taken off the queue.
fn finished(all: bool) -> (Callback, Vec<u32>) {
    let mut g = DEV.lock().unwrap();
    let Some(d) = g.as_mut() else {
        return (Callback::None, Vec::new());
    };
    let played = dsound::stream_state().1;
    let mut done = Vec::new();
    while let Some(&(h, end)) = d.queue.front() {
        if !all && end > played {
            break;
        }
        d.queue.pop_front();
        let m = mem();
        m.wr32(h + 0x10, m.rd32(h + 0x10) & !WHDR_INQUEUE | WHDR_DONE);
        done.push(h);
    }
    (d.callback, done)
}

/// The watcher: marks headers done as the mixer plays them, until the device is closed or
/// opened again.
fn watch(epoch: u32) {
    let stack = super::thread_stack();
    std::thread::Builder::new()
        .stack_size(64 << 20)
        .spawn(move || {
            let mut tc = super::thread_cpu(stack);
            loop {
                std::thread::sleep(Duration::from_millis(5));
                if *EPOCH.lock().unwrap() != epoch {
                    break;
                }
                let (cb, done) = finished(false);
                for h in done {
                    notify(cb, Some(&mut tc), WOM_DONE, h);
                }
            }
        })
        .expect("cannot start the waveOut thread");
}

/// waveOutOpen(out, device, format, callback, instance, flags)
fn open(c: &mut Cpu) -> u32 {
    let (out, fmt, cb, inst, flags) = (arg(c, 0), arg(c, 2), arg(c, 3), arg(c, 4), arg(c, 5));
    let m = mem();
    // WAVEFORMATEX: tag, channels, rate, bytes/s, align, bits
    let tag = m.rd16(fmt) as u32;
    let channels = m.rd16(fmt + 2) as u32;
    let rate = m.rd32(fmt + 4);
    let mut bits = m.rd16(fmt + 14) as u32;
    // MS ADPCM: the format with its extension (cbSize after the 18 bytes)
    let adpcm = (tag == 2)
        .then(|| adpcm::Format::parse(m.slice(fmt, 18 + m.rd16(fmt + 16) as usize)))
        .flatten();
    if adpcm.is_some() {
        bits = 16;
    }
    let pcm = tag == 1 || adpcm.is_some();
    if !pcm || !(1..=2).contains(&channels) || !(bits == 8 || bits == 16) || rate == 0 {
        super::log!(
            "warn: waveOutOpen: format {tag} {channels}ch {rate} Hz {bits} bits not played"
        );
        return BADFORMAT;
    }
    if flags & 1 != 0 {
        return NOERROR; // WAVE_FORMAT_QUERY
    }
    let callback = match flags & 0x7_0000 {
        0x5_0000 => Callback::Event(cb),
        0x3_0000 => Callback::Function(cb, inst),
        0x2_0000 => Callback::Thread(cb),
        0x1_0000 => Callback::Window(cb),
        0 => Callback::None,
        k => {
            super::log!("warn: waveOutOpen: callback kind {k:#x} not supported, none used");
            Callback::None
        }
    };
    super::log!(
        "waveOut: {rate} Hz, {channels} channels, {}, callback {:#x}",
        if adpcm.is_some() {
            "MS ADPCM".to_string()
        } else {
            format!("{bits} bits")
        },
        flags & 0x7_0000
    );
    let epoch = {
        let mut e = EPOCH.lock().unwrap();
        *e += 1;
        *e
    };
    dsound::stream_start(rate);
    *DEV.lock().unwrap() = Some(Device {
        channels,
        bits,
        adpcm,
        rate,
        callback,
        queue: VecDeque::new(),
    });
    if out != 0 {
        m.wr32(out, HANDLE);
    }
    notify(callback, Some(c), WOM_OPEN, 0);
    watch(epoch);
    NOERROR
}

fn is_open(c: &Cpu) -> bool {
    arg(c, 0) == HANDLE && DEV.lock().unwrap().is_some()
}

/// waveOutClose(h): headers still queued are done first (the game resets before it closes).
fn close(c: &mut Cpu) -> u32 {
    if !is_open(c) {
        return INVALHANDLE;
    }
    let cb = reset_queue(c);
    *DEV.lock().unwrap() = None;
    *EPOCH.lock().unwrap() += 1;
    dsound::stream_stop();
    notify(cb, Some(c), WOM_CLOSE, 0);
    NOERROR
}

/// Every queued header done, the stream emptied.
fn reset_queue(c: &mut Cpu) -> Callback {
    let (cb, done) = finished(true);
    for h in done {
        notify(cb, Some(c), WOM_DONE, h);
    }
    cb
}

/// waveOutReset(h): playing stops, the headers come back done.
fn reset(c: &mut Cpu) -> u32 {
    if !is_open(c) {
        return INVALHANDLE;
    }
    // a new stream: what was queued is not heard any more
    let rate = DEV.lock().unwrap().as_ref().unwrap().rate;
    dsound::stream_start(rate);
    reset_queue(c);
    NOERROR
}

/// waveOutPrepareHeader / waveOutUnprepareHeader (h, hdr, size)
fn prepare(c: &mut Cpu) -> u32 {
    let h = arg(c, 1);
    let m = mem();
    m.wr32(h + 0x10, m.rd32(h + 0x10) | WHDR_PREPARED);
    NOERROR
}
fn unprepare(c: &mut Cpu) -> u32 {
    let h = arg(c, 1);
    let m = mem();
    if m.rd32(h + 0x10) & WHDR_INQUEUE != 0 {
        return 33; // WAVERR_STILLPLAYING
    }
    m.wr32(h + 0x10, m.rd32(h + 0x10) & !WHDR_PREPARED);
    NOERROR
}

/// waveOutWrite(h, hdr, size): the samples go into the stream at once; the header is done
/// when they are played.
fn write(c: &mut Cpu) -> u32 {
    if !is_open(c) {
        return INVALHANDLE;
    }
    let h = arg(c, 1);
    let m = mem();
    let (data, len) = (m.rd32(h), m.rd32(h + 4));
    let mut g = DEV.lock().unwrap();
    let d = g.as_mut().unwrap();
    let decoded;
    let mut bytes = &*m.slice(data, len as usize);
    if let Some(f) = &d.adpcm {
        decoded = f
            .decode(bytes)
            .iter()
            .flat_map(|s| s.to_le_bytes())
            .collect::<Vec<u8>>();
        bytes = &decoded;
    }
    let frames: Vec<[f32; 2]> = match (d.bits, d.channels) {
        (16, ch) => bytes
            .chunks_exact(2 * ch as usize)
            .map(|f| {
                let s = |i: usize| i16::from_le_bytes([f[2 * i], f[2 * i + 1]]) as f32 / 32768.0;
                if ch == 2 { [s(0), s(1)] } else { [s(0), s(0)] }
            })
            .collect(),
        (_, ch) => bytes
            .chunks_exact(ch as usize)
            .map(|f| {
                let s = |i: usize| (f[i] as f32 - 128.0) / 128.0;
                if ch == 2 { [s(0), s(1)] } else { [s(0), s(0)] }
            })
            .collect(),
    };
    // done when the mixer has played everything queued up to its last frame
    dsound::stream_push(&frames);
    let (queued, played) = dsound::stream_state();
    d.queue.push_back((h, played + queued as u64));
    m.wr32(h + 0x10, m.rd32(h + 0x10) & !WHDR_DONE | WHDR_INQUEUE);
    NOERROR
}

/// The volume last set (waveOutSetVolume), full on both sides at first.
static VOLUME: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0xffff_ffff);

/// waveOutGetVolume(h, &volume)
fn get_volume(c: &mut Cpu) -> u32 {
    if arg(c, 1) != 0 {
        mem().wr32(arg(c, 1), VOLUME.load(std::sync::atomic::Ordering::Relaxed));
    }
    NOERROR
}

/// waveOutSetVolume(h, volume): low word left, high word right (0...0xffff).
fn set_volume(c: &mut Cpu) -> u32 {
    let v = arg(c, 1);
    VOLUME.store(v, std::sync::atomic::Ordering::Relaxed);
    let l = (v & 0xffff).max(v >> 16) as f32 / 65535.0;
    let db100 = if l <= 0.0 {
        -10000
    } else {
        (2000.0 * l.log10()) as i32
    };
    dsound::stream_volume(db100);
    NOERROR
}

/// waveOutPause / waveOutRestart (h)
fn pause(c: &mut Cpu) -> u32 {
    if !is_open(c) {
        return INVALHANDLE;
    }
    dsound::stream_pause(true);
    NOERROR
}
fn restart(c: &mut Cpu) -> u32 {
    if !is_open(c) {
        return INVALHANDLE;
    }
    dsound::stream_pause(false);
    NOERROR
}

/// waveOutGetPosition(h, &mmtime, size): what was played since the open or the last reset,
/// in the unit asked for (milliseconds, samples or bytes; anything else gets bytes).
fn get_position(c: &mut Cpu) -> u32 {
    if !is_open(c) {
        return INVALHANDLE;
    }
    let t = arg(c, 1);
    let (rate, align, adpcm) = {
        let g = DEV.lock().unwrap();
        let d = g.as_ref().unwrap();
        let adpcm = d
            .adpcm
            .as_ref()
            .map(|f| (f.block_align as u64, f.samples_per_block as u64));
        (d.rate as u64, (d.channels * d.bits / 8) as u64, adpcm)
    };
    let played = dsound::stream_state().1;
    let m = mem();
    // bytes of what the game wrote (ADPCM: whole blocks played)
    let bytes = match adpcm {
        Some((block, samples)) => played / samples * block,
        None => played * align,
    };
    let (kind, v) = match m.rd32(t) {
        1 => (1, played * 1000 / rate),
        2 => (2, played),
        _ => (4, bytes),
    };
    m.wr32(t, kind);
    m.wr32(t + 4, v as u32);
    NOERROR
}

/// waveOutGetDevCapsA(device, &caps, size): one stereo 16-bit device with a volume control.
fn get_dev_caps(c: &mut Cpu) -> u32 {
    let (p, n) = (arg(c, 1), arg(c, 2));
    // WAVEOUTCAPSA: mid, pid, driver version, name[32], formats, channels, reserved, support
    let mut caps = vec![0u8; 52];
    caps[0] = 1;
    caps[8..16].copy_from_slice(b"Wave Out");
    caps[40..44].copy_from_slice(&0xfffu32.to_le_bytes()); // every 8/16-bit PCM format
    caps[44] = 2;
    caps[48..52].copy_from_slice(&(0x4u32 | 0x8 | 0x20).to_le_bytes()); // volume, left/right, sample accurate
    let k = (n as usize).min(caps.len());
    mem().slice(p, k).copy_from_slice(&caps[..k]);
    NOERROR
}

/// waveOutGetErrorTextA(error, buf, n)
fn get_error_text(c: &mut Cpu) -> u32 {
    super::put_cstr(
        arg(c, 1),
        &format!("waveOut error {}", arg(c, 0)),
        arg(c, 2),
    );
    NOERROR
}

/// waveOutGetID(h, id*)
fn get_id(c: &mut Cpu) -> u32 {
    if !is_open(c) {
        return INVALHANDLE;
    }
    if arg(c, 1) != 0 {
        mem().wr32(arg(c, 1), 0);
    }
    NOERROR
}

pub const IMPORTS: &[Import] = &[
    ("waveOutGetNumDevs", 0, |_| 1),
    ("waveOutOpen", 6, open),
    ("waveOutClose", 1, close),
    ("waveOutGetID", 2, get_id),
    ("waveOutPrepareHeader", 3, prepare),
    ("waveOutUnprepareHeader", 3, unprepare),
    ("waveOutWrite", 3, write),
    ("waveOutReset", 1, reset),
    ("waveOutSetVolume", 2, set_volume),
    ("waveOutGetVolume", 2, get_volume),
    // a driver's default message handling (an installable driver's DriverProc): nothing
    ("DefDriverProc", 5, |_| 0),
    ("waveOutPause", 1, pause),
    ("waveOutRestart", 1, restart),
    ("waveOutGetPosition", 3, get_position),
    ("waveOutGetDevCapsA", 3, get_dev_caps),
    ("waveOutGetErrorTextA", 3, get_error_text),
];
