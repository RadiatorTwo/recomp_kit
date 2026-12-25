//! WINMM's mmio: the RIFF file functions games load (and some save) their WAV files with
//! (from rustschweine, writing added for Test Drive 4). Files are read and written directly;
//! mmioGetInfo / mmioAdvance give a buffer of our own for reading through it. Writing is only
//! inside the game folder.

use super::vfs::{self, GuestFile, Place};
use super::{Import, alloc, arg, cstr, log, mem};
use recomp::rt::Cpu;
use std::collections::BTreeMap;
use std::io::{Read, Seek, SeekFrom, Write};
use std::sync::{Mutex, MutexGuard};

const MMSYSERR_INVALHANDLE: u32 = 5;
const MMIOERR_CHUNKNOTFOUND: u32 = 265;
const MMIOERR_CANNOTWRITE: u32 = 267;

// mmioOpenA's flags
const MMIO_WRITE: u32 = 1;
const MMIO_READWRITE: u32 = 2;
const MMIO_CREATE: u32 = 0x1000;
// MMCKINFO's dwFlags: the chunk's size is written when it is left (mmioAscend)
const MMIO_DIRTY: u32 = 0x1000_0000;

const BUF_SIZE: u32 = 0x1_0000;

struct File {
    f: GuestFile,
    /// the guest buffer of mmioGetInfo, and the file position its first byte came from
    buf: u32,
    buf_at: u64,
}

static FILES: Mutex<BTreeMap<u32, File>> = Mutex::new(BTreeMap::new());

fn files() -> MutexGuard<'static, BTreeMap<u32, File>> {
    FILES.lock().unwrap_or_else(|e| e.into_inner())
}

fn fourcc(s: &[u8; 4]) -> u32 {
    u32::from_le_bytes(*s)
}

/// mmioOpenA(name, info, flags): reading, or writing inside the game folder.
fn mmio_open(c: &mut Cpu) -> u32 {
    let (name, flags) = (cstr(arg(c, 0)), arg(c, 2));
    let write = flags & (MMIO_WRITE | MMIO_READWRITE) != 0 || flags & MMIO_CREATE != 0;
    let path = match vfs::resolve(&name) {
        Place::Host(p) => p,
        // a file in a CD image: read where it lies
        Place::Image { disc, path } => {
            let found = if write { None } else { vfs::open(disc, &path) };
            let Some(f) = found else {
                log!("mmioOpenA {name}: CD {} {path}: cannot open", disc + 1);
                return 0;
            };
            if super::trace_api() {
                log!("mmioOpenA {name}: CD {} {path}", disc + 1);
            }
            return add(GuestFile::Image(f));
        }
    };
    let opened = if write {
        if !super::kernel32::inside_game(&path) {
            log!("mmioOpenA {name}: writing outside the game folder refused");
            return 0;
        }
        std::fs::OpenOptions::new()
            .read(flags & MMIO_READWRITE != 0)
            .write(true)
            .create(flags & MMIO_CREATE != 0)
            .truncate(flags & MMIO_CREATE != 0)
            .open(&path)
    } else {
        std::fs::File::open(&path)
    };
    let Ok(f) = opened else {
        if super::trace_api() {
            log!("mmioOpenA {name}: cannot open");
        }
        return 0;
    };
    add(GuestFile::Host(f))
}

/// A new handle for an opened file.
fn add(f: GuestFile) -> u32 {
    let mut t = files();
    let h = t.keys().next_back().map_or(0x4d00, |k| k + 4);
    t.insert(
        h,
        File {
            f,
            buf: 0,
            buf_at: 0,
        },
    );
    h
}

fn mmio_close(c: &mut Cpu) -> u32 {
    match files().remove(&arg(c, 0)) {
        Some(f) => {
            if f.buf != 0 {
                super::free(f.buf);
            }
            0
        }
        None => MMSYSERR_INVALHANDLE,
    }
}

fn read_into(f: &mut GuestFile, dst: &mut [u8]) -> usize {
    let mut got = 0;
    while got < dst.len() {
        match f.read(&mut dst[got..]) {
            Ok(0) | Err(_) => break,
            Ok(k) => got += k,
        }
    }
    got
}

/// mmioRead(h, buffer, n): the bytes read, -1 for a bad handle.
fn mmio_read(c: &mut Cpu) -> u32 {
    let (h, buf, n) = (arg(c, 0), arg(c, 1), arg(c, 2));
    let _memory = super::hold_memory();
    let mut t = files();
    let Some(f) = t.get_mut(&h) else {
        return u32::MAX;
    };
    read_into(&mut f.f, mem().slice(buf, n as usize)) as u32
}

/// mmioWrite(h, buffer, n): the bytes written, -1 when it fails.
fn mmio_write(c: &mut Cpu) -> u32 {
    let (h, buf, n) = (arg(c, 0), arg(c, 1), arg(c, 2));
    let mut t = files();
    let Some(f) = t.get_mut(&h) else {
        return u32::MAX;
    };
    match f.f.write_all(mem().slice(buf, n as usize)) {
        Ok(()) => n,
        Err(_) => u32::MAX,
    }
}

/// mmioSeek(h, offset, origin): the new position, -1 when it fails.
fn mmio_seek(c: &mut Cpu) -> u32 {
    let (h, off, origin) = (arg(c, 0), arg(c, 1) as i32 as i64, arg(c, 2));
    let mut t = files();
    let Some(f) = t.get_mut(&h) else {
        return u32::MAX;
    };
    let to = match origin {
        0 => SeekFrom::Start(off.max(0) as u64),
        1 => SeekFrom::Current(off),
        _ => SeekFrom::End(off),
    };
    f.f.seek(to).map_or(u32::MAX, |p| p as u32)
}

/// A chunk's id and size, and where its data starts (after the 8 bytes read).
fn read_chunk_header(f: &mut GuestFile) -> Option<(u32, u32, u64)> {
    let mut h = [0u8; 8];
    (read_into(f, &mut h) == 8).then_some(())?;
    let pos = f.stream_position().ok()?;
    let word = |k: usize| u32::from_le_bytes(h[k..k + 4].try_into().unwrap());
    Some((word(0), word(4), pos))
}

// MMCKINFO: ckid, cksize, fccType, dwDataOffset, dwFlags
const CK_ID: u32 = 0;
const CK_SIZE: u32 = 4;
const CK_TYPE: u32 = 8;
const CK_DATA: u32 = 12;
const CK_FLAGS: u32 = 16;

/// mmioDescend(h, chunk, parent, flags): into the next chunk, or the next one of the id (or
/// RIFF/LIST type) asked for, before the parent's end.
fn mmio_descend(c: &mut Cpu) -> u32 {
    let (h, ck, parent, flags) = (arg(c, 0), arg(c, 1), arg(c, 2), arg(c, 3));
    let m = mem();
    let end = if parent != 0 {
        m.rd32(parent + CK_DATA) as u64 + m.rd32(parent + CK_SIZE) as u64
    } else {
        u64::MAX
    };
    let (want_id, want_type) = match flags & 0x70 {
        0x10 => (Some(m.rd32(ck + CK_ID)), None),
        0x20 => (Some(fourcc(b"RIFF")), Some(m.rd32(ck + CK_TYPE))),
        0x40 => (Some(fourcc(b"LIST")), Some(m.rd32(ck + CK_TYPE))),
        _ => (None, None),
    };
    let mut t = files();
    let Some(f) = t.get_mut(&h) else {
        return MMSYSERR_INVALHANDLE;
    };
    loop {
        let Some((id, size, data)) = read_chunk_header(&mut f.f) else {
            return MMIOERR_CHUNKNOTFOUND;
        };
        if data > end {
            return MMIOERR_CHUNKNOTFOUND;
        }
        let list = id == fourcc(b"RIFF") || id == fourcc(b"LIST");
        let mut ty = 0;
        if list {
            let mut b = [0u8; 4];
            read_into(&mut f.f, &mut b);
            ty = u32::from_le_bytes(b);
        }
        if want_id.is_none_or(|w| w == id) && want_type.is_none_or(|w| w == ty) {
            m.wr32(ck + CK_ID, id);
            m.wr32(ck + CK_SIZE, size);
            m.wr32(ck + CK_TYPE, ty);
            m.wr32(ck + CK_DATA, data as u32);
            m.wr32(ck + CK_FLAGS, 0);
            return 0;
        }
        let next = data + size as u64 + (size & 1) as u64;
        if f.f.seek(SeekFrom::Start(next)).is_err() {
            return MMIOERR_CHUNKNOTFOUND;
        }
    }
}

/// mmioCreateChunk(h, chunk, flags): a chunk header at the current position (a RIFF or LIST
/// chunk with its type), its size written when it is left (mmioAscend).
fn mmio_create_chunk(c: &mut Cpu) -> u32 {
    let (h, ck, flags) = (arg(c, 0), arg(c, 1), arg(c, 2));
    let m = mem();
    let (id, ty) = match flags & 0x60 {
        0x20 => (fourcc(b"RIFF"), Some(m.rd32(ck + CK_TYPE))),
        0x40 => (fourcc(b"LIST"), Some(m.rd32(ck + CK_TYPE))),
        _ => (m.rd32(ck + CK_ID), None),
    };
    let size = m.rd32(ck + CK_SIZE);
    let mut t = files();
    let Some(f) = t.get_mut(&h) else {
        return MMSYSERR_INVALHANDLE;
    };
    let mut head = Vec::with_capacity(12);
    head.extend_from_slice(&id.to_le_bytes());
    head.extend_from_slice(&size.to_le_bytes());
    let data = f.f.stream_position().unwrap_or(0) + 8;
    if let Some(ty) = ty {
        head.extend_from_slice(&ty.to_le_bytes());
    }
    if f.f.write_all(&head).is_err() {
        return MMIOERR_CANNOTWRITE;
    }
    m.wr32(ck + CK_ID, id);
    m.wr32(ck + CK_DATA, data as u32);
    m.wr32(ck + CK_FLAGS, MMIO_DIRTY);
    0
}

/// mmioAscend(h, chunk, flags): to the end of the chunk (padded to a word). A chunk written
/// (dirty) gets its size from the current position, and the pad byte.
fn mmio_ascend(c: &mut Cpu) -> u32 {
    let (h, ck) = (arg(c, 0), arg(c, 1));
    let m = mem();
    let data = m.rd32(ck + CK_DATA) as u64;
    let mut t = files();
    let Some(f) = t.get_mut(&h) else {
        return MMSYSERR_INVALHANDLE;
    };
    if m.rd32(ck + CK_FLAGS) & MMIO_DIRTY != 0 {
        let end = f.f.stream_position().unwrap_or(data);
        let size = end.saturating_sub(data) as u32;
        let ok = f.f.seek(SeekFrom::Start(data - 4)).is_ok()
            && f.f.write_all(&size.to_le_bytes()).is_ok()
            && f.f.seek(SeekFrom::Start(end)).is_ok()
            && (size & 1 == 0 || f.f.write_all(&[0]).is_ok());
        m.wr32(ck + CK_SIZE, size);
        m.wr32(ck + CK_FLAGS, 0);
        return if ok { 0 } else { MMIOERR_CANNOTWRITE };
    }
    let size = m.rd32(ck + CK_SIZE) as u64;
    let _ = f.f.seek(SeekFrom::Start(data + size + (size & 1)));
    0
}

// MMIOINFO offsets
const CCH_BUFFER: u32 = 20;
const PCH_BUFFER: u32 = 24;
const PCH_NEXT: u32 = 28;
const PCH_END_READ: u32 = 32;
const PCH_END_WRITE: u32 = 36;
const BUF_OFFSET: u32 = 40;
const DISK_OFFSET: u32 = 44;
const HMMIO: u32 = 68;

/// Fill the file's buffer from file position `at` and describe it in the MMIOINFO at `info`.
fn fill(f: &mut File, h: u32, info: u32, at: u64) {
    let m = mem();
    if f.buf == 0 {
        f.buf = alloc(BUF_SIZE);
    }
    let _ = f.f.seek(SeekFrom::Start(at));
    let n = read_into(&mut f.f, m.slice(f.buf, BUF_SIZE as usize)) as u32;
    f.buf_at = at;
    m.slice(info, 72).fill(0);
    m.wr32(info + CCH_BUFFER, BUF_SIZE);
    m.wr32(info + PCH_BUFFER, f.buf);
    m.wr32(info + PCH_NEXT, f.buf);
    m.wr32(info + PCH_END_READ, f.buf + n);
    m.wr32(info + PCH_END_WRITE, f.buf + BUF_SIZE);
    m.wr32(info + BUF_OFFSET, at as u32);
    m.wr32(info + DISK_OFFSET, (at + n as u64) as u32);
    m.wr32(info + HMMIO, h);
}

/// mmioGetInfo(h, info, flags): the buffer, filled from the current position.
fn mmio_get_info(c: &mut Cpu) -> u32 {
    let (h, info) = (arg(c, 0), arg(c, 1));
    let mut t = files();
    let Some(f) = t.get_mut(&h) else {
        return MMSYSERR_INVALHANDLE;
    };
    let at = f.f.stream_position().unwrap_or(0);
    fill(f, h, info, at);
    0
}

/// Where the game has read up to in the buffer, as a file position.
fn consumed(f: &File, info: u32) -> u64 {
    f.buf_at + mem().rd32(info + PCH_NEXT).saturating_sub(f.buf) as u64
}

/// mmioAdvance(h, info, flags): the next part of the file into the buffer (reading only).
fn mmio_advance(c: &mut Cpu) -> u32 {
    let (h, info, flags) = (arg(c, 0), arg(c, 1), arg(c, 2));
    if flags & 0x10 != 0 {
        log!("warn: mmioAdvance for writing (MMIO_WRITE) not supported");
        return MMIOERR_CANNOTWRITE;
    }
    let mut t = files();
    let Some(f) = t.get_mut(&h) else {
        return MMSYSERR_INVALHANDLE;
    };
    let at = consumed(f, info);
    fill(f, h, info, at);
    0
}

/// mmioSetInfo(h, info, flags): the file position follows what was read from the buffer.
fn mmio_set_info(c: &mut Cpu) -> u32 {
    let (h, info) = (arg(c, 0), arg(c, 1));
    let mut t = files();
    let Some(f) = t.get_mut(&h) else {
        return MMSYSERR_INVALHANDLE;
    };
    let at = consumed(f, info);
    let _ = f.f.seek(SeekFrom::Start(at));
    0
}

pub const IMPORTS: &[Import] = &[
    ("mmioOpenA", 3, mmio_open),
    ("mmioClose", 2, mmio_close),
    ("mmioRead", 3, mmio_read),
    ("mmioWrite", 3, mmio_write),
    ("mmioSeek", 3, mmio_seek),
    ("mmioDescend", 4, mmio_descend),
    ("mmioCreateChunk", 3, mmio_create_chunk),
    ("mmioAscend", 3, mmio_ascend),
    ("mmioGetInfo", 3, mmio_get_info),
    ("mmioSetInfo", 3, mmio_set_info),
    ("mmioAdvance", 3, mmio_advance),
];
