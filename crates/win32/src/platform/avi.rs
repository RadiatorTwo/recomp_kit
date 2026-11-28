//! Video for Windows, as far as games play AVI files with it themselves: AVIFIL32's stream
//! functions read the file (`AVIStreamOpenFromFileA`, `AVIStreamInfoA`, `AVIStreamReadFormat`,
//! `AVIStreamRead`), MSVFW32's decompressor turns a frame into the game's pixel format
//! (`ICLocate`, `ICDecompress`). Codecs: Cinepak (`cinepak.rs`), Indeo 4 and 5 (the `indeo`
//! crate).
//!
//! Recoil (0x463f70): opens the video stream, reads its format, finds a decompressor to its own
//! 16-bit (BI_BITFIELDS) or 24-bit format, then reads and decompresses frame after frame; the
//! sound stream (PCM) it reads in one piece and plays through DirectSound.
//!
//! POD (0x48f600): opens the file (`AVIFileOpenA`), takes every stream (`AVIFileGetStream`),
//! and lets AVIFIL32 decompress the video (`AVIStreamGetFrameOpen` with no wanted format,
//! `AVIStreamGetFrame`: a packed 24-bit DIB it copies to the screen itself); the frame to show
//! follows the clock (`AVIStreamTimeToSample`).

use super::{Import, arg, host_path, log, mem};
use recomp::rt::Cpu;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard};

const AVIERR_NODATA: u32 = 0x8004_4071;
const AVIERR_FILEOPEN: u32 = 0x8004_4067;
const AVIERR_BUFFERTOOSMALL: u32 = 0x8004_4074;
const AVIERR_BADPARAM: u32 = 0x8004_4066;
const ICERR_OK: u32 = 0;
const ICERR_BADFORMAT: u32 = (-2i32) as u32;

/// One stream of an AVI file.
struct Stream {
    /// `strh`: type, handler, flags, priority/language, initial frames, scale, rate, start,
    /// length, suggested buffer size, quality, sample size (the AVISTREAMINFO fields)
    header: Vec<u8>,
    /// `strf`: BITMAPINFOHEADER or WAVEFORMATEX
    format: Vec<u8>,
    /// the data chunks in order (video: one frame each)
    chunks: Vec<(usize, usize)>,
    /// the whole file
    file: Arc<Vec<u8>>,
}

impl Stream {
    fn u32(&self, at: usize) -> u32 {
        self.header
            .get(at..at + 4)
            .map_or(0, |b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    fn kind(&self) -> u32 {
        self.u32(0)
    }

    fn sample_size(&self) -> u32 {
        // audio: the format's block align
        if self.kind() == u32::from_le_bytes(*b"auds") && self.format.len() >= 14 {
            return u16::from_le_bytes([self.format[12], self.format[13]]).max(1) as u32;
        }
        self.u32(0x2c)
    }

    /// Samples (frames, or audio blocks).
    fn length(&self) -> u32 {
        match self.sample_size() {
            0 => self.chunks.len() as u32,
            s => (self.chunks.iter().map(|c| c.1).sum::<usize>() / s as usize) as u32,
        }
    }

    /// The bytes of samples `start..start + n`.
    fn read(&self, start: u32, n: u32) -> Vec<u8> {
        let f = &self.file;
        match self.sample_size() {
            0 => self
                .chunks
                .get(start as usize)
                .map_or(Vec::new(), |&(at, len)| f[at..at + len].to_vec()),
            s => {
                let (from, to) = (
                    start as usize * s as usize,
                    (start + n) as usize * s as usize,
                );
                let mut out = Vec::with_capacity(to - from);
                let mut pos = 0;
                for &(at, len) in &self.chunks {
                    let (a, b) = (from.max(pos), to.min(pos + len));
                    if a < b {
                        out.extend_from_slice(&f[at + a - pos..at + b - pos]);
                    }
                    pos += len;
                }
                out
            }
        }
    }
}

/// The streams of an AVI file: RIFF 'AVI ', LIST 'hdrl' with a LIST 'strl' per stream
/// (strh, strf), LIST 'movi' with the data chunks ('00dc', '01wb': stream number, type).
fn parse(file: Arc<Vec<u8>>) -> Vec<Stream> {
    parse_file(file).1
}

/// The file's main header (`avih`) and its streams.
fn parse_file(file: Arc<Vec<u8>>) -> (Vec<u8>, Vec<Stream>) {
    let d = &file[..];
    let mut avih = Vec::new();
    let mut streams: Vec<Stream> = Vec::new();
    let mut chunks: Vec<Vec<(usize, usize)>> = Vec::new();
    // walk chunks in [at, end), going into LISTs
    fn walk(d: &[u8], at: usize, end: usize, f: &mut dyn FnMut(&[u8; 4], usize, usize)) {
        let mut at = at;
        while at + 8 <= end {
            let id: [u8; 4] = d[at..at + 4].try_into().unwrap();
            let size = u32::from_le_bytes(d[at + 4..at + 8].try_into().unwrap()) as usize;
            let body = (at + 8, (at + 8 + size).min(end));
            if &id == b"LIST" || &id == b"RIFF" {
                walk(d, body.0 + 4, body.1, f);
            } else {
                f(&id, body.0, body.1 - body.0);
            }
            at = body.0 + size + (size & 1);
        }
    }
    if d.len() < 12 || &d[0..4] != b"RIFF" || &d[8..12] != b"AVI " {
        return (avih, streams);
    }
    walk(d, 12, d.len(), &mut |id, at, len| match id {
        b"avih" => avih = d[at..at + len].to_vec(),
        b"strh" => {
            streams.push(Stream {
                header: d[at..at + len].to_vec(),
                format: Vec::new(),
                chunks: Vec::new(),
                file: Arc::clone(&file),
            });
            chunks.push(Vec::new());
        }
        b"strf" => {
            if let Some(s) = streams.last_mut() {
                s.format = d[at..at + len].to_vec();
            }
        }
        _ if id[0].is_ascii_digit() && id[1].is_ascii_digit() => {
            let n = ((id[0] - b'0') * 10 + (id[1] - b'0')) as usize;
            if let Some(c) = chunks.get_mut(n) {
                c.push((at, len));
            }
        }
        _ => {}
    });
    for (s, c) in streams.iter_mut().zip(chunks) {
        s.chunks = c;
    }
    (avih, streams)
}

/// A decompressor.
enum Codec {
    Cinepak(super::cinepak::Decoder),
    Indeo(Box<indeo::Decoder>),
}

impl Codec {
    /// A decompressor for a video of this compression and size.
    fn new(comp: u32, w: u32, h: u32) -> Option<Codec> {
        Some(match &comp.to_le_bytes() {
            b"cvid" | b"CVID" => Codec::Cinepak(super::cinepak::Decoder::new(w, h)),
            b"IV41" | b"iv41" => Codec::Indeo(Box::new(indeo::Decoder::indeo4(w, h))),
            b"IV50" | b"iv50" => Codec::Indeo(Box::new(indeo::Decoder::new(w, h))),
            f => {
                log!("warn: no decompressor for {}", String::from_utf8_lossy(f));
                return None;
            }
        })
    }

    /// Decode one frame (an empty one leaves the picture as it is).
    fn decode(&mut self, data: &[u8]) {
        if data.is_empty() {
            return;
        }
        match self {
            Codec::Cinepak(d) => {
                d.decode(data);
            }
            Codec::Indeo(d) => {
                if let Err(e) = d.decode(data) {
                    log!("warn: Indeo frame: {e}");
                }
            }
        }
    }

    /// The picture as 0x00RRGGBB, `w` x `h` (what the stream's header says).
    fn picture(&self, rgb: &mut Vec<u32>, w: usize, h: usize) {
        match self {
            Codec::Cinepak(d) => {
                rgb.clear();
                rgb.extend_from_slice(d.pixels());
            }
            Codec::Indeo(d) => {
                rgb.resize(w * h, 0);
                if (d.width() as usize, d.height() as usize) == (w, h) {
                    d.to_rgb(rgb);
                }
            }
        }
        rgb.resize(w * h, 0);
    }
}

/// The video codecs this layer decodes, as Windows registers them: SYSTEM.INI [Drivers32]
/// `VIDC.<fourcc>` = the driver DLL in the system folder.
const CODEC_DRIVERS: &[(&str, &str)] = &[
    ("VIDC.CVID", "iccvid.dll"),
    ("VIDC.IV41", "ir41_32.dll"),
    ("VIDC.IV50", "ir50_32.dll"),
];

/// SYSTEM.INI [Drivers32]'s entry for an installed codec (games check it before they play).
pub fn codec_driver(key: &str) -> Option<&'static str> {
    CODEC_DRIVERS
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(key))
        .map(|&(_, dll)| dll)
}

/// Whether a guest path names one of the codecs' driver DLLs in the system folder: they
/// "exist" (games look for the file, never load it).
pub fn is_codec_dll(path: &str) -> bool {
    let path = path.replace('/', "\\");
    let Some((dir, name)) = path.rsplit_once('\\') else {
        return false;
    };
    dir.eq_ignore_ascii_case(r"C:\WINDOWS\SYSTEM")
        && CODEC_DRIVERS
            .iter()
            .any(|(_, dll)| dll.eq_ignore_ascii_case(name))
}

/// An open AVI file (AVIFileOpenA): its main header and streams.
struct File {
    avih: Vec<u8>,
    streams: Vec<Arc<Stream>>,
}

/// AVIStreamGetFrameOpen's object: the stream's decompressor and the DIB it fills.
struct GetFrame {
    stream: Arc<Stream>,
    codec: Codec,
    /// the frame decoded last
    pos: Option<u32>,
    /// guest memory: BITMAPINFOHEADER, then 24-bit pixels, bottom row first
    dib: u32,
    width: usize,
    height: usize,
}

struct State {
    streams: BTreeMap<u32, Arc<Stream>>,
    files: BTreeMap<u32, File>,
    get_frames: BTreeMap<u32, GetFrame>,
    codecs: BTreeMap<u32, Codec>,
    next: u32,
    /// the size of what AVIStreamRead last put at each buffer (ICDecompress gets no size)
    read_size: BTreeMap<u32, usize>,
    /// a frame decoded as 0x00RRGGBB, reused
    rgb: Vec<u32>,
}

static STATE: Mutex<State> = Mutex::new(State {
    streams: BTreeMap::new(),
    files: BTreeMap::new(),
    get_frames: BTreeMap::new(),
    codecs: BTreeMap::new(),
    next: 1,
    read_size: BTreeMap::new(),
    rgb: Vec::new(),
});

fn st() -> MutexGuard<'static, State> {
    STATE.lock().unwrap_or_else(|e| e.into_inner())
}

/// Handles for streams, decompressors, files and frame getters (the game only passes them
/// back).
const STREAM_BASE: u32 = 0x7a00_0000;
const CODEC_BASE: u32 = 0x7b00_0000;
const FILE_BASE: u32 = 0x7c00_0000;
const GETFRAME_BASE: u32 = 0x7d00_0000;

fn with_stream<R>(h: u32, f: impl FnOnce(&Stream) -> R) -> Option<R> {
    let s = st().streams.get(&h).cloned()?;
    Some(f(&s))
}

/// AVIStreamOpenFromFileA(out stream, file, type, which of that type, mode, handler)
fn stream_open_from_file(c: &mut Cpu) -> u32 {
    let (out, name, kind, which) = (arg(c, 0), super::cstr(arg(c, 1)), arg(c, 2), arg(c, 3));
    let m = mem();
    if out != 0 {
        m.wr32(out, 0);
    }
    let path = host_path(&name);
    let Ok(data) = std::fs::read(&path) else {
        log!("AVI {name}: not found");
        return AVIERR_FILEOPEN;
    };
    let mut streams = parse(Arc::new(data));
    let found = (0..streams.len())
        .filter(|&k| kind == 0 || streams[k].kind() == kind)
        .nth(which as usize);
    let Some(k) = found else {
        return AVIERR_NODATA;
    };
    let s = streams.swap_remove(k);
    let mut g = st();
    let h = STREAM_BASE + g.next;
    g.next += 1;
    g.streams.insert(h, Arc::new(s));
    if out != 0 {
        m.wr32(out, h);
    }
    0
}

fn stream_release(c: &mut Cpu) -> u32 {
    st().streams.remove(&arg(c, 0));
    0
}

/// AVIStreamInfoA(stream, AVISTREAMINFOA*, size)
fn stream_info(c: &mut Cpu) -> u32 {
    let (h, p, size) = (arg(c, 0), arg(c, 1), arg(c, 2));
    let m = mem();
    with_stream(h, |s| {
        let mut info = vec![0u8; 0x8c];
        let mut put = |at: usize, v: u32| info[at..at + 4].copy_from_slice(&v.to_le_bytes());
        put(0x00, s.kind());
        put(0x04, s.u32(4));
        put(0x08, s.u32(8));
        put(0x10, s.u32(0xc)); // priority, language
        put(0x14, s.u32(0x14).max(1)); // scale
        put(0x18, s.u32(0x18)); // rate
        put(0x1c, s.u32(0x1c)); // start
        put(0x20, s.length());
        put(0x24, s.u32(0x10)); // initial frames
        put(
            0x28,
            s.u32(0x24)
                .max(s.chunks.iter().map(|c| c.1).max().unwrap_or(0) as u32),
        );
        put(0x2c, s.u32(0x28)); // quality
        put(0x30, s.sample_size());
        // the frame rectangle: from the video's size
        if s.kind() == u32::from_le_bytes(*b"vids") && s.format.len() >= 12 {
            put(0x3c, u32::from_le_bytes(s.format[4..8].try_into().unwrap()));
            put(
                0x40,
                u32::from_le_bytes(s.format[8..12].try_into().unwrap()),
            );
        }
        let n = (size as usize).min(info.len());
        m.slice(p, n).copy_from_slice(&info[..n]);
        0
    })
    .unwrap_or(AVIERR_BADPARAM)
}

fn stream_length(c: &mut Cpu) -> u32 {
    with_stream(arg(c, 0), |s| s.length()).unwrap_or(u32::MAX)
}

/// AVIStreamReadFormat(stream, position, buffer or 0, in/out size)
fn stream_read_format(c: &mut Cpu) -> u32 {
    let (h, p, size) = (arg(c, 0), arg(c, 2), arg(c, 3));
    let m = mem();
    with_stream(h, |s| {
        let have = m.rd32(size) as usize;
        if p != 0 {
            let n = have.min(s.format.len());
            m.slice(p, n).copy_from_slice(&s.format[..n]);
        }
        m.wr32(size, s.format.len() as u32);
        0
    })
    .unwrap_or(AVIERR_BADPARAM)
}

/// AVIStreamRead(stream, start, samples (-1: what is convenient), buffer, size, out bytes,
/// out samples)
fn stream_read(c: &mut Cpu) -> u32 {
    let (h, start, n, buf, size, out_bytes, out_samples) = (
        arg(c, 0),
        arg(c, 1),
        arg(c, 2),
        arg(c, 3),
        arg(c, 4),
        arg(c, 5),
        arg(c, 6),
    );
    let m = mem();
    let Some(s) = st().streams.get(&h).cloned() else {
        return AVIERR_BADPARAM;
    };
    let len = s.length();
    let n = if n == u32::MAX {
        if s.sample_size() == 0 {
            1
        } else {
            (size / s.sample_size()).max(1)
        }
    } else {
        n
    };
    let n = n.min(len.saturating_sub(start));
    let data = s.read(start, n);
    if buf != 0 && data.len() > size as usize {
        return AVIERR_BUFFERTOOSMALL;
    }
    if buf != 0 {
        m.slice(buf, data.len()).copy_from_slice(&data);
        st().read_size.insert(buf, data.len());
    }
    if out_bytes != 0 {
        m.wr32(out_bytes, data.len() as u32);
    }
    if out_samples != 0 {
        m.wr32(out_samples, n);
    }
    0
}

fn ret0(_: &mut Cpu) -> u32 {
    0
}

/// A BITMAPINFOHEADER's size and compression.
fn bitmap(p: u32) -> (u32, u32, u32) {
    let m = mem();
    (m.rd32(p + 4), m.rd32(p + 8), m.rd32(p + 16))
}

/// ICLocate(type, handler, input format, output format, mode): a decompressor for the input's
/// compression; the output is any RGB the game asks for.
fn ic_locate(c: &mut Cpu) -> u32 {
    let input = arg(c, 2);
    if input == 0 {
        return 0;
    }
    let (w, h, comp) = bitmap(input);
    let Some(codec) = Codec::new(comp, w, (h as i32).unsigned_abs()) else {
        return 0;
    };
    let mut g = st();
    let id = CODEC_BASE + g.next;
    g.next += 1;
    g.codecs.insert(id, codec);
    id
}

fn ic_close(c: &mut Cpu) -> u32 {
    st().codecs.remove(&arg(c, 0));
    ICERR_OK
}

/// ICSendMessage(decompressor, message, p1, p2): begin / end and the queries answer OK.
fn ic_send_message(_: &mut Cpu) -> u32 {
    ICERR_OK
}

/// ICDecompress(decompressor, flags, input format, data, output format, pixels): cdecl.
fn ic_decompress(c: &mut Cpu) -> u32 {
    let (id, data, out_fmt, bits) = (arg(c, 0), arg(c, 3), arg(c, 4), arg(c, 5));
    let m = mem();
    let mut g = st();
    let size = g.read_size.get(&data).copied().unwrap_or(0);
    let input = m.slice(data, size).to_vec();
    let State { codecs, rgb, .. } = &mut *g;
    let Some(codec) = codecs.get_mut(&id) else {
        return ICERR_BADFORMAT;
    };
    codec.decode(&input);
    let (ow, oh, _) = bitmap(out_fmt);
    let (w, h) = (ow as usize, (oh as i32).unsigned_abs() as usize);
    codec.picture(rgb, w, h);
    write_pixels(rgb, w, h, out_fmt, bits);
    ICERR_OK
}

/// AVIFileOpenA(out file, name, mode, handler).
fn file_open(c: &mut Cpu) -> u32 {
    let (out, name) = (arg(c, 0), super::cstr(arg(c, 1)));
    let m = mem();
    if out != 0 {
        m.wr32(out, 0);
    }
    let Ok(data) = std::fs::read(host_path(&name)) else {
        log!("AVI {name}: not found");
        return AVIERR_FILEOPEN;
    };
    if super::trace_api() {
        log!("AVIFileOpenA {name}");
    }
    let (avih, streams) = parse_file(Arc::new(data));
    if streams.is_empty() {
        log!("AVI {name}: no streams");
        return AVIERR_FILEOPEN;
    }
    let mut g = st();
    let h = FILE_BASE + g.next;
    g.next += 1;
    let streams = streams.into_iter().map(Arc::new).collect();
    g.files.insert(h, File { avih, streams });
    if out != 0 {
        m.wr32(out, h);
    }
    0
}

fn file_release(c: &mut Cpu) -> u32 {
    st().files.remove(&arg(c, 0));
    0
}

/// AVIFileInfoA(file, AVIFILEINFOA*, size): from the main header.
fn file_info(c: &mut Cpu) -> u32 {
    let (h, p, size) = (arg(c, 0), arg(c, 1), arg(c, 2));
    let g = st();
    let Some(f) = g.files.get(&h) else {
        return AVIERR_BADPARAM;
    };
    let hdr = |at: usize| {
        f.avih
            .get(at..at + 4)
            .map_or(0, |b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    };
    let mut info = vec![0u8; 0x6c];
    let mut put = |at: usize, v: u32| info[at..at + 4].copy_from_slice(&v.to_le_bytes());
    put(0x00, hdr(4)); // max bytes per second
    put(0x04, hdr(12)); // flags
    put(0x08, 3); // caps: can read, can write
    put(0x0c, f.streams.len() as u32);
    put(0x10, hdr(28)); // suggested buffer size
    put(0x14, hdr(32)); // width
    put(0x18, hdr(36)); // height
    put(0x1c, hdr(0).max(1)); // scale: microseconds per frame
    put(0x20, 1_000_000); // rate
    put(0x24, hdr(16)); // length in frames
    let name = b"AVI";
    info[0x2c..0x2c + name.len()].copy_from_slice(name);
    let n = (size as usize).min(info.len());
    mem().slice(p, n).copy_from_slice(&info[..n]);
    0
}

/// AVIFileGetStream(file, out stream, type (0: any), which of that type).
fn file_get_stream(c: &mut Cpu) -> u32 {
    let (h, out, kind, which) = (arg(c, 0), arg(c, 1), arg(c, 2), arg(c, 3));
    let m = mem();
    m.wr32(out, 0);
    let mut g = st();
    let Some(f) = g.files.get(&h) else {
        return AVIERR_BADPARAM;
    };
    let Some(s) = f
        .streams
        .iter()
        .filter(|s| kind == 0 || s.kind() == kind)
        .nth(which as usize)
        .cloned()
    else {
        return AVIERR_NODATA;
    };
    let sh = STREAM_BASE + g.next;
    g.next += 1;
    g.streams.insert(sh, s);
    m.wr32(out, sh);
    0
}

/// AVIStreamStart: the first sample.
fn stream_start(c: &mut Cpu) -> u32 {
    with_stream(arg(c, 0), |s| s.u32(0x1c)).unwrap_or(u32::MAX)
}

/// The stream's rate as (scale, rate): samples per second = rate / scale.
fn rate(s: &Stream) -> (i64, i64) {
    (s.u32(0x14).max(1) as i64, s.u32(0x18).max(1) as i64)
}

/// AVIStreamSampleToTime(stream, sample): milliseconds.
fn stream_sample_to_time(c: &mut Cpu) -> u32 {
    let sample = arg(c, 1) as i32 as i64;
    with_stream(arg(c, 0), |s| {
        let (scale, rate) = rate(s);
        (sample * scale * 1000 / rate) as i32 as u32
    })
    .unwrap_or(u32::MAX)
}

/// AVIStreamTimeToSample(stream, milliseconds): the sample shown at that time.
fn stream_time_to_sample(c: &mut Cpu) -> u32 {
    let time = arg(c, 1) as i32 as i64;
    with_stream(arg(c, 0), |s| {
        let (scale, rate) = rate(s);
        (time * rate / (scale * 1000)) as i32 as u32
    })
    .unwrap_or(u32::MAX)
}

/// AVIStreamGetFrameOpen(stream, wanted format or null): a decompressor to a 24-bit DIB of
/// the video's size (what the game gets for "any format").
fn get_frame_open(c: &mut Cpu) -> u32 {
    let (h, wanted) = (arg(c, 0), arg(c, 1));
    let Some(stream) = st().streams.get(&h).cloned() else {
        return 0;
    };
    if stream.format.len() < 20 {
        return 0;
    }
    let fmt = |at: usize| u32::from_le_bytes(stream.format[at..at + 4].try_into().unwrap());
    let (w, hh, comp) = (fmt(4), (fmt(8) as i32).unsigned_abs(), fmt(16));
    if wanted != 0 {
        let m = mem();
        let bpp = m.rd16(wanted + 14);
        if (m.rd32(wanted + 16), bpp) != (0, 24) && bpp != 0 {
            log!("warn: AVIStreamGetFrameOpen: wanted {bpp} bits, giving 24");
        }
    }
    let Some(codec) = Codec::new(comp, w, hh) else {
        return 0;
    };
    let (wu, hu) = (w as usize, hh as usize);
    let stride = (wu * 3 + 3) & !3;
    let dib = super::alloc((40 + stride * hu) as u32);
    if dib == 0 {
        return 0;
    }
    let m = mem();
    m.wr32(dib, 40);
    m.wr32(dib + 4, w);
    m.wr32(dib + 8, hh); // positive: bottom row first
    m.wr16(dib + 12, 1);
    m.wr16(dib + 14, 24);
    m.wr32(dib + 20, (stride * hu) as u32);
    let mut g = st();
    let id = GETFRAME_BASE + g.next;
    g.next += 1;
    g.get_frames.insert(
        id,
        GetFrame {
            stream,
            codec,
            pos: None,
            dib,
            width: wu,
            height: hu,
        },
    );
    id
}

/// AVIStreamGetFrame(getter, position): the frame as a packed DIB (header, pixels). Frames
/// between the last one and this are decoded too (inter frames need them); going back starts
/// again at the first frame.
fn get_frame(c: &mut Cpu) -> u32 {
    let (id, pos) = (arg(c, 0), arg(c, 1));
    let mut g = st();
    let State {
        get_frames, rgb, ..
    } = &mut *g;
    let Some(gf) = get_frames.get_mut(&id) else {
        return 0;
    };
    let start = gf.stream.u32(0x1c);
    let Some(want) = pos.checked_sub(start) else {
        return 0;
    };
    let last = gf.stream.chunks.len() as u32;
    if last == 0 {
        return 0;
    }
    let want = want.min(last - 1);
    let from = match gf.pos {
        Some(p) if p <= want => p + 1,
        _ => {
            let (w, h) = (gf.width as u32, gf.height as u32);
            let comp = u32::from_le_bytes(gf.stream.format[16..20].try_into().unwrap());
            match Codec::new(comp, w, h) {
                Some(codec) => gf.codec = codec,
                None => return 0,
            }
            0
        }
    };
    for n in from..=want {
        let (at, len) = gf.stream.chunks[n as usize];
        gf.codec.decode(&gf.stream.file[at..at + len]);
    }
    if gf.pos != Some(want) {
        gf.pos = Some(want);
        gf.codec.picture(rgb, gf.width, gf.height);
        write_pixels(rgb, gf.width, gf.height, gf.dib, gf.dib + 40);
    }
    gf.dib
}

fn get_frame_close(c: &mut Cpu) -> u32 {
    if let Some(gf) = st().get_frames.remove(&arg(c, 0)) {
        super::free(gf.dib);
    }
    0
}

/// Put an 0x00RRGGBB picture into a DIB: 16 bits (BI_RGB 555, or BI_BITFIELDS with the masks
/// after the header), 24 or 32; bottom row first for a positive height.
fn write_pixels(rgb: &[u32], w: usize, h: usize, fmt: u32, bits: u32) {
    let m = mem();
    let height = m.rd32(fmt + 8) as i32;
    let bpp = m.rd16(fmt + 14) as usize;
    let comp = m.rd32(fmt + 16);
    let stride = (w * bpp / 8 + 3) & !3;
    let out = m.slice(bits, stride * h);
    let (rm, gm, bm) = if comp == 3 {
        (m.rd32(fmt + 40), m.rd32(fmt + 44), m.rd32(fmt + 48))
    } else {
        (0x7c00, 0x03e0, 0x001f)
    };
    // a mask as (shift of its top bit from bit 7, bits): 8-bit channel to field
    let field = |mask: u32| {
        let top = 31 - mask.leading_zeros() as i32;
        let n = mask.count_ones() as i32;
        (top - 7, n)
    };
    let (rf, gf, bf) = (field(rm), field(gm), field(bm));
    let put = |v: u32, (sh, n): (i32, i32), mask: u32| {
        let v = v & (0xff << (8 - n.min(8))) as u32;
        (if sh >= 0 { v << sh } else { v >> -sh }) & mask
    };
    for y in 0..h {
        let row = if height > 0 { h - 1 - y } else { y };
        let line = &mut out[row * stride..][..w * bpp / 8];
        let src = &rgb[y * w..][..w];
        match bpp {
            16 => {
                for (o, &p) in line.chunks_exact_mut(2).zip(src) {
                    let v = put(p >> 16 & 0xff, rf, rm)
                        | put(p >> 8 & 0xff, gf, gm)
                        | put(p & 0xff, bf, bm);
                    o.copy_from_slice(&(v as u16).to_le_bytes());
                }
            }
            24 => {
                for (o, &p) in line.chunks_exact_mut(3).zip(src) {
                    o.copy_from_slice(&[p as u8, (p >> 8) as u8, (p >> 16) as u8]);
                }
            }
            32 => {
                for (o, &p) in line.chunks_exact_mut(4).zip(src) {
                    o.copy_from_slice(&p.to_le_bytes());
                }
            }
            _ => return,
        }
    }
}

pub const IMPORTS: &[Import] = &[
    ("AVIFileInit", 0, ret0),
    ("AVIFileExit", 0, ret0),
    ("AVIStreamOpenFromFileA", 6, stream_open_from_file),
    ("AVIStreamRelease", 1, stream_release),
    ("AVIStreamInfoA", 3, stream_info),
    ("AVIStreamLength", 1, stream_length),
    ("AVIStreamReadFormat", 4, stream_read_format),
    ("AVIStreamRead", 7, stream_read),
    ("AVIStreamStart", 1, stream_start),
    ("AVIStreamSampleToTime", 2, stream_sample_to_time),
    ("AVIStreamTimeToSample", 2, stream_time_to_sample),
    ("AVIFileOpenA", 4, file_open),
    ("AVIFileRelease", 1, file_release),
    ("AVIFileInfoA", 3, file_info),
    ("AVIFileGetStream", 4, file_get_stream),
    ("AVIStreamGetFrameOpen", 2, get_frame_open),
    ("AVIStreamGetFrame", 2, get_frame),
    ("AVIStreamGetFrameClose", 1, get_frame_close),
    ("ICLocate", 5, ic_locate),
    ("ICClose", 1, ic_close),
    ("ICSendMessage", 4, ic_send_message),
    // cdecl: the caller removes the arguments
    ("ICDecompress", -1, ic_decompress),
];

#[cfg(test)]
mod tests {
    use super::*;

    /// The sound of POD's intro (MS ADPCM) decodes as FFmpeg decodes it. Needs the game files
    /// and an `ffmpeg` on the PATH.
    #[test]
    #[ignore = "needs POD's videos in game_files and ffmpeg"]
    fn adpcm_like_ffmpeg() {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../game_files/POD/DATA/BINARY/VIDEO/INTROPOD.AVI"
        );
        let streams = parse(Arc::new(std::fs::read(path).unwrap()));
        let audio = streams
            .iter()
            .find(|s| s.kind() == u32::from_le_bytes(*b"auds"))
            .unwrap();
        let fmt = super::super::adpcm::Format::parse(&audio.format).unwrap();
        // all bytes, the cut-off block at the end too
        let ours = fmt.decode(&audio.read(0, audio.length() + 1));
        let out = std::process::Command::new("ffmpeg")
            .args([
                "-v", "error", "-i", path, "-map", "0:a:0", "-f", "s16le", "-",
            ])
            .output()
            .unwrap();
        let theirs: Vec<i16> = out
            .stdout
            .chunks_exact(2)
            .map(|b| i16::from_le_bytes([b[0], b[1]]))
            .collect();
        assert!(!ours.is_empty());
        let n = ours.len().min(theirs.len());
        let first = (0..n).find(|&i| ours[i] != theirs[i]);
        assert_eq!(first, None, "{} / {} samples", ours.len(), theirs.len());
        assert_eq!(ours.len(), theirs.len());
    }
}
