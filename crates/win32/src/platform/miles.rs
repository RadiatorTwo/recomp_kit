//! Miles Sound System (`mss32.dll`, version 5 and 6): digital samples, 2D and 3D, played from
//! guest memory through the mixer in `dsound.rs` (`dsound::Sample`).
//!
//! The 3D samples use the one provider we offer ("Miles Fast 2D Positional Audio", the
//! provider every Miles install has): a sample's place relative to the listener (at the
//! origin, looking along +z, +x to the right; nothing here moves it) gives its volume (full
//! within the minimum distance, then falling as min / distance, silent past the maximum) and
//! its pan (from x / distance).
//!
//! Sample files (`AIL_set_sample_file`) are RIFF/WAVE in guest memory: PCM plays where it is,
//! IMA ADPCM (tag 0x11) and MS ADPCM (tag 2) are decoded once into a guest block of their own.
//! RAD's movie players (Smacker, Bink) stream their sound through double buffering
//! (`AIL_sample_buffer_ready`, `AIL_load_sample_buffer`), and get these functions by
//! GetProcAddress on "MSS32.DLL". Timers are host threads calling the guest callback.
//! Streams and Redbook (CD audio) are not opened by any game yet: their close and volume
//! functions do nothing. `--ail-log 1` logs the calls.

use super::{Import, alloc, arg, free, guest_call, log, mem, new_cstr};
use recomp::rt::Cpu;
use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

fn trace() -> bool {
    static T: OnceLock<bool> = OnceLock::new();
    *T.get_or_init(|| recomp::config::env_on("AIL_LOG"))
}

macro_rules! ail_log {
    ($($t:tt)*) => { if trace() { log!($($t)*) } };
}

// sample status
const SMP_FREE: u32 = 1;
const SMP_DONE: u32 = 2;
const SMP_PLAYING: u32 = 4;
const SMP_STOPPED: u32 = 8;

/// One sample handle, 2D or 3D (the key is its guest block, which the game only passes back).
#[derive(Clone)]
struct Sample {
    data: u32,
    bytes: u32,
    rate: u32,
    channels: u32,
    bits: u32,
    /// 8-bit samples are signed (DIG_PCM_SIGN)
    signed8: bool,
    /// double buffering: the buffers loaded and not played yet, in order, and the one to fill
    /// next
    queued: VecDeque<u32>,
    fill: u32,
    /// AIL_set_sample_user_data's values
    user: [u32; 8],
    /// 0...127
    volume: u32,
    /// 0 left ... 64 centre ... 127 right (2D)
    pan: u32,
    /// 0: for ever, else times played
    loop_count: u32,
    status: u32,
    /// a 3D sample: its place and distances (max front, min front, max back, min back: the
    /// front pair for places ahead of the listener, z >= 0), and the distances' words as the
    /// game passed them (AIL_3D_sample_distances gives them back)
    three_d: bool,
    pos: [f32; 3],
    dist: [f32; 4],
    dist_raw: [u32; 4],
}

/// A distance word of AIL_set_3D_sample_distances: games written for Miles 5.0h may pass
/// integers (pushed as immediates, such as 200 and 63), not floats; read as floats they are
/// denormals far under one unit, which put every sound past its maximum distance and
/// silenced it. A word whose exponent is zero (a denormal, or 0) is taken as an integer.
fn distance(w: u32) -> f32 {
    if w & 0x7f80_0000 == 0 { w as i32 as f32 } else { f32::from_bits(w) }
}

impl Sample {
    fn new(three_d: bool) -> Sample {
        Sample {
            data: 0,
            bytes: 0,
            rate: 22050,
            channels: 1,
            bits: 16,
            signed8: false,
            queued: VecDeque::new(),
            fill: 0,
            user: [0; 8],
            volume: 127,
            pan: 64,
            loop_count: 1,
            status: SMP_DONE,
            three_d,
            pos: [0.0; 3],
            dist: [100.0, 1.0, 100.0, 1.0],
            dist_raw: [100.0f32, 1.0, 100.0, 1.0].map(f32::to_bits),
        }
    }

    /// Left and right gain: volume in proportion times the master volume; pan as Miles'
    /// linear balance, or from the place of a 3D sample.
    fn gain(&self) -> [f32; 2] {
        let master = *MASTER.lock().unwrap() as f32 / 127.0;
        let mut v = self.volume.min(127) as f32 / 127.0 * master;
        let p = if self.three_d {
            let [x, y, z] = self.pos;
            let d = (x * x + y * y + z * z).sqrt();
            let [max, min] = if z >= 0.0 {
                [self.dist[0], self.dist[1]]
            } else {
                [self.dist[2], self.dist[3]]
            };
            if d > max {
                v = 0.0;
            } else if d > min {
                v *= min.max(0.001) / d;
            }
            if d > 0.001 { 0.5 + 0.5 * (x / d) } else { 0.5 }
        } else {
            self.pan.min(127) as f32 / 127.0
        };
        [v * (2.0 * (1.0 - p)).min(1.0), v * (2.0 * p).min(1.0)]
    }

    fn start(&self, key: u32) {
        if self.data == 0 || self.bytes == 0 {
            return;
        }
        super::dsound::sample_start(
            key,
            &super::dsound::Sample {
                data: self.data,
                bytes: self.bytes,
                rate: self.rate,
                channels: self.channels,
                bits: self.bits,
                signed8: self.signed8,
                gain: self.gain(),
                loops: if self.loop_count == 0 {
                    u32::MAX
                } else {
                    self.loop_count - 1
                },
            },
        );
    }
}

static SAMPLES: Mutex<BTreeMap<u32, Sample>> = Mutex::new(BTreeMap::new());
/// The digital master volume, 0...127.
static MASTER: Mutex<u32> = Mutex::new(127);

fn with_sample<R>(h: u32, f: impl FnOnce(&mut Sample) -> R) -> Option<R> {
    SAMPLES.lock().unwrap().get_mut(&h).map(f)
}

/// Update a playing sample after a change of volume, pan, place or rate.
fn changed(h: u32) {
    let s = SAMPLES.lock().unwrap().get(&h).cloned();
    if let Some(s) = s {
        super::dsound::sample_update(h, s.gain(), s.rate);
    }
}

// ---- start-up, preferences, drivers -------------------------------------------------------------

static PREFS: Mutex<BTreeMap<u32, u32>> = Mutex::new(BTreeMap::new());

fn startup(_: &mut Cpu) -> u32 {
    ail_log!("AIL_startup");
    0
}

fn shutdown(_: &mut Cpu) -> u32 {
    ail_log!("AIL_shutdown");
    for (&h, _) in SAMPLES.lock().unwrap().iter() {
        super::dsound::sample_end(h);
    }
    for (_, t) in TIMERS.lock().unwrap().iter() {
        t.run.store(false, Ordering::Relaxed);
    }
    0
}

/// AIL_set_preference(number, value): returns the old value.
fn set_preference(c: &mut Cpu) -> u32 {
    let (n, v) = (arg(c, 0), arg(c, 1));
    ail_log!("AIL_set_preference({n}, {v:#x})");
    PREFS.lock().unwrap().insert(n, v).unwrap_or(0)
}

fn get_preference(c: &mut Cpu) -> u32 {
    let n = arg(c, 0);
    PREFS.lock().unwrap().get(&n).copied().unwrap_or(0)
}

/// The digital driver's block; +0x4c holds an IDirectSound (Nuclear Strike's movies read it).
const DRIVER_SIZE: u32 = 0x100;

/// The IDirectSound the driver hands out (one for the program).
fn direct_sound() -> u32 {
    static DS: OnceLock<u32> = OnceLock::new();
    *DS.get_or_init(super::dsound::new_direct_sound)
}

/// AIL_waveOutOpen(&driver, &waveout, device, PCMWAVEFORMAT): 0 when it opens.
fn wave_out_open(c: &mut Cpu) -> u32 {
    let (drv_p, wo_p, fmt) = (arg(c, 0), arg(c, 1), arg(c, 3));
    let m = mem();
    if fmt != 0 {
        ail_log!(
            "AIL_waveOutOpen({} Hz, {} ch, {} bits)",
            m.rd32(fmt + 4),
            m.rd16(fmt + 2),
            m.rd16(fmt + 14)
        );
    }
    let drv = alloc(DRIVER_SIZE);
    m.wr32(drv + 0x4c, direct_sound());
    m.wr32(drv_p, drv);
    if wo_p != 0 {
        m.wr32(wo_p, 0);
    }
    0
}

fn wave_out_close(c: &mut Cpu) -> u32 {
    free(arg(c, 0));
    0
}

/// AIL_digital_configuration(driver, &rate, &format, string): how the driver mixes.
fn digital_configuration(c: &mut Cpu) -> u32 {
    let (rate, format, text) = (arg(c, 1), arg(c, 2), arg(c, 3));
    let m = mem();
    if rate != 0 {
        m.wr32(rate, 44100);
    }
    if format != 0 {
        m.wr32(format, 3); // DIG_F_STEREO_16
    }
    if text != 0 {
        super::put_cstr(text, "DirectSound", 128);
    }
    0
}

/// AIL_get_DirectSound_info(sample, &IDirectSound, &IDirectSoundBuffer).
fn get_direct_sound_info(c: &mut Cpu) -> u32 {
    let (ds, dsb) = (arg(c, 1), arg(c, 2));
    let m = mem();
    if ds != 0 {
        m.wr32(ds, direct_sound());
    }
    if dsb != 0 {
        m.wr32(dsb, 0);
    }
    0
}

/// AIL_set_digital_master_volume(driver, 0...127).
fn set_digital_master_volume(c: &mut Cpu) -> u32 {
    *MASTER.lock().unwrap() = arg(c, 1).min(127);
    let hs: Vec<u32> = SAMPLES.lock().unwrap().keys().copied().collect();
    for h in hs {
        changed(h);
    }
    0
}

fn mem_alloc_lock(c: &mut Cpu) -> u32 {
    alloc(arg(c, 0).max(1))
}

fn mem_free_lock(c: &mut Cpu) -> u32 {
    let p = arg(c, 0);
    if p != 0 {
        free(p);
    }
    0
}

// ---- sample files -------------------------------------------------------------------------------

/// A sample file's sound, ready to play: (data, bytes, rate, channels, bits).
type Sound = (u32, u32, u32, u32, u32);

/// Decoded ADPCM files by their guest address and size (the game keeps them loaded).
static DECODED: Mutex<BTreeMap<(u32, u32), Sound>> = Mutex::new(BTreeMap::new());

/// The sound of a RIFF/WAVE file at `p`; None if it is none we can play.
fn wave_file(p: u32) -> Option<Sound> {
    let m = mem();
    if m.slice(p, 4) != b"RIFF" || m.slice(p + 8, 4) != b"WAVE" {
        return None;
    }
    let size = m.rd32(p + 4).saturating_add(8);
    let (mut at, end) = (p + 12, p.wrapping_add(size));
    let (mut fmt, mut data) = (None, None);
    while at + 8 <= end {
        let (id, len) = (m.slice(at, 4).to_vec(), m.rd32(at + 4));
        match &id[..] {
            b"fmt " => fmt = Some((at + 8, len)),
            b"data" => data = Some((at + 8, len.min(end - at - 8))),
            _ => {}
        }
        at = at.checked_add(8 + ((len + 1) & !1))?;
    }
    let ((f, flen), (data, bytes)) = (fmt?, data?);
    let tag = m.rd16(f);
    let channels = (m.rd16(f + 2) as u32).clamp(1, 2);
    let rate = m.rd32(f + 4).max(1);
    let bits = m.rd16(f + 14) as u32;
    match tag {
        1 => Some((data, bytes, rate, channels, if bits == 8 { 8 } else { 16 })),
        0x11 | 2 => {
            if let Some(&s) = DECODED.lock().unwrap().get(&(p, size)) {
                return Some(s);
            }
            let raw = m.slice(data, bytes as usize).to_vec();
            let pcm = if tag == 2 {
                super::adpcm::Format::parse(m.slice(f, flen as usize))?.decode(&raw)
            } else {
                let align = m.rd16(f + 12) as usize;
                ima_decode(&raw, align, channels as usize)
            };
            let n = (pcm.len() * 2) as u32;
            let out = alloc(n.max(2));
            let o = m.slice(out, n as usize);
            for (k, s) in pcm.iter().enumerate() {
                o[2 * k..2 * k + 2].copy_from_slice(&s.to_le_bytes());
            }
            let s = (out, n, rate, channels, 16);
            DECODED.lock().unwrap().insert((p, size), s);
            Some(s)
        }
        _ => {
            log!("warn: Miles sample file with format tag {tag:#x} not played");
            None
        }
    }
}

/// IMA ADPCM (tag 0x11), blocks of `align` bytes: per channel a header (sample, step index),
/// then 4-bit codes in groups of 4 bytes per channel. Interleaved 16-bit output.
fn ima_decode(raw: &[u8], align: usize, channels: usize) -> Vec<i16> {
    const STEPS: [i32; 89] = [
        7, 8, 9, 10, 11, 12, 13, 14, 16, 17, 19, 21, 23, 25, 28, 31, 34, 37, 41, 45, 50, 55, 60,
        66, 73, 80, 88, 97, 107, 118, 130, 143, 157, 173, 190, 209, 230, 253, 279, 307, 337, 371,
        408, 449, 494, 544, 598, 658, 724, 796, 876, 963, 1060, 1166, 1282, 1411, 1552, 1707, 1878,
        2066, 2272, 2499, 2749, 3024, 3327, 3660, 4026, 4428, 4871, 5358, 5894, 6484, 7132, 7845,
        8630, 9493, 10442, 11487, 12635, 13899, 15289, 16818, 18500, 20350, 22385, 24623, 27086,
        29794, 32767,
    ];
    const INDEX: [i32; 8] = [-1, -1, -1, -1, 2, 4, 6, 8];
    let mut out = Vec::new();
    if align < 4 * channels || channels == 0 {
        return out;
    }
    for block in raw.chunks(align) {
        if block.len() < 4 * channels {
            break;
        }
        let mut pred = [0i32; 2];
        let mut index = [0i32; 2];
        for ch in 0..channels {
            let h = &block[4 * ch..];
            pred[ch] = i16::from_le_bytes([h[0], h[1]]) as i32;
            index[ch] = (h[2] as i32).clamp(0, 88);
        }
        for &p in pred.iter().take(channels) {
            out.push(p as i16);
        }
        let body = &block[4 * channels..];
        // 8 samples per channel in each group of 4 bytes per channel
        let groups = body.len() / (4 * channels);
        let start = out.len();
        out.resize(start + groups * 8 * channels, 0);
        for g in 0..groups {
            for ch in 0..channels {
                let bytes = &body[(g * channels + ch) * 4..][..4];
                for (k, &b) in bytes.iter().enumerate() {
                    for (n, nib) in [b & 15, b >> 4].into_iter().enumerate() {
                        let step = STEPS[index[ch] as usize];
                        let mut diff = step >> 3;
                        if nib & 4 != 0 {
                            diff += step;
                        }
                        if nib & 2 != 0 {
                            diff += step >> 1;
                        }
                        if nib & 1 != 0 {
                            diff += step >> 2;
                        }
                        pred[ch] = if nib & 8 != 0 {
                            pred[ch] - diff
                        } else {
                            pred[ch] + diff
                        }
                        .clamp(-32768, 32767);
                        index[ch] = (index[ch] + INDEX[(nib & 7) as usize]).clamp(0, 88);
                        let i = g * 8 + k * 2 + n;
                        out[start + i * channels + ch] = pred[ch] as i16;
                    }
                }
            }
        }
    }
    out
}

/// Put a file's sound into sample `h`: 1 when it can be played, else 0.
fn set_file(h: u32, file: u32) -> u32 {
    let sound = wave_file(file);
    ail_log!("AIL_set_sample_file({h:#x}, {file:#x}) -> {sound:?}");
    let Some((data, bytes, rate, channels, bits)) = sound else {
        return 0;
    };
    super::dsound::sample_end(h);
    with_sample(h, |s| {
        (s.data, s.bytes, s.rate, s.channels, s.bits) = (data, bytes, rate, channels, bits);
        s.status = SMP_DONE;
    })
    .map_or(0, |_| 1)
}

// ---- samples, 2D and 3D -------------------------------------------------------------------------

fn new_handle(three_d: bool) -> u32 {
    let h = alloc(0x100);
    SAMPLES.lock().unwrap().insert(h, Sample::new(three_d));
    ail_log!("AIL_allocate_sample_handle(3D: {three_d}) -> {h:#x}");
    h
}

fn allocate_sample_handle(_: &mut Cpu) -> u32 {
    new_handle(false)
}

fn allocate_3d_sample_handle(_: &mut Cpu) -> u32 {
    new_handle(true)
}

fn release_sample_handle(c: &mut Cpu) -> u32 {
    let h = arg(c, 0);
    ail_log!("AIL_release_sample_handle({h:#x})");
    if SAMPLES.lock().unwrap().remove(&h).is_some() {
        super::dsound::sample_end(h);
        free(h);
    }
    0
}

fn init_sample(c: &mut Cpu) -> u32 {
    let h = arg(c, 0);
    super::dsound::sample_end(h);
    with_sample(h, |s| *s = Sample::new(s.three_d));
    0
}

/// AIL_set_sample_file(S, file, block): 1 when it can be played.
fn set_sample_file(c: &mut Cpu) -> u32 {
    set_file(arg(c, 0), arg(c, 1))
}

/// AIL_set_3D_sample_file(S, file): 1 when it can be played.
fn set_3d_sample_file(c: &mut Cpu) -> u32 {
    set_file(arg(c, 0), arg(c, 1))
}

fn set_sample_playback_rate(c: &mut Cpu) -> u32 {
    let (h, rate) = (arg(c, 0), arg(c, 1));
    with_sample(h, |s| s.rate = rate.max(1));
    changed(h);
    0
}

fn sample_playback_rate(c: &mut Cpu) -> u32 {
    with_sample(arg(c, 0), |s| s.rate).unwrap_or(0)
}

fn set_sample_volume(c: &mut Cpu) -> u32 {
    let (h, v) = (arg(c, 0), arg(c, 1));
    with_sample(h, |s| s.volume = v);
    changed(h);
    0
}

fn set_sample_pan(c: &mut Cpu) -> u32 {
    let (h, p) = (arg(c, 0), arg(c, 1));
    with_sample(h, |s| s.pan = p);
    changed(h);
    0
}

fn set_sample_loop_count(c: &mut Cpu) -> u32 {
    let n = arg(c, 1);
    with_sample(arg(c, 0), |s| s.loop_count = n);
    0
}

/// AIL_set_3D_position(object, x, y, z): a sample's place relative to the listener.
fn set_3d_position(c: &mut Cpu) -> u32 {
    let h = arg(c, 0);
    let f = |k| f32::from_bits(arg(c, k));
    let pos = [f(1), f(2), f(3)];
    with_sample(h, |s| s.pos = pos);
    changed(h);
    0
}

/// AIL_set_3D_sample_distances(S, max front, min front, max back, min back).
fn set_3d_sample_distances(c: &mut Cpu) -> u32 {
    let h = arg(c, 0);
    let raw = [arg(c, 1), arg(c, 2), arg(c, 3), arg(c, 4)];
    let dist = raw.map(distance);
    ail_log!("AIL_set_3D_sample_distances({h:#x}, {dist:?})");
    with_sample(h, |s| (s.dist, s.dist_raw) = (dist, raw));
    changed(h);
    0
}

/// AIL_3D_sample_distances(S, &max front, &min front, &max back, &min back): the words the
/// game set.
fn sample_3d_distances(c: &mut Cpu) -> u32 {
    let h = arg(c, 0);
    let raw = with_sample(h, |s| s.dist_raw).unwrap_or([0; 4]);
    let m = mem();
    for (k, v) in (1..).zip(raw) {
        let p = arg(c, k);
        if p != 0 {
            m.wr32(p, v);
        }
    }
    0
}

fn start_sample(c: &mut Cpu) -> u32 {
    let h = arg(c, 0);
    let s = with_sample(h, |s| {
        s.status = SMP_PLAYING;
        s.clone()
    });
    if let Some(s) = s {
        ail_log!(
            "AIL_start_sample({h:#x}): {} bytes at {:#x}, {} Hz, loops {}, volume {}, gain {:?}",
            s.bytes,
            s.data,
            s.rate,
            s.loop_count,
            s.volume,
            s.gain()
        );
        s.start(h);
    }
    0
}

/// AIL_stop_sample: paused where it is (AIL_resume_sample goes on).
fn stop_sample(c: &mut Cpu) -> u32 {
    let h = arg(c, 0);
    with_sample(h, |s| {
        if s.status == SMP_PLAYING {
            s.status = SMP_STOPPED;
        }
    });
    super::dsound::sample_pause(h, true);
    0
}

fn resume_sample(c: &mut Cpu) -> u32 {
    let h = arg(c, 0);
    let stopped = with_sample(h, |s| {
        let was = s.status == SMP_STOPPED;
        if was {
            s.status = SMP_PLAYING;
        }
        was
    });
    if stopped == Some(true) {
        super::dsound::sample_pause(h, false);
    }
    0
}

fn end_sample(c: &mut Cpu) -> u32 {
    let h = arg(c, 0);
    with_sample(h, |s| s.status = SMP_DONE);
    super::dsound::sample_end(h);
    0
}

fn sample_status(c: &mut Cpu) -> u32 {
    let h = arg(c, 0);
    let st = with_sample(h, |s| s.status).unwrap_or(SMP_FREE);
    if st == SMP_PLAYING && !super::dsound::sample_playing(h) {
        with_sample(h, |s| s.status = SMP_DONE);
        return SMP_DONE;
    }
    st
}

// ---- double buffering (the movie players' sound) ------------------------------------------------

// sample formats (AIL_set_sample_type) and flags
const DIG_F_16BITS_MASK: u32 = 1;
const DIG_F_STEREO_MASK: u32 = 2;
const DIG_PCM_SIGN: u32 = 1;

/// AIL_set_sample_type(S, format, flags)
fn set_sample_type(c: &mut Cpu) -> u32 {
    let (format, flags) = (arg(c, 1), arg(c, 2));
    with_sample(arg(c, 0), |s| {
        s.channels = if format & DIG_F_STEREO_MASK != 0 { 2 } else { 1 };
        s.bits = if format & DIG_F_16BITS_MASK != 0 { 16 } else { 8 };
        s.signed8 = flags & DIG_PCM_SIGN != 0;
    });
    0
}

/// AIL_set_sample_address(S, data, bytes)
fn set_sample_address(c: &mut Cpu) -> u32 {
    let (data, bytes) = (arg(c, 1), arg(c, 2));
    with_sample(arg(c, 0), |s| (s.data, s.bytes) = (data, bytes));
    0
}

/// AIL_minimum_sample_buffer_size(driver, rate, format): bytes for a streaming buffer.
fn minimum_sample_buffer_size(c: &mut Cpu) -> u32 {
    let (rate, format) = (arg(c, 1), arg(c, 2));
    let block = (1 + (format & DIG_F_16BITS_MASK)) * (1 + (format & DIG_F_STEREO_MASK) / 2);
    // 50 ms, in 2 KB steps
    ((rate * block / 20).div_ceil(2048) * 2048).max(2048)
}

/// Drop the buffers the voice has played from the queue.
fn played(h: u32, s: &mut Sample) {
    let done = super::dsound::sample_take_done(h);
    for _ in 0..done {
        s.queued.pop_front();
    }
    if !super::dsound::sample_playing(h) {
        s.queued.clear();
    }
}

/// AIL_sample_buffer_ready(S): the buffer to fill next, or -1 while both are queued.
fn sample_buffer_ready(c: &mut Cpu) -> u32 {
    let h = arg(c, 0);
    with_sample(h, |s| {
        played(h, s);
        if s.queued.len() < 2 { s.fill } else { u32::MAX }
    })
    .unwrap_or(u32::MAX)
}

/// AIL_load_sample_buffer(S, buffer, data, bytes): queued to play (0 bytes: no more).
fn load_sample_buffer(c: &mut Cpu) -> u32 {
    let (h, n, data, bytes) = (arg(c, 0), arg(c, 1), arg(c, 2), arg(c, 3));
    ail_log!("AIL_load_sample_buffer({h:#x}, {n}, {data:#x}, {bytes})");
    if bytes == 0 {
        return 0;
    }
    let start = with_sample(h, |s| {
        played(h, s);
        s.fill = (n & 1) ^ 1;
        s.queued.push_back(n);
        s.status = SMP_PLAYING;
        if super::dsound::sample_playing(h) {
            super::dsound::sample_queue(h, data, bytes);
            None
        } else {
            let mut one = s.clone();
            (one.data, one.bytes, one.loop_count) = (data, bytes, 1);
            Some(one)
        }
    });
    if let Some(Some(s)) = start {
        s.start(h);
    }
    0
}

/// AIL_sample_buffer_info(S, &pos0, &len0, &pos1, &len1): how far each buffer has played
/// (not tracked: a queued buffer counts as not started, the others as empty).
fn sample_buffer_info(c: &mut Cpu) -> u32 {
    let h = arg(c, 0);
    let queued = with_sample(h, |s| {
        played(h, s);
        s.queued.clone()
    })
    .unwrap_or_default();
    let m = mem();
    for b in 0..2u32 {
        let (pos, len) = (arg(c, 1 + 2 * b), arg(c, 2 + 2 * b));
        if pos != 0 {
            m.wr32(pos, 0);
        }
        if len != 0 {
            m.wr32(len, if queued.contains(&b) { 1 } else { 0 });
        }
    }
    0
}

/// AIL_set_sample_user_data(S, index, value)
fn set_sample_user_data(c: &mut Cpu) -> u32 {
    let (k, v) = (arg(c, 1) as usize, arg(c, 2));
    with_sample(arg(c, 0), |s| {
        if let Some(u) = s.user.get_mut(k) {
            *u = v;
        }
    });
    0
}

/// AIL_sample_user_data(S, index)
fn sample_user_data(c: &mut Cpu) -> u32 {
    let k = arg(c, 1) as usize;
    with_sample(arg(c, 0), |s| s.user.get(k).copied().unwrap_or(0)).unwrap_or(0)
}

/// AIL_register_EOB_callback(S, callback): never called (the players poll instead); the old
/// one is returned.
fn register_eob_callback(c: &mut Cpu) -> u32 {
    ail_log!("AIL_register_EOB_callback({:#x}, {:#x}) ignored", arg(c, 0), arg(c, 1));
    0
}

// ---- timers -------------------------------------------------------------------------------------

struct Timer {
    callback: u32,
    user: u32,
    hz: Arc<AtomicU32>,
    run: Arc<AtomicBool>,
}

static TIMERS: Mutex<BTreeMap<u32, Timer>> = Mutex::new(BTreeMap::new());

fn register_timer(c: &mut Cpu) -> u32 {
    let callback = arg(c, 0);
    let mut t = TIMERS.lock().unwrap();
    let id = t.keys().next_back().map_or(1, |k| k + 1);
    t.insert(
        id,
        Timer {
            callback,
            user: 0,
            hz: Arc::new(AtomicU32::new(100)),
            run: Arc::new(AtomicBool::new(false)),
        },
    );
    ail_log!("AIL_register_timer({callback:#x}) -> {id}");
    id
}

fn set_timer_user(c: &mut Cpu) -> u32 {
    let (id, user) = (arg(c, 0), arg(c, 1));
    TIMERS
        .lock()
        .unwrap()
        .get_mut(&id)
        .map_or(0, |t| std::mem::replace(&mut t.user, user))
}

fn set_timer_frequency(c: &mut Cpu) -> u32 {
    let (id, hz) = (arg(c, 0), arg(c, 1));
    if let Some(t) = TIMERS.lock().unwrap().get(&id) {
        t.hz.store(hz.max(1), Ordering::Relaxed);
    }
    0
}

/// AIL_set_timer_period(timer, microseconds)
fn set_timer_period(c: &mut Cpu) -> u32 {
    let (id, us) = (arg(c, 0), arg(c, 1));
    if let Some(t) = TIMERS.lock().unwrap().get(&id) {
        t.hz.store((1_000_000 / us.max(1)).max(1), Ordering::Relaxed);
    }
    0
}

/// AIL_start_timer: callback(user) on its own thread at the timer's frequency.
fn start_timer(c: &mut Cpu) -> u32 {
    let id = arg(c, 0);
    let t = TIMERS.lock().unwrap();
    let Some(t) = t.get(&id) else { return 0 };
    if t.run.swap(true, Ordering::Relaxed) {
        return 0;
    }
    let (callback, user, hz, run) = (t.callback, t.user, t.hz.clone(), t.run.clone());
    let stack = super::thread_stack();
    std::thread::Builder::new()
        .stack_size(64 << 20)
        .spawn(move || {
            let mut tc = super::thread_cpu(stack);
            let mut due = Instant::now();
            while run.load(Ordering::Relaxed) {
                due += Duration::from_secs_f64(1.0 / hz.load(Ordering::Relaxed) as f64);
                let now = Instant::now();
                if due > now {
                    std::thread::sleep(due - now);
                } else if now - due > Duration::from_millis(200) {
                    due = now; // far behind (a pause): no catching up
                }
                if run.load(Ordering::Relaxed) {
                    guest_call(&mut tc, callback, &[user]);
                }
            }
        })
        .expect("cannot start a timer thread");
    0
}

fn stop_timer(c: &mut Cpu) -> u32 {
    if let Some(t) = TIMERS.lock().unwrap().get(&arg(c, 0)) {
        t.run.store(false, Ordering::Relaxed);
    }
    0
}

fn release_timer_handle(c: &mut Cpu) -> u32 {
    if let Some(t) = TIMERS.lock().unwrap().remove(&arg(c, 0)) {
        t.run.store(false, Ordering::Relaxed);
    }
    0
}

// ---- 3D providers -------------------------------------------------------------------------------

/// The one provider: its handle and name.
const PROVIDER: u32 = 1;
const PROVIDER_NAME: &str = "Miles Fast 2D Positional Audio";

/// AIL_enumerate_3D_providers(&next, &provider, &name): 1 while there is one more.
fn enumerate_3d_providers(c: &mut Cpu) -> u32 {
    let (next, dest, name) = (arg(c, 0), arg(c, 1), arg(c, 2));
    let m = mem();
    if m.rd32(next) != 0 {
        return 0;
    }
    static NAME: OnceLock<u32> = OnceLock::new();
    m.wr32(next, 1);
    m.wr32(dest, PROVIDER);
    m.wr32(name, *NAME.get_or_init(|| new_cstr(PROVIDER_NAME)));
    1
}

/// AIL_open_3D_provider(provider): M3D_NOERR (0) for ours.
fn open_3d_provider(c: &mut Cpu) -> u32 {
    ail_log!("AIL_open_3D_provider({:#x})", arg(c, 0));
    if arg(c, 0) == PROVIDER { 0 } else { 1 }
}

fn close_3d_provider(_: &mut Cpu) -> u32 {
    0
}

/// AIL_set_3D_provider_preference(provider, name, &value): the old value, which we do not keep.
fn set_3d_provider_preference(c: &mut Cpu) -> u32 {
    ail_log!("AIL_set_3D_provider_preference({})", super::cstr(arg(c, 1)));
    0
}

/// AIL_3D_provider_attribute(provider, name, &value): how many samples it mixes, 0 for
/// every other attribute.
fn provider_3d_attribute(c: &mut Cpu) -> u32 {
    let name = super::cstr(arg(c, 1));
    ail_log!("AIL_3D_provider_attribute({name})");
    let v = arg(c, 2);
    if v != 0 {
        let n = if name == "Maximum supported samples" { 64 } else { 0 };
        mem().wr32(v, n);
    }
    0
}

// ---- streams and Redbook (never opened) ---------------------------------------------------------

fn nothing(_: &mut Cpu) -> u32 {
    0
}

pub const IMPORTS: &[Import] = &[
    ("_AIL_startup@0", 0, startup),
    ("_AIL_shutdown@0", 0, shutdown),
    ("_AIL_set_preference@8", 2, set_preference),
    ("_AIL_get_preference@4", 1, get_preference),
    ("_AIL_waveOutOpen@16", 4, wave_out_open),
    ("_AIL_waveOutClose@4", 1, wave_out_close),
    ("_AIL_digital_configuration@16", 4, digital_configuration),
    ("_AIL_get_DirectSound_info@12", 3, get_direct_sound_info),
    ("_AIL_set_digital_master_volume@8", 2, set_digital_master_volume),
    ("_AIL_mem_alloc_lock@4", 1, mem_alloc_lock),
    ("_AIL_mem_free_lock@4", 1, mem_free_lock),
    ("_AIL_allocate_sample_handle@4", 1, allocate_sample_handle),
    ("_AIL_release_sample_handle@4", 1, release_sample_handle),
    ("_AIL_init_sample@4", 1, init_sample),
    ("_AIL_set_sample_file@12", 3, set_sample_file),
    ("_AIL_set_sample_playback_rate@8", 2, set_sample_playback_rate),
    ("_AIL_sample_playback_rate@4", 1, sample_playback_rate),
    ("_AIL_set_sample_volume@8", 2, set_sample_volume),
    ("_AIL_set_sample_pan@8", 2, set_sample_pan),
    ("_AIL_set_sample_loop_count@8", 2, set_sample_loop_count),
    ("_AIL_start_sample@4", 1, start_sample),
    ("_AIL_stop_sample@4", 1, stop_sample),
    ("_AIL_resume_sample@4", 1, resume_sample),
    ("_AIL_end_sample@4", 1, end_sample),
    ("_AIL_sample_status@4", 1, sample_status),
    ("_AIL_enumerate_3D_providers@12", 3, enumerate_3d_providers),
    ("_AIL_open_3D_provider@4", 1, open_3d_provider),
    ("_AIL_close_3D_provider@4", 1, close_3d_provider),
    ("_AIL_set_3D_provider_preference@12", 3, set_3d_provider_preference),
    ("_AIL_3D_provider_attribute@12", 3, provider_3d_attribute),
    ("_AIL_allocate_3D_sample_handle@4", 1, allocate_3d_sample_handle),
    ("_AIL_release_3D_sample_handle@4", 1, release_sample_handle),
    ("_AIL_set_3D_sample_file@8", 2, set_3d_sample_file),
    ("_AIL_set_3D_sample_volume@8", 2, set_sample_volume),
    ("_AIL_set_3D_sample_loop_count@8", 2, set_sample_loop_count),
    ("_AIL_set_3D_sample_distances@20", 5, set_3d_sample_distances),
    ("_AIL_3D_sample_distances@20", 5, sample_3d_distances),
    ("_AIL_set_3D_position@16", 4, set_3d_position),
    ("_AIL_start_3D_sample@4", 1, start_sample),
    ("_AIL_stop_3D_sample@4", 1, stop_sample),
    ("_AIL_resume_3D_sample@4", 1, resume_sample),
    ("_AIL_end_3D_sample@4", 1, end_sample),
    ("_AIL_3D_sample_status@4", 1, sample_status),
    ("_AIL_set_sample_type@12", 3, set_sample_type),
    ("_AIL_set_sample_address@12", 3, set_sample_address),
    (
        "_AIL_minimum_sample_buffer_size@12",
        3,
        minimum_sample_buffer_size,
    ),
    ("_AIL_sample_buffer_ready@4", 1, sample_buffer_ready),
    ("_AIL_load_sample_buffer@16", 4, load_sample_buffer),
    ("_AIL_sample_buffer_info@20", 5, sample_buffer_info),
    ("_AIL_set_sample_user_data@12", 3, set_sample_user_data),
    ("_AIL_sample_user_data@8", 2, sample_user_data),
    ("_AIL_register_EOB_callback@8", 2, register_eob_callback),
    ("_AIL_serve@0", 0, nothing),
    ("_AIL_lock@0", 0, nothing),
    ("_AIL_unlock@0", 0, nothing),
    ("_AIL_register_timer@4", 1, register_timer),
    ("_AIL_set_timer_user@8", 2, set_timer_user),
    ("_AIL_set_timer_frequency@8", 2, set_timer_frequency),
    ("_AIL_set_timer_period@8", 2, set_timer_period),
    ("_AIL_start_timer@4", 1, start_timer),
    ("_AIL_stop_timer@4", 1, stop_timer),
    ("_AIL_release_timer_handle@4", 1, release_timer_handle),
    ("_AIL_close_stream@4", 1, nothing),
    ("_AIL_set_stream_loop_count@8", 2, nothing),
    ("_AIL_redbook_close@4", 1, nothing),
    ("_AIL_redbook_set_volume@8", 2, nothing),
];

#[cfg(test)]
mod tests {
    use super::*;

    /// The limiter's delay of what is mixed (`dsound::LOOKAHEAD`) at `RATE`.
    const LATE: usize = 44;
    const RATE: u32 = 22050;

    /// A RIFF/WAVE file in guest memory: 8-bit unsigned mono PCM at `RATE`.
    fn wave_8bit(data: &[u8]) -> u32 {
        let m = mem();
        let n = data.len() as u32;
        let p = alloc(44 + n);
        let mut h = Vec::new();
        h.extend_from_slice(b"RIFF");
        h.extend_from_slice(&(36 + n).to_le_bytes());
        h.extend_from_slice(b"WAVEfmt ");
        h.extend_from_slice(&16u32.to_le_bytes());
        for w in [1u16, 1] {
            h.extend_from_slice(&w.to_le_bytes());
        }
        h.extend_from_slice(&RATE.to_le_bytes());
        h.extend_from_slice(&RATE.to_le_bytes());
        for w in [1u16, 8] {
            h.extend_from_slice(&w.to_le_bytes());
        }
        h.extend_from_slice(b"data");
        h.extend_from_slice(&n.to_le_bytes());
        h.extend_from_slice(data);
        m.slice(p, h.len()).copy_from_slice(&h);
        p
    }

    fn near(a: f32, b: f32) -> bool {
        (a - b).abs() < 1e-3
    }

    /// A game's calls as it makes them (through guest memory) and what the mixer plays: a 2D
    /// sample panned left that ends by itself; 3D samples with integer distances (Miles 5.0h)
    /// in front of and behind the listener; a movie player's double buffering, the second
    /// buffer played right after the first.
    #[test]
    fn samples_into_the_mixer() {
        super::super::reserve_memory();
        let m = mem();
        let mut c = Cpu::new(m);
        c.r[recomp::rt::ESP] = alloc(0x40);
        let mut call = |f: fn(&mut Cpu) -> u32, args: &[u32]| {
            for (k, &a) in args.iter().enumerate() {
                m.wr32(c.r[recomp::rt::ESP] + 4 + 4 * k as u32, a);
            }
            f(&mut c)
        };
        // 100 frames of +0.5
        let file = wave_8bit(&[0xc0; 100]);

        // 2D, all to the left; it plays once and is done
        let s = call(allocate_sample_handle, &[0]);
        assert_eq!(call(set_sample_file, &[s, file, 0]), 1);
        call(set_sample_pan, &[s, 0]);
        call(start_sample, &[s]);
        assert_eq!(call(sample_status, &[s]), SMP_PLAYING);
        let out = super::super::dsound::mix_now(LATE + 100, RATE);
        assert!(out[LATE..].iter().all(|f| near(f[0], 0.5) && near(f[1], 0.0)), "{:?}", &out[LATE..LATE + 4]);
        assert_eq!(call(sample_status, &[s]), SMP_DONE);
        super::super::dsound::mix_now(LATE, RATE);

        // 3D: the distances as the integers 200 and 63 (front), 200 and 43 (back), given back
        // as passed; twice the minimum distance away is half as loud, from the middle
        let s = call(allocate_3d_sample_handle, &[0]);
        assert_eq!(call(set_3d_sample_file, &[s, file]), 1);
        call(set_3d_sample_distances, &[s, 200, 63, 200, 43]);
        let words = alloc(16);
        call(sample_3d_distances, &[s, words, words + 4, words + 8, words + 12]);
        assert_eq!([0, 4, 8, 12].map(|k| m.rd32(words + k)), [200, 63, 200, 43]);
        for z in [126.0f32, -86.0] {
            call(set_3d_position, &[s, 0, 0, z.to_bits()]);
            call(start_sample, &[s]);
            let out = super::super::dsound::mix_now(LATE + 50, RATE);
            assert!(out[LATE..].iter().all(|f| near(f[0], 0.25) && near(f[1], 0.25)), "z {z}: {:?}", &out[LATE..LATE + 4]);
            call(end_sample, &[s]);
            super::super::dsound::mix_now(LATE, RATE);
        }
        // past the maximum distance: silent
        call(set_3d_position, &[s, 0, 0, 201.0f32.to_bits()]);
        call(start_sample, &[s]);
        let out = super::super::dsound::mix_now(LATE + 50, RATE);
        assert!(out.iter().all(|f| *f == [0.0; 2]));
        call(end_sample, &[s]);

        // double buffering: signed 8-bit mono, buffer 0 (+0.5) then buffer 1 (-0.5)
        let s = call(allocate_sample_handle, &[0]);
        call(set_sample_type, &[s, 0, DIG_PCM_SIGN]);
        call(set_sample_pan, &[s, 127]);
        let (b0, b1) = (alloc(50), alloc(50));
        m.slice(b0, 50).fill(0x40);
        m.slice(b1, 50).fill(0xc0);
        call(load_sample_buffer, &[s, 0, b0, 50]);
        assert_eq!(call(sample_buffer_ready, &[s]), 1);
        call(load_sample_buffer, &[s, 1, b1, 50]);
        assert_eq!(call(sample_buffer_ready, &[s]), u32::MAX);
        let out = super::super::dsound::mix_now(LATE + 75, RATE);
        assert!(out[LATE..LATE + 50].iter().all(|f| near(f[1], 0.5)));
        assert!(out[LATE + 50..].iter().all(|f| near(f[1], -0.5)), "no gap between the buffers");
        // the first is played: it can be filled again
        assert_eq!(call(sample_buffer_ready, &[s]), 0);
        call(release_sample_handle, &[s]);
    }

    /// IMA ADPCM: a block's header sample first, then the codes from the low nibble on.
    #[test]
    fn ima_adpcm() {
        let pcm = ima_decode(&[0, 0, 0, 0, 0x77, 0, 0, 0], 8, 1);
        assert_eq!(pcm.len(), 9);
        assert_eq!(&pcm[..3], &[0, 11, 41]);
    }
}
