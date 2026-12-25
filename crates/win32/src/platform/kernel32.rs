//! KERNEL32: process and C runtime start-up, memory, files, threads and synchronisation.

use super::{
    Import, alloc, alloc_aligned, arg, block_size, cstr, free, guest_call, host_path, log, mem,
    module, new_cstr, put_cstr, realloc, set_last_error,
};
use super::vfs::{self, GuestFile, Place};
use recomp::rt::Cpu;
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, VecDeque};
use std::io::{Read, Seek, SeekFrom, Write};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

const INVALID_HANDLE: u32 = 0xffff_ffff;
pub(crate) const WAIT_TIMEOUT: u32 = 0x102;
const INFINITE: u32 = 0xffff_ffff;
const ERROR_FILE_NOT_FOUND: u32 = 2;
const ERROR_INVALID_HANDLE: u32 = 6;

// ---- kernel objects -----------------------------------------------------------------------------

pub enum Obj {
    File(Arc<Mutex<GuestFile>>),
    /// standard input/output/error (-10, -11, -12)
    Std(u32),
    Event {
        manual: bool,
        set: bool,
    },
    Mutex {
        owner: u32,
        count: u32,
        /// its owner ended without releasing it: the next wait gets WAIT_ABANDONED
        abandoned: bool,
    },
    Semaphore {
        count: u32,
        max: u32,
        /// the threads waiting for it, longest first: a count released goes to them in turn
        waiting: VecDeque<u32>,
    },
    Thread {
        id: u32,
        done: bool,
        code: u32,
    },
    Heap,
    /// FindFirstFileA's results and the next one
    Find {
        entries: Vec<FindEntry>,
        next: usize,
    },
    /// CreateFileMappingA of a file
    Mapping(Arc<Mutex<GuestFile>>),
}

pub struct Objects {
    map: BTreeMap<u32, Obj>,
    next: u32,
    /// critical sections by guest address: owner thread, recursion count
    cs: BTreeMap<u32, (u32, u32)>,
}

static OBJS: Mutex<Objects> = Mutex::new(Objects {
    map: BTreeMap::new(),
    next: 0x100,
    cs: BTreeMap::new(),
});
/// notified whenever an object becomes signalled
static SIGNAL: Condvar = Condvar::new();

pub fn objects() -> MutexGuard<'static, Objects> {
    OBJS.lock().unwrap_or_else(|e| e.into_inner())
}

/// For a savestate's fingerprint (`savestate.rs`): each handle and its kind.
pub fn object_kinds() -> Vec<(u32, u32)> {
    objects()
        .map
        .iter()
        .map(|(&h, o)| {
            (
                h,
                match o {
                    Obj::File(_) => 1,
                    Obj::Std(_) => 2,
                    Obj::Event { .. } => 3,
                    Obj::Mutex { .. } => 4,
                    Obj::Thread { .. } => 5,
                    Obj::Heap => 6,
                    Obj::Find { .. } => 7,
                    Obj::Semaphore { .. } => 8,
                    Obj::Mapping(_) => 9,
                },
            )
        })
        .collect()
}

/// What a savestate keeps of the objects: events' state, files' positions.
pub fn object_states() -> Vec<(u32, u64)> {
    use std::io::Seek;
    let g = objects();
    let mut v = Vec::new();
    for (&h, o) in &g.map {
        match o {
            Obj::Event { set, .. } => v.push((h, *set as u64)),
            Obj::Semaphore { count, .. } => v.push((h, *count as u64)),
            Obj::File(f) => v.push((h, f.lock().unwrap().stream_position().unwrap_or(0))),
            _ => {}
        }
    }
    v
}

/// A savestate's events and file positions put back.
pub fn set_object_states(states: &[(u32, u64)]) {
    use std::io::{Seek, SeekFrom};
    let mut g = objects();
    for &(h, s) in states {
        match g.map.get_mut(&h) {
            Some(Obj::Event { set, .. }) => *set = s != 0,
            Some(Obj::Semaphore { count, .. }) => *count = s as u32,
            Some(Obj::File(f)) => {
                let _ = f.lock().unwrap().seek(SeekFrom::Start(s));
            }
            _ => {}
        }
    }
    drop(g);
    SIGNAL.notify_all();
}

impl Objects {
    pub fn add(&mut self, o: Obj) -> u32 {
        self.next += 4;
        self.map.insert(self.next, o);
        self.next
    }
}

fn wait_signal(
    g: MutexGuard<'static, Objects>,
    until: Option<Instant>,
) -> (MutexGuard<'static, Objects>, bool) {
    match until {
        None => (SIGNAL.wait(g).unwrap_or_else(|e| e.into_inner()), false),
        Some(t) => {
            let now = Instant::now();
            if now >= t {
                return (g, true);
            }
            let (g, r) = SIGNAL
                .wait_timeout(g, t - now)
                .unwrap_or_else(|e| e.into_inner());
            (g, r.timed_out() && Instant::now() >= t)
        }
    }
}

/// The threads waiting for objects look again (whether they were ended: `end_other_threads`).
pub(crate) fn wake_waiting() {
    drop(objects());
    SIGNAL.notify_all();
}

static NEXT_TID: AtomicU32 = AtomicU32::new(1);
thread_local! {
    static TID: u32 = NEXT_TID.fetch_add(1, Ordering::Relaxed);
    static TLS: RefCell<Vec<u32>> = const { RefCell::new(Vec::new()) };
    static EXIT_CODE: Cell<u32> = const { Cell::new(0) };
}

pub fn thread_id() -> u32 {
    TID.with(|t| *t)
}

// ---- process ------------------------------------------------------------------------------------

fn get_version(_: &mut Cpu) -> u32 {
    0xc000_0a04 // Windows 98
}

fn get_command_line(_: &mut Cpu) -> u32 {
    static P: OnceLock<u32> = OnceLock::new();
    *P.get_or_init(|| new_cstr(crate::game::id().exe))
}

fn get_command_line_w(_: &mut Cpu) -> u32 {
    static P: OnceLock<u32> = OnceLock::new();
    *P.get_or_init(|| new_wstr(crate::game::id().exe))
}

/// A new NUL-terminated UTF-16 guest string (from the heap, never freed).
pub fn new_wstr(s: &str) -> u32 {
    let w: Vec<u16> = s.encode_utf16().chain([0]).collect();
    let p = alloc(2 * w.len() as u32);
    for (k, &u) in w.iter().enumerate() {
        mem().wr16(p + 2 * k as u32, u);
    }
    p
}

/// GetVersionExA(OSVERSIONINFOA*): Windows 98 (as GetVersion).
fn get_version_ex(c: &mut Cpu) -> u32 {
    let p = arg(c, 0);
    let m = mem();
    let size = m.rd32(p).clamp(148, 156);
    m.slice(p + 4, size as usize - 4).fill(0);
    m.wr32(p + 4, 4); // major
    m.wr32(p + 8, 10); // minor
    m.wr32(p + 12, 0x040a_07ce); // build 1998 with the version in the high word
    m.wr32(p + 16, 1); // VER_PLATFORM_WIN32_WINDOWS
    1
}

/// LocalAlloc(flags, size): our handles are the memory (always zeroed).
fn local_alloc(c: &mut Cpu) -> u32 {
    alloc(arg(c, 1))
}

/// LocalReAlloc / GlobalReAlloc(handle, size, flags): the handle is the memory; it may move
/// (as with LMEM_MOVEABLE).
fn local_realloc(c: &mut Cpu) -> u32 {
    realloc(arg(c, 0), arg(c, 1))
}

fn local_size(c: &mut Cpu) -> u32 {
    block_size(arg(c, 0))
}

fn local_free(c: &mut Cpu) -> u32 {
    free(arg(c, 0));
    0
}

/// 100 ns steps since 1601-01-01 (FILETIME) now, UTC.
fn file_time_now() -> u64 {
    let d = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    d.as_nanos() as u64 / 100 + 116_444_736_000_000_000
}

/// A FILETIME as SYSTEMTIME's eight fields: year, month, weekday, day, hour, minute, second,
/// milliseconds.
fn system_time(t: u64) -> [u16; 8] {
    let ms_total = t / 10_000;
    let (ms, secs) = (ms_total % 1000, ms_total / 1000);
    let days = (secs / 86400) as i64 - 134_774; // 1601-01-01 to 1970-01-01
    // civil from days (Howard Hinnant's algorithm)
    let z = days + 719468;
    let era = z.div_euclid(146097);
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + (month <= 2) as i64;
    let weekday = (days + 4).rem_euclid(7);
    let s = secs % 86400;
    [
        year,
        month,
        weekday,
        day,
        (s / 3600) as i64,
        (s / 60 % 60) as i64,
        (s % 60) as i64,
        ms as i64,
    ]
    .map(|v| v as u16)
}

fn put_system_time(p: u32, st: [u16; 8]) {
    for (k, v) in st.into_iter().enumerate() {
        mem().wr16(p + 2 * k as u32, v);
    }
}

/// GetSystemTime and GetLocalTime: UTC (the time zone is UTC).
fn get_local_time(c: &mut Cpu) -> u32 {
    put_system_time(arg(c, 0), system_time(file_time_now()));
    0
}

/// FileTimeToLocalFileTime and back: the same (UTC).
fn file_time_to_local_file_time(c: &mut Cpu) -> u32 {
    let m = mem();
    let (from, to) = (arg(c, 0), arg(c, 1));
    let (lo, hi) = (m.rd32(from), m.rd32(from + 4));
    m.wr32(to, lo);
    m.wr32(to + 4, hi);
    1
}

fn file_time_to_system_time(c: &mut Cpu) -> u32 {
    let m = mem();
    let (ft, st) = (arg(c, 0), arg(c, 1));
    put_system_time(
        st,
        system_time(m.rd32(ft) as u64 | (m.rd32(ft + 4) as u64) << 32),
    );
    1
}

/// CompareFileTime(FILETIME*, FILETIME*): -1, 0 or 1.
fn compare_file_time(c: &mut Cpu) -> u32 {
    let m = mem();
    let ft = |p: u32| m.rd32(p) as u64 | (m.rd32(p + 4) as u64) << 32;
    ft(arg(c, 0)).cmp(&ft(arg(c, 1))) as i32 as u32
}

/// A date and time as a FILETIME (100 ns steps since 1601-01-01).
fn file_time_of(y: i64, mo: i64, d: i64, h: i64, mi: i64, s: i64, ms: i64) -> u64 {
    // days since 1970-01-01 (Howard Hinnant's algorithm), then since 1601
    let y2 = if mo <= 2 { y - 1 } else { y };
    let era = y2.div_euclid(400);
    let yoe = y2 - era * 400;
    let doy = (153 * (if mo > 2 { mo - 3 } else { mo + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe - 719468 + 134_774;
    ((((days * 24 + h) * 60 + mi) * 60 + s) * 1000 + ms) as u64 * 10_000
}

/// SystemTimeToFileTime(SYSTEMTIME*, FILETIME*)
fn system_time_to_file_time(c: &mut Cpu) -> u32 {
    let m = mem();
    let (st, ft) = (arg(c, 0), arg(c, 1));
    let f = |k: u32| m.rd16(st + 2 * k) as i64;
    let t = file_time_of(f(0), f(1), f(3), f(4), f(5), f(6), f(7));
    m.wr32(ft, t as u32);
    m.wr32(ft + 4, (t >> 32) as u32);
    1
}

/// DosDateTimeToFileTime(date, time, FILETIME*): the date's bits are year - 1980, month,
/// day; the time's hour, minute, second / 2.
fn dos_date_time_to_file_time(c: &mut Cpu) -> u32 {
    let (d, t, ft) = (arg(c, 0) as i64, arg(c, 1) as i64, arg(c, 2));
    let v = file_time_of(
        1980 + (d >> 9 & 0x7f),
        d >> 5 & 15,
        d & 31,
        t >> 11 & 31,
        t >> 5 & 63,
        (t & 31) * 2,
        0,
    );
    mem().wr32(ft, v as u32);
    mem().wr32(ft + 4, (v >> 32) as u32);
    1
}

/// FileTimeToDosDateTime(FILETIME*, &date, &time): fails before 1980 and after 2107.
fn file_time_to_dos_date_time(c: &mut Cpu) -> u32 {
    let m = mem();
    let (ft, date, time) = (arg(c, 0), arg(c, 1), arg(c, 2));
    let [y, mo, _, d, h, mi, s, _] = system_time(m.rd32(ft) as u64 | (m.rd32(ft + 4) as u64) << 32);
    if !(1980..=2107).contains(&y) {
        return 0;
    }
    m.wr16(date, (y - 1980) << 9 | mo << 5 | d);
    m.wr16(time, h << 11 | mi << 5 | s / 2);
    1
}

/// WriteProfileStringA(section, key, value): win.ini is not written.
fn write_profile_string(_: &mut Cpu) -> u32 {
    1
}

/// GetUserDefaultLCID: English (United States).
fn get_user_default_lcid(_: &mut Cpu) -> u32 {
    0x0409
}

/// MulDiv(a, b, c): a * b / c rounded, -1 when c is 0.
fn mul_div(c: &mut Cpu) -> u32 {
    let (a, b, d) = (
        arg(c, 0) as i32 as i64,
        arg(c, 1) as i32 as i64,
        arg(c, 2) as i32 as i64,
    );
    if d == 0 {
        return u32::MAX;
    }
    let p = a * b;
    let half = d.abs() / 2;
    let r = if (p < 0) != (d < 0) {
        (p - half * p.signum()) / d
    } else {
        (p + half * p.signum()) / d
    };
    r as i32 as u32
}

/// lstrcpynA(dst, src, n): at most n - 1 characters and the NUL.
fn lstrcpyn(c: &mut Cpu) -> u32 {
    let (dst, src, n) = (arg(c, 0), arg(c, 1), arg(c, 2));
    put_cstr(dst, &cstr(src), n);
    dst
}

/// FindResourceA(module, name, type): a block with the data's address and size (HRSRC).
fn find_resource(c: &mut Cpu) -> u32 {
    let (h, name, ty) = (arg(c, 0), arg(c, 1), arg(c, 2));
    let (name, ty) = (
        super::ResId::from_guest(name, cstr),
        super::ResId::from_guest(ty, cstr),
    );
    match super::resource_in(h, ty, name) {
        Some((at, size)) => {
            let p = alloc(8);
            mem().wr32(p, at);
            mem().wr32(p + 4, size);
            p
        }
        None => {
            set_last_error(1814); // ERROR_RESOURCE_NAME_NOT_FOUND
            0
        }
    }
}

/// LoadResource(module, HRSRC): the data's address (LockResource gives it back as it is).
fn load_resource(c: &mut Cpu) -> u32 {
    let r = arg(c, 1);
    if r == 0 { 0 } else { mem().rd32(r) }
}

fn sizeof_resource(c: &mut Cpu) -> u32 {
    let r = arg(c, 1);
    if r == 0 { 0 } else { mem().rd32(r + 4) }
}

/// GetSystemDirectoryA(buf, n): Windows 98's.
fn get_system_directory(c: &mut Cpu) -> u32 {
    let (buf, n) = (arg(c, 0), arg(c, 1));
    let dir = r"C:\WINDOWS\SYSTEM";
    if dir.len() as u32 >= n {
        return dir.len() as u32 + 1;
    }
    put_cstr(buf, dir, n)
}

/// Message `id` of a module's message table (RT_MESSAGETABLE 1): blocks of (low, high,
/// offset), entries of (length, flags: 1 is UTF-16, text).
fn message_text(base: u32, id: u32) -> Option<String> {
    let (at, _) = super::resource_in(base, super::ResId::Id(11), super::ResId::Id(1))?;
    let m = mem();
    for b in 0..m.rd32(at) {
        let blk = at + 4 + 12 * b;
        let (lo, hi, mut e) = (m.rd32(blk), m.rd32(blk + 4), at + m.rd32(blk + 8));
        if !(lo..=hi).contains(&id) {
            continue;
        }
        for _ in lo..id {
            e += m.rd16(e) as u32;
        }
        let (len, wide) = (m.rd16(e) as u32, m.rd16(e + 2) & 1 != 0);
        let body = e + 4;
        let s = if wide {
            let units: Vec<u16> = (0..(len - 4) / 2)
                .map(|k| m.rd16(body + 2 * k))
                .take_while(|&u| u != 0)
                .collect();
            String::from_utf16_lossy(&units)
        } else {
            (0..len - 4)
                .map(|k| m.rd8(body + k))
                .take_while(|&b| b != 0)
                .map(|b| b as char)
                .collect()
        };
        return Some(s);
    }
    None
}

/// FormatMessageA(flags, source, id, language, buf, n, args): from a module's message table
/// (FROM_HMODULE 0x800, else the EXE) or a string (FROM_STRING 0x400); inserts %1.. from a
/// va_list or an array (ARGUMENT_ARRAY 0x2000), unless IGNORE_INSERTS (0x200). System
/// messages (FROM_SYSTEM 0x1000) are "Error n". ALLOCATE_BUFFER (0x100) writes a new buffer's
/// address to `buf`.
fn format_message(c: &mut Cpu) -> u32 {
    let (flags, src, id, buf, n, args) = (
        arg(c, 0),
        arg(c, 1),
        arg(c, 2),
        arg(c, 4),
        arg(c, 5),
        arg(c, 6),
    );
    let text = if flags & 0x400 != 0 {
        Some(cstr(src))
    } else if flags & 0x800 != 0 {
        message_text(src, id)
    } else if flags & 0x1000 != 0 {
        Some(format!("Error {id}\r\n"))
    } else {
        message_text(super::IMAGE_BASE, id)
    };
    let Some(text) = text else {
        set_last_error(317); // ERROR_MR_MID_NOT_FOUND
        return 0;
    };
    let m = mem();
    let insert = |k: u32| -> u32 {
        if args == 0 {
            0
        } else if flags & 0x2000 != 0 {
            m.rd32(args + 4 * k)
        } else {
            // a va_list*: the list starts where it points
            m.rd32(m.rd32(args) + 4 * k)
        }
    };
    let mut out = String::new();
    let ch: Vec<char> = text.chars().collect();
    let mut i = 0;
    while i < ch.len() {
        if ch[i] != '%' || i + 1 >= ch.len() || flags & 0x200 != 0 {
            out.push(ch[i]);
            i += 1;
            continue;
        }
        i += 1;
        match ch[i] {
            'n' => out += "\r\n",
            '0' => break,
            d if d.is_ascii_digit() => {
                let mut k = 0;
                while i < ch.len() && ch[i].is_ascii_digit() {
                    k = k * 10 + ch[i].to_digit(10).unwrap();
                    i += 1;
                }
                // %k!fmt! : a printf format, default s
                let mut fmt = "%s".to_string();
                if i < ch.len() && ch[i] == '!' {
                    if let Some(end) = ch[i + 1..].iter().position(|&c| c == '!') {
                        fmt = format!("%{}", ch[i + 1..i + 1 + end].iter().collect::<String>());
                        i += end + 2;
                    }
                }
                let v = insert(k.saturating_sub(1));
                out += &super::printf(&fmt, |_| v);
                continue;
            }
            other => out.push(other),
        }
        i += 1;
    }
    let len = out.len() as u32;
    if flags & 0x100 != 0 {
        let p = alloc(len.max(n) + 1);
        put_cstr(p, &out, len + 1);
        m.wr32(buf, p);
    } else {
        put_cstr(buf, &out, n);
    }
    len.min(if flags & 0x100 != 0 {
        len
    } else {
        n.saturating_sub(1)
    })
}

fn lstrcmp(c: &mut Cpu) -> u32 {
    cstr(arg(c, 0)).cmp(&cstr(arg(c, 1))) as i32 as u32
}

fn lstrcat(c: &mut Cpu) -> u32 {
    let (dst, src) = (arg(c, 0), arg(c, 1));
    let s = cstr(src);
    let at = dst + cstr(dst).len() as u32;
    put_cstr(at, &s, s.len() as u32 + 1);
    dst
}

/// lstrcmpiA: compared without case (as the C locale).
fn lstrcmpi(c: &mut Cpu) -> u32 {
    let (a, b) = (
        cstr(arg(c, 0)).to_ascii_lowercase(),
        cstr(arg(c, 1)).to_ascii_lowercase(),
    );
    a.cmp(&b) as i32 as u32
}

/// GlobalMemoryStatus(MEMORYSTATUS*): 1 GB of memory, 768 MB free, 2 GB address space.
fn global_memory_status(c: &mut Cpu) -> u32 {
    let p = arg(c, 0);
    let m = mem();
    for (k, v) in [
        32u32,
        25,
        1 << 30,
        768 << 20,
        2 << 30,
        2 << 30,
        0x7ffe_0000,
        0x6000_0000,
    ]
    .into_iter()
    .enumerate()
    {
        m.wr32(p + 4 * k as u32, v);
    }
    0
}

fn interlocked_exchange(c: &mut Cpu) -> u32 {
    let (p, v) = (arg(c, 0), arg(c, 1));
    let old = mem().rd32(p);
    mem().wr32(p, v);
    old
}

/// GetProcessVersion: Windows 4.10 for every process.
fn get_process_version(_: &mut Cpu) -> u32 {
    0x0004_000a
}

fn get_current_process_id(_: &mut Cpu) -> u32 {
    0x100
}

/// No time zone (UTC): TIME_ZONE_INFORMATION zeroed, TIME_ZONE_ID_UNKNOWN.
fn get_time_zone_information(c: &mut Cpu) -> u32 {
    mem().slice(arg(c, 0), 172).fill(0);
    0
}

fn get_startup_info(c: &mut Cpu) -> u32 {
    let p = arg(c, 0);
    mem().slice(p, 68).fill(0);
    mem().wr32(p, 68);
    0
}

/// The EXE (no name), a game DLL whose DllMain has run, the EXE by its name, or a system DLL.
fn get_module_handle(c: &mut Cpu) -> u32 {
    let name = arg(c, 0);
    if name == 0 {
        return super::IMAGE_BASE;
    }
    let name = cstr(name);
    if let Some(m) = module::module(&name) {
        return if module::attached(m) { m.base } else { 0 };
    }
    let file = name.rsplit(['\\', '/']).next().unwrap_or(&name);
    let exe = crate::game::id().exe;
    if file.eq_ignore_ascii_case(exe)
        || exe
            .rsplit_once('.')
            .is_some_and(|(s, _)| file.eq_ignore_ascii_case(s))
    {
        return super::IMAGE_BASE;
    }
    if file.eq_ignore_ascii_case("glide2x.dll") || file.eq_ignore_ascii_case("glide2x") {
        return super::glide::MODULE;
    }
    match module::system_module(&name) {
        Some(h) => h,
        None => {
            set_last_error(126);
            0
        }
    }
}

/// Where the EXE is, as the game sees it.
fn exe_path() -> String {
    format!(
        "{}\\{}",
        crate::game::id().install_dir,
        crate::game::id().exe
    )
}

/// GetModuleFileNameW: as GetModuleFileNameA, in UTF-16.
fn get_module_file_name_w(c: &mut Cpu) -> u32 {
    let (h, buf, n) = (arg(c, 0), arg(c, 1), arg(c, 2));
    let path = match module::module_at(h) {
        Some(m) => m.guest_path(),
        None => exe_path(),
    };
    if n == 0 {
        return 0;
    }
    let w: Vec<u16> = path.encode_utf16().collect();
    let k = w.len().min(n as usize - 1);
    for (i, &ch) in w[..k].iter().enumerate() {
        mem().wr16(buf + 2 * i as u32, ch);
    }
    mem().wr16(buf + 2 * k as u32, 0);
    k as u32
}

fn get_module_file_name(c: &mut Cpu) -> u32 {
    let (h, buf, n) = (arg(c, 0), arg(c, 1), arg(c, 2));
    let path = match module::module_at(h) {
        Some(m) => m.guest_path(),
        None => exe_path(),
    };
    put_cstr(buf, &path, n)
}

fn get_environment_strings(_: &mut Cpu) -> u32 {
    alloc(4) // empty block: two NULs (also as UTF-16)
}

fn exit_process(c: &mut Cpu) -> u32 {
    let code = arg(c, 0);
    log!("ExitProcess({code})");
    super::advapi32::save();
    terminate(code)
}

/// Ends the process at once, without the libraries' clean-up: with our audio, gamepad, video
/// and OpenGL threads killed mid-way, a driver's clean-up could wait forever for a lock one of
/// them held (issue #7: "not responding" after the credits). Everything worth keeping is
/// written before. Only OpenGL is closed first, by our own threads (`window::close_gl`), with
/// `END_MOST` as the limit.
/// The log tells where a hang was: after "ending the process" it is inside Windows (a thread
/// stuck in a driver keeps the process alive), before it in our saving.
pub fn terminate(code: u32) -> ! {
    std::thread::spawn(move || {
        std::thread::sleep(END_MOST);
        log!("warn: OpenGL did not close");
        end_now(code)
    });
    super::window::close_gl();
    // NVIDIA's driver gives a deleted context's GPU queues back only when its thread ends: this
    // thread (the window's, as a rule) ends first, then the process
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Threading::{
            GetCurrentThreadId, OpenThread, THREAD_SYNCHRONIZE, WaitForSingleObject,
        };
        let me = unsafe { OpenThread(THREAD_SYNCHRONIZE, 0, GetCurrentThreadId()) } as usize;
        std::thread::spawn(move || {
            unsafe { WaitForSingleObject(me as _, 1000) };
            end_now(code)
        });
        end_thread()
    }
    #[cfg(not(windows))]
    end_now(code)
}

/// The calling thread ends here, without going back through its callers (off Windows it only
/// stops).
pub fn end_thread() -> ! {
    #[cfg(windows)]
    unsafe {
        windows_sys::Win32::System::Threading::ExitThread(0)
    }
    #[cfg(not(windows))]
    loop {
        std::thread::park();
    }
}

/// How long closing OpenGL may take before the process ends anyway (a driver that hangs).
const END_MOST: Duration = Duration::from_secs(4);

fn end_now(code: u32) -> ! {
    log!("ending the process");
    #[cfg(windows)]
    unsafe {
        use windows_sys::Win32::Foundation::GetLastError;
        use windows_sys::Win32::System::Threading::{GetCurrentProcess, TerminateProcess};
        if TerminateProcess(GetCurrentProcess(), code) == 0 {
            log!(
                "TerminateProcess failed (error {}), exiting normally",
                GetLastError()
            );
        }
    }
    #[cfg(unix)]
    unsafe {
        libc::_exit(code as i32);
    }
    #[allow(unreachable_code)]
    std::process::exit(code as i32)
}

fn exit_thread(c: &mut Cpu) -> u32 {
    EXIT_CODE.set(arg(c, 0));
    c.stop = 1;
    0
}

fn get_system_info(c: &mut Cpu) -> u32 {
    let p = arg(c, 0);
    let m = mem();
    m.slice(p, 36).fill(0);
    m.wr32(p + 4, 0x1000); // page size
    m.wr32(p + 8, 0x10000);
    m.wr32(p + 12, 0x7ffe_ffff);
    m.wr32(p + 16, 1);
    m.wr32(p + 20, 1); // processors
    m.wr32(p + 24, 586); // Pentium
    m.wr32(p + 28, 0x10000);
    0
}

fn get_computer_name(c: &mut Cpu) -> u32 {
    let (buf, len) = (arg(c, 0), arg(c, 1));
    let n = mem().rd32(len);
    let k = put_cstr(buf, crate::game::id().computer_name, n);
    mem().wr32(len, k);
    1
}

fn output_debug_string(c: &mut Cpu) -> u32 {
    log!("debug: {}", cstr(arg(c, 0)).trim_end());
    0
}

/// RaiseException(code, flags, count, arguments). A C++ `throw` (Visual C++: arguments magic,
/// object, type information) goes to the game's catch block (`cxx_eh`); the import then
/// returns with `Cpu::stop` set, and the recompiled code leaves the frames up to the catching
/// one. Any other exception, and a throw nobody catches, ends the game as Windows would.
fn raise_exception(c: &mut Cpu) -> u32 {
    let (code, n, args) = (arg(c, 0), arg(c, 2), arg(c, 3));
    let cxx = code == super::cxx_eh::CODE && n >= 3 && args != 0;
    let (object, info) = if cxx {
        (mem().rd32(args + 4), mem().rd32(args + 8))
    } else {
        (0, 0)
    };
    if cxx && super::cxx_eh::throw(c, object, info) {
        return 0;
    }
    log!("RaiseException {code:#x}: not caught, the game ends");
    super::cxx_eh::describe(c, object);
    std::process::exit(102)
}

// ---- drives (the CD check) ----------------------------------------------------------------------

fn get_logical_drives(_: &mut Cpu) -> u32 {
    1 << 2 | 1 << 3 // C: and D:
}

/// GetLogicalDriveStringsA(n, buf): "C:\", "D:\" (the CD), each NUL-terminated, then a NUL.
fn get_logical_drive_strings(c: &mut Cpu) -> u32 {
    let (n, buf) = (arg(c, 0), arg(c, 1));
    let s = b"C:\\\0D:\\\0\0";
    if n < s.len() as u32 {
        return s.len() as u32;
    }
    mem().slice(buf, s.len()).copy_from_slice(s);
    s.len() as u32 - 1
}

fn get_drive_type(c: &mut Cpu) -> u32 {
    let p = arg(c, 0);
    match if p == 0 {
        b'C'
    } else {
        mem().rd8(p).to_ascii_uppercase()
    } {
        b'C' => 3, // fixed
        b'D' => 5, // CD-ROM
        _ => 1,    // no root directory
    }
}

fn get_volume_information(c: &mut Cpu) -> u32 {
    let root = arg(c, 0);
    let cd = root != 0 && mem().rd8(root).eq_ignore_ascii_case(&b'D');
    let m = mem();
    // the CD's label: the first CD's of the edition, when the game has editions
    let (label, serial) = crate::game::id()
        .cd
        .filter(|_| cd)
        .map(|(l, s)| (crate::setup::edition().discs.first().copied().unwrap_or(l), s))
        .unwrap_or(("SYSTEM", 0x1234_5678));
    put_cstr(arg(c, 1), label, arg(c, 2));
    for (k, v) in [(3, serial), (4, 255), (5, 0)] {
        if arg(c, k) != 0 {
            m.wr32(arg(c, k), v);
        }
    }
    put_cstr(arg(c, 6), if cd { "CDFS" } else { "FAT32" }, arg(c, 7));
    1
}

// ---- strings and code pages ---------------------------------------------------------------------

fn get_acp(_: &mut Cpu) -> u32 {
    1252
}
fn get_oemcp(_: &mut Cpu) -> u32 {
    437
}

fn get_cp_info(c: &mut Cpu) -> u32 {
    let p = arg(c, 1);
    let m = mem();
    m.slice(p, 20).fill(0);
    m.wr32(p, 1); // single-byte
    m.wr8(p + 4, b'?');
    1
}

/// Length of a string argument given as (pointer, count), count -1 meaning NUL-terminated
/// including the NUL.
fn str_len(p: u32, n: u32, wide: bool) -> u32 {
    if n != 0xffff_ffff {
        return n;
    }
    let m = mem();
    let mut k = 0;
    while if wide {
        m.rd16(p + 2 * k) != 0
    } else {
        m.rd8(p + k) != 0
    } {
        k += 1;
    }
    k + 1
}

fn multi_byte_to_wide_char(c: &mut Cpu) -> u32 {
    let (src, n, dst, dn) = (arg(c, 2), arg(c, 3), arg(c, 4), arg(c, 5));
    let n = str_len(src, n, false);
    if dn == 0 {
        return n;
    }
    let m = mem();
    let k = n.min(dn);
    for i in 0..k {
        m.wr16(dst + 2 * i, m.rd8(src + i) as u16);
    }
    k
}

fn wide_char_to_multi_byte(c: &mut Cpu) -> u32 {
    let (src, n, dst, dn) = (arg(c, 2), arg(c, 3), arg(c, 4), arg(c, 5));
    let n = str_len(src, n, true);
    if dn == 0 {
        return n;
    }
    let m = mem();
    let k = n.min(dn);
    for i in 0..k {
        let w = m.rd16(src + 2 * i);
        m.wr8(dst + i, if w < 256 { w as u8 } else { b'?' });
    }
    k
}

fn ctype(ch: u16) -> u16 {
    let Ok(b) = u8::try_from(ch) else {
        return 0x100;
    };
    let c = b as char;
    let mut t = 0;
    if c.is_ascii_uppercase() || (0xc0..=0xde).contains(&b) && b != 0xd7 {
        t |= 0x101;
    }
    if c.is_ascii_lowercase() || (0xdf..=0xff).contains(&b) && b != 0xf7 {
        t |= 0x102;
    }
    if c.is_ascii_digit() {
        t |= 4;
    }
    if matches!(b, 9..=13 | 32) {
        t |= 8;
    }
    if c.is_ascii_punctuation() {
        t |= 0x10;
    }
    if b < 32 || b == 127 {
        t |= 0x20;
    }
    if b == 9 || b == 32 {
        t |= 0x40;
    }
    if c.is_ascii_hexdigit() {
        t |= 0x80;
    }
    t
}

fn get_string_type_a(c: &mut Cpu) -> u32 {
    let (src, n, out) = (arg(c, 2), arg(c, 3), arg(c, 4));
    let n = str_len(src, n, false);
    for i in 0..n {
        mem().wr16(out + 2 * i, ctype(mem().rd8(src + i) as u16));
    }
    1
}

fn get_string_type_w(c: &mut Cpu) -> u32 {
    let (src, n, out) = (arg(c, 1), arg(c, 2), arg(c, 3));
    let n = str_len(src, n, true);
    for i in 0..n {
        mem().wr16(out + 2 * i, ctype(mem().rd16(src + 2 * i)));
    }
    1
}

fn lc_map(c: &mut Cpu, wide: bool) -> u32 {
    let (flags, src, n, dst, dn) = (arg(c, 1), arg(c, 2), arg(c, 3), arg(c, 4), arg(c, 5));
    let n = str_len(src, n, wide);
    if dn == 0 {
        return n;
    }
    let m = mem();
    let k = n.min(dn);
    for i in 0..k {
        let v = if wide {
            m.rd16(src + 2 * i) as u8
        } else {
            m.rd8(src + i)
        };
        let v = match flags & 0x300 {
            0x100 => v.to_ascii_lowercase(),
            0x200 => v.to_ascii_uppercase(),
            _ => v,
        };
        if wide {
            m.wr16(dst + 2 * i, v as u16)
        } else {
            m.wr8(dst + i, v)
        }
    }
    k
}
fn lc_map_string_a(c: &mut Cpu) -> u32 {
    lc_map(c, false)
}
fn lc_map_string_w(c: &mut Cpu) -> u32 {
    lc_map(c, true)
}

fn compare(c: &mut Cpu, wide: bool) -> u32 {
    let (flags, a, an, b, bn) = (arg(c, 1), arg(c, 2), arg(c, 3), arg(c, 4), arg(c, 5));
    let get = |p: u32, n: u32| -> Vec<u8> {
        let n = str_len(p, n, wide);
        let mut v: Vec<u8> = (0..n)
            .map(|i| {
                if wide {
                    mem().rd16(p + 2 * i) as u8
                } else {
                    mem().rd8(p + i)
                }
            })
            .collect();
        while v.last() == Some(&0) {
            v.pop();
        }
        if flags & 1 != 0 {
            v.make_ascii_lowercase();
        }
        v
    };
    match get(a, an).cmp(&get(b, bn)) {
        std::cmp::Ordering::Less => 1,
        std::cmp::Ordering::Equal => 2,
        std::cmp::Ordering::Greater => 3,
    }
}
fn compare_string_a(c: &mut Cpu) -> u32 {
    compare(c, false)
}
fn compare_string_w(c: &mut Cpu) -> u32 {
    compare(c, true)
}

fn locale_info(kind: u32) -> &'static str {
    match kind & 0xffff {
        0x1004 => "1252", // LOCALE_IDEFAULTANSICODEPAGE
        0xb => "437",     // LOCALE_IDEFAULTCODEPAGE
        0x1 => "0409",    // LOCALE_ILANGUAGE
        0x3 => "ENU",
        0x7 => "USA",
        0xe => ".",
        0xf => ",",
        _ => "",
    }
}

fn get_locale_info_a(c: &mut Cpu) -> u32 {
    let (kind, buf, n) = (arg(c, 1), arg(c, 2), arg(c, 3));
    let s = locale_info(kind);
    if n == 0 {
        s.len() as u32 + 1
    } else {
        put_cstr(buf, s, n) + 1
    }
}

fn get_locale_info_w(c: &mut Cpu) -> u32 {
    let (kind, buf, n) = (arg(c, 1), arg(c, 2), arg(c, 3));
    let s = locale_info(kind);
    if n == 0 {
        return s.len() as u32 + 1;
    }
    let k = (s.len() as u32).min(n - 1);
    for (i, b) in s.bytes().take(k as usize).enumerate() {
        mem().wr16(buf + 2 * i as u32, b as u16);
    }
    mem().wr16(buf + 2 * k, 0);
    k + 1
}

fn lstrlen(c: &mut Cpu) -> u32 {
    let p = arg(c, 0);
    if p == 0 {
        0
    } else {
        str_len(p, 0xffff_ffff, false) - 1
    }
}

fn lstrcpy(c: &mut Cpu) -> u32 {
    let (d, s) = (arg(c, 0), arg(c, 1));
    let n = str_len(s, 0xffff_ffff, false);
    let b = mem().slice(s, n as usize).to_vec();
    mem().slice(d, n as usize).copy_from_slice(&b);
    d
}

// ---- memory -------------------------------------------------------------------------------------

fn heap_create(_: &mut Cpu) -> u32 {
    objects().add(Obj::Heap)
}

fn heap_alloc(c: &mut Cpu) -> u32 {
    alloc(arg(c, 2))
}

fn heap_free(c: &mut Cpu) -> u32 {
    free(arg(c, 2)) as u32
}

fn heap_realloc(c: &mut Cpu) -> u32 {
    // HEAP_REALLOC_IN_PLACE_ONLY: only when it fits already
    let (flags, p, n) = (arg(c, 1), arg(c, 2), arg(c, 3));
    if flags & 0x10 != 0 {
        return if block_size(p) >= n { p } else { 0 };
    }
    realloc(p, n)
}

fn heap_size(c: &mut Cpu) -> u32 {
    let p = arg(c, 2);
    match block_size(p) {
        0 => 0xffff_ffff,
        n => n,
    }
}

fn virtual_alloc(c: &mut Cpu) -> u32 {
    let (p, n) = (arg(c, 0), arg(c, 1));
    if p != 0 {
        // committing pages of an earlier reservation: ours are committed already
        return p;
    }
    // Windows' allocation granularity: Nuclear Strike's memory manager (SSMemAllocAlign)
    // corrupted its free list when a heap did not start 64 KB aligned
    alloc_aligned(n, 0x10000)
}

fn virtual_free(c: &mut Cpu) -> u32 {
    let (p, kind) = (arg(c, 0), arg(c, 2));
    if kind & 0x8000 != 0 {
        free(p);
    }
    1
}

fn virtual_protect(c: &mut Cpu) -> u32 {
    let old = arg(c, 3);
    if old != 0 {
        mem().wr32(old, 4); // PAGE_READWRITE
    }
    1
}

fn global_alloc(c: &mut Cpu) -> u32 {
    alloc(arg(c, 1))
}
fn global_free(c: &mut Cpu) -> u32 {
    free(arg(c, 0));
    0
}
/// GlobalLock, GlobalUnlock, GlobalHandle: our handles are the memory itself
fn global_same(c: &mut Cpu) -> u32 {
    arg(c, 0)
}
fn global_unlock(_: &mut Cpu) -> u32 {
    0
}

// ---- thread-local storage, critical sections, interlocked ---------------------------------------

static TLS_NEXT: AtomicU32 = AtomicU32::new(0);

fn tls_alloc(_: &mut Cpu) -> u32 {
    TLS_NEXT.fetch_add(1, Ordering::Relaxed)
}

fn tls_get_value(c: &mut Cpu) -> u32 {
    let k = arg(c, 0) as usize;
    set_last_error(0);
    TLS.with(|t| t.borrow().get(k).copied().unwrap_or(0))
}

fn tls_set_value(c: &mut Cpu) -> u32 {
    let (k, v) = (arg(c, 0) as usize, arg(c, 1));
    TLS.with(|t| {
        let mut t = t.borrow_mut();
        if t.len() <= k {
            t.resize(k + 1, 0);
        }
        t[k] = v;
    });
    1
}

fn init_cs(c: &mut Cpu) -> u32 {
    let p = arg(c, 0);
    mem().slice(p, 24).fill(0);
    objects().cs.insert(p, (0, 0));
    0
}

fn delete_cs(c: &mut Cpu) -> u32 {
    objects().cs.remove(&arg(c, 0));
    0
}

fn enter_cs(c: &mut Cpu) -> u32 {
    let p = arg(c, 0);
    let me = thread_id();
    let mut g = objects();
    loop {
        let e = g.cs.entry(p).or_insert((0, 0));
        if e.0 == 0 || e.0 == me {
            e.0 = me;
            e.1 += 1;
            return 0;
        }
        g = wait_signal(g, None).0;
    }
}

fn leave_cs(c: &mut Cpu) -> u32 {
    let p = arg(c, 0);
    let mut g = objects();
    if let Some(e) = g.cs.get_mut(&p) {
        e.1 = e.1.saturating_sub(1);
        if e.1 == 0 {
            e.0 = 0;
            SIGNAL.notify_all();
        }
    }
    0
}

fn interlocked(c: &mut Cpu, d: u32) -> u32 {
    let p = arg(c, 0);
    let _g = objects();
    let v = mem().rd32(p).wrapping_add(d);
    mem().wr32(p, v);
    v
}
fn interlocked_increment(c: &mut Cpu) -> u32 {
    interlocked(c, 1)
}
fn interlocked_decrement(c: &mut Cpu) -> u32 {
    interlocked(c, u32::MAX)
}

// ---- events, mutexes, waiting -------------------------------------------------------------------

fn create_event(c: &mut Cpu) -> u32 {
    objects().add(Obj::Event {
        manual: arg(c, 1) != 0,
        set: arg(c, 2) != 0,
    })
}

/// Set or reset event `h` (also from host threads: `dplay.rs`); 0 if it is no event.
pub fn set_event_state(h: u32, on: bool) -> u32 {
    let mut g = objects();
    match g.map.get_mut(&h) {
        Some(Obj::Event { set, .. }) => {
            *set = on;
            SIGNAL.notify_all();
            1
        }
        _ => 0,
    }
}
fn set_event(c: &mut Cpu) -> u32 {
    set_event_state(arg(c, 0), true)
}
fn reset_event(c: &mut Cpu) -> u32 {
    set_event_state(arg(c, 0), false)
}
fn pulse_event(c: &mut Cpu) -> u32 {
    // wakes the waiters there are now: approximated by a short signalled moment
    let h = arg(c, 0);
    set_event_state(h, true);
    std::thread::yield_now();
    set_event_state(h, false)
}

fn create_mutex(c: &mut Cpu) -> u32 {
    // a new mutex: Windows clears the last error (ERROR_ALREADY_EXISTS says "a second copy
    // of me runs"; a game that asks must not find an older call's error here)
    super::set_last_error(0);
    let owner = if arg(c, 1) != 0 { thread_id() } else { 0 };
    objects().add(Obj::Mutex {
        owner,
        count: (owner != 0) as u32,
        abandoned: false,
    })
}

/// ReleaseMutex(h): one hold of this thread's less; free at none.
fn release_mutex(c: &mut Cpu) -> u32 {
    let me = thread_id();
    let mut g = objects();
    match g.map.get_mut(&arg(c, 0)) {
        Some(Obj::Mutex { owner, count, .. }) if *owner == me && *count > 0 => {
            *count -= 1;
            if *count == 0 {
                *owner = 0;
                SIGNAL.notify_all();
            }
            1
        }
        _ => {
            set_last_error(288); // ERROR_NOT_OWNER
            0
        }
    }
}

/// CreateSemaphoreA(attributes, initial, max, name).
fn create_semaphore(c: &mut Cpu) -> u32 {
    objects().add(Obj::Semaphore {
        count: arg(c, 1),
        max: arg(c, 2),
        waiting: VecDeque::new(),
    })
}

/// ReleaseSemaphore(h, 1) for a hook: whether the count went up (not past the maximum).
pub fn semaphore_release(h: u32) -> bool {
    let mut g = objects();
    match g.map.get_mut(&h) {
        Some(Obj::Semaphore { count, max, .. }) if *count < *max => {
            *count += 1;
            SIGNAL.notify_all();
            true
        }
        _ => false,
    }
}

/// ReleaseSemaphore(h, n, &previous): the count goes up by n, never past the maximum.
fn release_semaphore(c: &mut Cpu) -> u32 {
    let (h, n, prev) = (arg(c, 0), arg(c, 1), arg(c, 2));
    let mut g = objects();
    match g.map.get_mut(&h) {
        Some(Obj::Semaphore { count, max, .. }) if n > 0 && *count + n <= *max => {
            if prev != 0 {
                mem().wr32(prev, *count);
            }
            *count += n;
            SIGNAL.notify_all();
            1
        }
        _ => {
            set_last_error(298); // ERROR_TOO_MANY_POSTS
            0
        }
    }
}

/// Whether `h` is signalled for this thread; with `take`, also what a successful wait does to it.
fn signalled(g: &mut Objects, h: u32, take: bool) -> bool {
    let me = thread_id();
    match g.map.get_mut(&h) {
        Some(Obj::Event { manual, set }) => {
            let s = *set;
            if s && take && !*manual {
                *set = false;
            }
            s
        }
        Some(Obj::Mutex {
            owner,
            count,
            abandoned,
        }) => {
            let s = *owner == 0 || *owner == me;
            if s && take {
                *owner = me;
                *count += 1;
                *abandoned = false;
            }
            s
        }
        // first come, first served, as Windows hands a released count to a waiting thread: a
        // thread gets one only when there are more than threads waiting before it. (Else a
        // thread that releases and at once takes again kept it: POD's game thread its render
        // lock, the sound thread then waited up to 90 ms for it and the sound had gaps.)
        Some(Obj::Semaphore { count, waiting, .. }) => {
            let ahead = waiting
                .iter()
                .position(|&t| t == me)
                .unwrap_or(waiting.len());
            let s = *count as usize > ahead;
            if s && take {
                *count -= 1;
                waiting.retain(|&t| t != me);
            }
            s
        }
        Some(Obj::Thread { done, .. }) => *done,
        _ => true,
    }
}

/// WAIT_ABANDONED_0: a mutex whose owner ended without releasing it (TerminateThread).
const WAIT_ABANDONED: u32 = 0x80;

fn abandoned(g: &Objects, h: u32) -> bool {
    matches!(
        g.map.get(&h),
        Some(Obj::Mutex {
            abandoned: true,
            ..
        })
    )
}

/// --watch: what a waiting thread waits for (its handles and their state), else None.
pub fn waits_of(id: u32) -> Option<String> {
    let w = WAITS.lock().unwrap().get(&id).cloned()?;
    let g = objects();
    let d: Vec<String> = w
        .iter()
        .map(|h| match g.map.get(h) {
            Some(Obj::Event { manual, set }) => format!("{h:#x} event set {set} manual {manual}"),
            Some(Obj::Mutex { owner, count, .. }) => {
                format!("{h:#x} mutex owner {owner:#x} count {count}")
            }
            Some(Obj::Semaphore { count, .. }) => format!("{h:#x} semaphore {count}"),
            Some(Obj::Thread { id, done, .. }) => format!("{h:#x} thread {id:#x} done {done}"),
            Some(_) => format!("{h:#x} other"),
            None => format!("{h:#x} gone"),
        })
        .collect();
    Some(d.join(", "))
}

static WAITS: Mutex<BTreeMap<u32, Vec<u32>>> = Mutex::new(BTreeMap::new());

pub(crate) fn wait(handles: &[u32], all: bool, ms: u32) -> u32 {
    WAITS.lock().unwrap().insert(thread_id(), handles.to_vec());
    let r = wait_for(handles, all, ms);
    WAITS.lock().unwrap().remove(&thread_id());
    r
}

fn wait_for(handles: &[u32], all: bool, ms: u32) -> u32 {
    let until = (ms != INFINITE).then(|| Instant::now() + Duration::from_millis(ms as u64));
    let me = super::my_thread();
    let mut g = objects();
    loop {
        // ended by TerminateThread while waiting: it takes nothing (a semaphore taken here
        // stayed with the dead thread: POD's game thread, the shutdown then hung)
        if me.killed() {
            stop_waiting(&mut g, handles);
            drop(g);
            me.stop_if_killed();
            unreachable!("a thread ended by TerminateThread went on");
        }
        if all {
            if handles.iter().all(|&h| signalled(&mut g, h, false)) {
                let lost = handles.iter().any(|&h| abandoned(&g, h));
                for &h in handles {
                    signalled(&mut g, h, true);
                }
                stop_waiting(&mut g, handles);
                return if lost { WAIT_ABANDONED } else { 0 };
            }
        } else if let Some(k) = handles.iter().position(|&h| signalled(&mut g, h, false)) {
            let lost = abandoned(&g, handles[k]);
            signalled(&mut g, handles[k], true);
            stop_waiting(&mut g, handles);
            return k as u32 + if lost { WAIT_ABANDONED } else { 0 };
        }
        // in line for the semaphores
        let me_id = thread_id();
        for &h in handles {
            if let Some(Obj::Semaphore { waiting, .. }) = g.map.get_mut(&h)
                && !waiting.contains(&me_id)
            {
                waiting.push_back(me_id);
            }
        }
        let (ng, timed_out) = wait_signal(g, until);
        g = ng;
        if timed_out {
            stop_waiting(&mut g, handles);
            return WAIT_TIMEOUT;
        }
    }
}

/// Out of line for the semaphores among `handles` (the others behind it move up).
fn stop_waiting(g: &mut Objects, handles: &[u32]) {
    let me = thread_id();
    let mut moved = false;
    for &h in handles {
        if let Some(Obj::Semaphore { waiting, .. }) = g.map.get_mut(&h) {
            let n = waiting.len();
            waiting.retain(|&t| t != me);
            moved |= waiting.len() != n;
        }
    }
    if moved {
        SIGNAL.notify_all();
    }
}

fn wait_for_single_object(c: &mut Cpu) -> u32 {
    wait(&[arg(c, 0)], false, arg(c, 1))
}

fn wait_for_multiple_objects(c: &mut Cpu) -> u32 {
    let (n, p, all, ms) = (arg(c, 0), arg(c, 1), arg(c, 2), arg(c, 3));
    let hs: Vec<u32> = (0..n).map(|k| mem().rd32(p + 4 * k)).collect();
    wait(&hs, all != 0, ms)
}

fn close_handle(c: &mut Cpu) -> u32 {
    let h = arg(c, 0);
    let mut g = objects();
    // a thread handle stays until the thread ends (it only marks itself done)
    if matches!(g.map.get(&h), Some(Obj::Thread { done: false, .. })) {
        return 1;
    }
    if g.map.remove(&h).is_some() {
        1
    } else {
        set_last_error(ERROR_INVALID_HANDLE);
        0
    }
}

fn duplicate_handle(c: &mut Cpu) -> u32 {
    let (src, out) = (arg(c, 1), arg(c, 3));
    let h = if src == 0xffff_fffe {
        thread_handle_of(thread_id())
    } else {
        src
    };
    if out != 0 {
        mem().wr32(out, h);
    }
    1
}

// ---- threads ------------------------------------------------------------------------------------

fn thread_handle_of(id: u32) -> u32 {
    let g = objects();
    g.map
        .iter()
        .find(|(_, o)| matches!(o, Obj::Thread { id: i, .. } if *i == id))
        .map(|(&h, _)| h)
        .unwrap_or(0xffff_fffe)
}

fn create_thread(c: &mut Cpu) -> u32 {
    let (start, param, flags, id_out) = (arg(c, 2), arg(c, 3), arg(c, 4), arg(c, 5));
    let (tx, rx) = std::sync::mpsc::channel();
    let stack = super::thread_stack();
    std::thread::Builder::new()
        .stack_size(64 << 20)
        .spawn(move || {
            let id = thread_id();
            if flags & 4 != 0 {
                // CREATE_SUSPENDED: it waits in guest_call (turn_take) for ResumeThread
                super::guest_thread(id).suspend();
            }
            tx.send(id).unwrap();
            let mut tc = super::thread_cpu(stack);
            let r = guest_call(&mut tc, start, &[param]);
            let code = if tc.stop != 0 { EXIT_CODE.get() } else { r };
            let mut g = objects();
            for o in g.map.values_mut() {
                if let Obj::Thread {
                    id: i,
                    done,
                    code: c,
                    ..
                } = o
                {
                    if *i == id {
                        *done = true;
                        *c = code;
                    }
                }
            }
            SIGNAL.notify_all();
        })
        .expect("cannot start a thread");
    let id = rx.recv().unwrap();
    if id_out != 0 {
        mem().wr32(id_out, id);
    }
    objects().add(Obj::Thread {
        id,
        done: false,
        code: 0,
    })
}

/// The guest thread a handle names (GetCurrentThread's pseudo handle: the caller).
fn thread_of(h: u32) -> Option<Arc<super::GuestThread>> {
    if h == 0xffff_fffe {
        return Some(super::guest_thread(thread_id()));
    }
    match objects().map.get(&h) {
        Some(&Obj::Thread { id, .. }) => Some(super::guest_thread(id)),
        _ => None,
    }
}

fn resume_thread(c: &mut Cpu) -> u32 {
    thread_of(arg(c, 0)).map_or(0xffff_ffff, |t| t.resume())
}

/// SuspendThread: the thread stops at its next loop head (see `GuestThread`).
fn suspend_thread(c: &mut Cpu) -> u32 {
    let Some(t) = thread_of(arg(c, 0)) else {
        return 0xffff_ffff;
    };
    let was = t.suspend();
    t.wait_if_self();
    was
}

/// SetThreadPriority: the turn goes to waiting threads by priority (see `turn_yield`). Games
/// set their message loop's thread low, timers and audio high, and TIME_CRITICAL while they
/// measure the processor's speed.
fn set_thread_priority(c: &mut Cpu) -> u32 {
    let Some(t) = thread_of(arg(c, 0)) else {
        return 0;
    };
    t.prio.store(arg(c, 1) as i32, Ordering::Relaxed);
    1
}

fn get_thread_priority(c: &mut Cpu) -> u32 {
    thread_of(arg(c, 0)).map_or(0x7fff_ffff, |t| t.prio.load(Ordering::Relaxed) as u32)
}

/// TerminateThread(h, code): the thread stops where a suspension would stop it (a loop head,
/// back from an import, or in a wait without taking anything) and never runs again; its handle
/// is signalled with the code and the mutexes it holds are abandoned. POD's main thread ends
/// its game thread this way while that sleeps (Sleep(5000) once the game is to quit).
fn terminate_thread(c: &mut Cpu) -> u32 {
    let (h, code) = (arg(c, 0), arg(c, 1));
    let id = if h == 0xffff_fffe {
        Some(thread_id())
    } else {
        match objects().map.get(&h) {
            Some(&Obj::Thread { id, .. }) => Some(id),
            _ => None,
        }
    };
    let Some(id) = id else {
        set_last_error(ERROR_INVALID_HANDLE);
        return 0;
    };
    let t = super::guest_thread(id);
    t.terminate();
    {
        let mut g = objects();
        for o in g.map.values_mut() {
            match o {
                Obj::Thread {
                    id: i,
                    done,
                    code: c,
                    ..
                } if *i == id && !*done => {
                    *done = true;
                    *c = code;
                }
                Obj::Mutex {
                    owner,
                    count,
                    abandoned,
                } if *owner == id => {
                    (*owner, *count, *abandoned) = (0, 0, true);
                }
                _ => {}
            }
        }
    }
    SIGNAL.notify_all();
    // a thread ending itself stops here
    t.wait_if_self();
    1
}

fn get_current_thread_id(_: &mut Cpu) -> u32 {
    thread_id()
}

// ---- time ---------------------------------------------------------------------------------------

pub fn start_time() -> Instant {
    static T: OnceLock<Instant> = OnceLock::new();
    *T.get_or_init(Instant::now)
}

pub fn ms_since_start() -> u32 {
    start_time().elapsed().as_millis() as u32
}

/// The guest's clocks (QueryPerformanceCounter, GetTickCount, timeGetTime) are this many
/// µs ahead of `start_time`: a savestate puts them back to its time (`savestate.rs`).
static CLOCK_SHIFT: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(0);

/// The guest's clock in µs.
pub fn guest_us() -> u64 {
    (start_time().elapsed().as_micros() as i64 + CLOCK_SHIFT.load(Ordering::Relaxed)).max(0) as u64
}

/// The guest's clock in ns: what RDTSC reads (`recomp::rt::set_rdtsc_clock`).
pub fn guest_ns() -> u64 {
    (start_time().elapsed().as_nanos() as i64 + CLOCK_SHIFT.load(Ordering::Relaxed) * 1000).max(0)
        as u64
}

/// The guest's clock reads `us` now.
pub fn set_guest_us(us: u64) {
    CLOCK_SHIFT.store(
        us as i64 - start_time().elapsed().as_micros() as i64,
        Ordering::Relaxed,
    );
}

pub fn guest_ms() -> u32 {
    (guest_us() / 1000) as u32
}

fn get_tick_count(_: &mut Cpu) -> u32 {
    guest_ms()
}

fn query_performance_frequency(c: &mut Cpu) -> u32 {
    let p = arg(c, 0);
    mem().wr32(p, 1_000_000);
    mem().wr32(p + 4, 0);
    1
}

fn query_performance_counter(c: &mut Cpu) -> u32 {
    let p = arg(c, 0);
    let t = guest_us();
    mem().wr32(p, t as u32);
    mem().wr32(p + 4, (t >> 32) as u32);
    1
}

fn sleep(c: &mut Cpu) -> u32 {
    let ms = arg(c, 0);
    // Sleep(0) gives the rest of the time slice to the threads that are ready. Guest threads run
    // one at a time here, and a thread back from an import waits for the running one to hand
    // over at a loop head: Nuclear Strike's message loop (PeekMessageA, Sleep(0)) took the turn
    // back some 800 000 times a second, the game thread got little done (slow menu, long
    // loading). With another thread running it really sleeps a millisecond. So does a thread
    // below normal priority: a LOWEST message loop yielded at once whenever the game thread was
    // in host code (Glide, swaps), took and gave the turn ~340 000 times a second and kept a
    // core busy; the game thread was ~10% slower and its frame rate swung more.
    let low = super::my_thread().prio.load(Ordering::Relaxed) < 0;
    if ms == 0 && !super::others_running() && !low {
        std::thread::yield_now()
    } else if ms >= 100 {
        // long enough to be ended by TerminateThread meanwhile (POD's game thread, Sleep(5000)
        // once the game is to quit: asleep, it kept its OpenGL context until the process ended)
        super::my_thread().sleep(Duration::from_millis(ms as u64))
    } else {
        std::thread::sleep(Duration::from_millis(ms.max(1) as u64))
    }
    0
}

// ---- files --------------------------------------------------------------------------------------

/// The mission file opened last (lower case): a savestate is only for the mission it was
/// made in.
pub static LAST_MISSION: Mutex<String> = Mutex::new(String::new());

/// Whether a host path lies inside the game folder: its nearest folder that exists is below
/// it, and the folders still missing are plain names (no `..`). The CD's top folder (the game
/// folder's parent, read as a fallback) is never written.
pub(crate) fn inside_game(p: &std::path::Path) -> bool {
    inside(super::game_dir(), p)
}

fn inside(root: &std::path::Path, p: &std::path::Path) -> bool {
    let mut dir = p.parent();
    while let Some(d) = dir {
        if let Ok(real) = std::fs::canonicalize(d) {
            let rest = p.strip_prefix(d).map_or(false, |r| {
                r.components()
                    .all(|c| matches!(c, std::path::Component::Normal(_)))
            });
            return rest && std::fs::canonicalize(root).is_ok_and(|g| real.starts_with(g));
        }
        dir = d.parent();
    }
    false
}

fn create_file(c: &mut Cpu) -> u32 {
    let (name, access, disp) = (cstr(arg(c, 0)), arg(c, 1), arg(c, 4));
    let write = access & 0x4000_0000 != 0;
    let path = match vfs::resolve(&name) {
        Place::Host(p) => p,
        // a file in a CD image: read where it lies, never written or made
        Place::Image { disc, path } => {
            let found = if write || matches!(disp, 1 | 2 | 5) {
                Err(5) // ERROR_ACCESS_DENIED
            } else {
                vfs::open(disc, &path).ok_or(ERROR_FILE_NOT_FOUND)
            };
            return match found {
                Ok(f) => {
                    if super::trace_api() {
                        log!("CreateFileA {name}: CD {} {path}", disc + 1);
                    }
                    objects().add(Obj::File(Arc::new(Mutex::new(GuestFile::Image(f)))))
                }
                Err(e) => {
                    log!("CreateFileA {name}: CD {} {path}: error {e}", disc + 1);
                    set_last_error(e);
                    INVALID_HANDLE
                }
            };
        }
    };
    if (write || matches!(disp, 2 | 5)) && !inside_game(&path) {
        log!(
            "CreateFileA {name}: writing outside the game folder refused ({})",
            path.display()
        );
        set_last_error(5); // ERROR_ACCESS_DENIED
        return INVALID_HANDLE;
    }

    // a folder the original setup made and ours has not (Motorhead's HiScores): made now
    if write && matches!(disp, 1 | 2 | 4) {
        if let Some(d) = path.parent().filter(|d| !d.exists()) {
            log!("CreateFileA {name}: making the folder {}", d.display());
            let _ = std::fs::create_dir_all(d);
        }
    }
    let mut o = std::fs::OpenOptions::new();
    o.read(access & 0x8000_0000 != 0 || !write).write(write);
    match disp {
        1 => o.create_new(true),
        2 => o.create(true).truncate(true),
        4 => o.create(true),
        5 => o.truncate(true),
        _ => &mut o,
    };
    match o.open(&path) {
        Ok(f) => {
            // writes are few and worth seeing (saves, settings)
            if super::trace_api() || write {
                log!("CreateFileA {name} (access {access:#x}, disposition {disp})");
            }
            if name.to_ascii_lowercase().contains("missions\\") {
                *LAST_MISSION.lock().unwrap() = name.to_ascii_lowercase();
            }
            objects().add(Obj::File(Arc::new(Mutex::new(GuestFile::Host(f)))))
        }
        Err(e) => {
            if super::trace_api() {
                log!("CreateFileA {name}: {e}");
            }
            set_last_error(if e.kind() == std::io::ErrorKind::AlreadyExists {
                80
            } else {
                ERROR_FILE_NOT_FOUND
            });
            INVALID_HANDLE
        }
    }
}

/// A file or folder found by FindFirstFileA.
pub struct FindEntry {
    name: String,
    attributes: u32,
    size: u64,
    time: u64,
}

const FILE_ATTRIBUTE_NORMAL: u32 = 0x80;

/// FILE_ATTRIBUTE_ flags: directory 0x10, read-only 1, else normal 0x80.
fn attributes(md: &std::fs::Metadata) -> u32 {
    if md.is_dir() {
        0x10
    } else if md.permissions().readonly() {
        1
    } else {
        0x80
    }
}

/// The same for a file or folder in a CD image: a folder, or a file that cannot be written.
fn image_attributes(e: &crate::iso::Entry) -> u32 {
    if e.dir { 0x10 } else { 1 }
}

/// A host file time as a FILETIME.
fn file_time(t: std::time::SystemTime) -> u64 {
    let d = t.duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
    d.as_nanos() as u64 / 100 + 116_444_736_000_000_000
}

/// `*` and `?` matched without case; `*.*` matches every name.
pub(super) fn wildcard(mask: &str, name: &str) -> bool {
    fn go(m: &[u8], n: &[u8]) -> bool {
        match (m.first(), n.first()) {
            (None, None) => true,
            (Some(b'*'), _) => go(&m[1..], n) || !n.is_empty() && go(m, &n[1..]),
            (Some(b'?'), Some(_)) => go(&m[1..], &n[1..]),
            (Some(a), Some(b)) => a.eq_ignore_ascii_case(b) && go(&m[1..], &n[1..]),
            _ => false,
        }
    }
    mask == "*.*" || go(mask.as_bytes(), name.as_bytes())
}

/// WIN32_FIND_DATAA: attributes, three times, size, reserved, name (260), short name (14).
fn write_find_data(p: u32, e: &FindEntry) {
    let m = mem();
    m.slice(p, 320).fill(0);
    m.wr32(p, e.attributes);
    for k in 0..3 {
        m.wr32(p + 4 + 8 * k, e.time as u32);
        m.wr32(p + 8 + 8 * k, (e.time >> 32) as u32);
    }
    m.wr32(p + 28, (e.size >> 32) as u32);
    m.wr32(p + 32, e.size as u32);
    put_cstr(p + 44, &e.name, 260);
}

fn find_first_file(c: &mut Cpu) -> u32 {
    let (pattern, data) = (cstr(arg(c, 0)), arg(c, 1));
    let (dir, mask) = match pattern.rfind(['\\', '/']) {
        Some(k) => (&pattern[..k + 1], &pattern[k + 1..]),
        None => ("", pattern.as_str()),
    };
    let entry = |name: String, md: &std::fs::Metadata| FindEntry {
        name,
        attributes: attributes(md),
        size: md.len(),
        time: md.modified().map_or(0, file_time),
    };
    let in_image = |name: String, e: &crate::iso::Entry| FindEntry {
        name,
        attributes: image_attributes(e),
        size: if e.dir { 0 } else { e.size as u64 },
        time: 0,
    };
    let mut entries = Vec::new();
    if !mask.contains(['*', '?']) {
        // a path without wildcards: that file or folder itself
        let host = match vfs::resolve(&pattern) {
            Place::Host(p) => Some(p),
            Place::Image { disc, path } => {
                if let Some(e) = vfs::entry(disc, &path) {
                    entries.push(in_image(mask.to_string(), &e));
                }
                None
            }
        };
        if host.is_none() {
        } else if let Some(md) = host.and_then(|p| std::fs::metadata(p).ok()) {
            entries.push(entry(mask.to_string(), &md));
        } else if super::avi::is_codec_dll(&pattern) {
            entries.push(FindEntry {
                name: mask.to_string(),
                attributes: FILE_ATTRIBUTE_NORMAL,
                size: 0,
                time: 0,
            });
        }
    } else {
        let dir = if dir.is_empty() { "." } else { dir };
        match vfs::resolve(dir) {
            Place::Host(p) => {
                for e in std::fs::read_dir(p).into_iter().flatten().flatten() {
                    let name = e.file_name().to_string_lossy().into_owned();
                    if wildcard(mask, &name) {
                        if let Ok(md) = e.metadata() {
                            entries.push(entry(name, &md));
                        }
                    }
                }
            }
            Place::Image { disc, path } => {
                for e in vfs::list(disc, &path) {
                    if wildcard(mask, &e.name) {
                        entries.push(in_image(e.name.clone(), &e));
                    }
                }
            }
        }
        // what the mount points put into this folder
        for (name, size) in vfs::mounted_in(dir) {
            let known = entries.iter().any(|e| e.name.eq_ignore_ascii_case(&name));
            if !known && wildcard(mask, &name) {
                entries.push(FindEntry {
                    name,
                    attributes: if size.is_some() { 1 } else { 0x10 },
                    size: size.unwrap_or(0),
                    time: 0,
                });
            }
        }
    }
    entries.sort_by_key(|e| e.name.to_lowercase());
    if super::trace_api() {
        log!("FindFirstFileA {pattern}: {} found", entries.len());
    }
    let Some(first) = entries.first() else {
        set_last_error(ERROR_FILE_NOT_FOUND);
        return INVALID_HANDLE;
    };
    write_find_data(data, first);
    objects().add(Obj::Find { entries, next: 1 })
}

fn find_next_file(c: &mut Cpu) -> u32 {
    let (h, data) = (arg(c, 0), arg(c, 1));
    let mut g = objects();
    let Some(Obj::Find { entries, next }) = g.map.get_mut(&h) else {
        drop(g);
        set_last_error(ERROR_INVALID_HANDLE);
        return 0;
    };
    match entries.get(*next) {
        Some(e) => {
            write_find_data(data, e);
            *next += 1;
            1
        }
        None => {
            drop(g);
            set_last_error(18); // ERROR_NO_MORE_FILES
            0
        }
    }
}

fn find_close(c: &mut Cpu) -> u32 {
    objects().map.remove(&arg(c, 0)).is_some() as u32
}

fn get_file_attributes(c: &mut Cpu) -> u32 {
    let path = cstr(arg(c, 0));
    let host = match vfs::resolve(&path) {
        Place::Host(p) => p,
        Place::Image { disc, path } => {
            return match vfs::entry(disc, &path) {
                Some(e) => image_attributes(&e),
                None => {
                    set_last_error(ERROR_FILE_NOT_FOUND);
                    INVALID_HANDLE
                }
            };
        }
    };
    match std::fs::metadata(host) {
        Ok(md) => attributes(&md),
        Err(_) if super::avi::is_codec_dll(&path) => FILE_ATTRIBUTE_NORMAL,
        Err(_) => {
            set_last_error(ERROR_FILE_NOT_FOUND);
            INVALID_HANDLE
        }
    }
}

fn get_file_size(c: &mut Cpu) -> u32 {
    let (h, hi) = (arg(c, 0), arg(c, 1));
    let Some(f) = file_of(h) else {
        set_last_error(ERROR_INVALID_HANDLE);
        return INVALID_HANDLE;
    };
    let n = f.lock().unwrap().len();
    if hi != 0 {
        mem().wr32(hi, (n >> 32) as u32);
    }
    n as u32
}

/// GetCurrentDirectoryA(n, buf): the installed game's folder (relative paths are the game
/// folder's, `host_path`).
fn get_current_directory(c: &mut Cpu) -> u32 {
    let (n, buf) = (arg(c, 0), arg(c, 1));
    let dir = crate::game::id().install_dir;
    if dir.len() as u32 >= n {
        return dir.len() as u32 + 1;
    }
    put_cstr(buf, dir, n)
}

/// GetTempPathA(n, buf): the game's folder, with a backslash (Recoil writes its gamez.err and
/// gamez.out there when the current folder cannot be written).
fn get_temp_path(c: &mut Cpu) -> u32 {
    let (n, buf) = (arg(c, 0), arg(c, 1));
    let dir = format!("{}\\", crate::game::id().install_dir.trim_end_matches('\\'));
    if dir.len() as u32 >= n {
        return dir.len() as u32 + 1;
    }
    put_cstr(buf, &dir, n)
}

/// SetCurrentDirectoryA: relative paths stay the game folder's.
fn set_current_directory(c: &mut Cpu) -> u32 {
    if super::trace_api() {
        log!("SetCurrentDirectoryA {}", cstr(arg(c, 0)));
    }
    1
}

/// GetFullPathNameA(name, n, buf, &file part).
fn get_full_path_name(c: &mut Cpu) -> u32 {
    let (name, n, buf, part) = (cstr(arg(c, 0)), arg(c, 1), arg(c, 2), arg(c, 3));
    let full = if name.len() >= 2 && name.as_bytes()[1] == b':' {
        name.clone()
    } else if let Some(rest) = name.strip_prefix(['\\', '/']) {
        format!("C:\\{rest}")
    } else {
        format!(
            "{}\\{}",
            crate::game::id().install_dir,
            name.trim_start_matches(".\\")
        )
    };
    if full.len() as u32 >= n {
        return full.len() as u32 + 1;
    }
    let len = put_cstr(buf, &full, n);
    if part != 0 {
        let k = full.rfind('\\').map_or(0, |k| k + 1) as u32;
        mem().wr32(part, buf + k);
    }
    len
}

fn create_directory(c: &mut Cpu) -> u32 {
    let p = host_path(&cstr(arg(c, 0)));
    if p.exists() {
        set_last_error(183); // ERROR_ALREADY_EXISTS
        return 0;
    }
    std::fs::create_dir(&p).is_ok() as u32
}

/// DeleteFileA: only inside the game folder (a name found in the CD's top folder, the parent,
/// is never deleted).
fn delete_file(c: &mut Cpu) -> u32 {
    let name = cstr(arg(c, 0));
    let path = host_path(&name);
    if !inside_game(&path) {
        log!(
            "DeleteFileA {name}: outside the game folder, kept ({})",
            path.display()
        );
        set_last_error(5); // ERROR_ACCESS_DENIED
        return 0;
    }
    if std::fs::remove_file(&path).is_ok() {
        1
    } else {
        set_last_error(ERROR_FILE_NOT_FOUND);
        0
    }
}

/// CopyFileA(from, to, fail if it exists): only into the game folder.
fn copy_file(c: &mut Cpu) -> u32 {
    let (from, to) = (host_path(&cstr(arg(c, 0))), host_path(&cstr(arg(c, 1))));
    if !inside_game(&to) {
        log!(
            "CopyFileA {}: outside the game folder, not written",
            to.display()
        );
        set_last_error(5);
        return 0;
    }
    if arg(c, 2) != 0 && to.exists() {
        set_last_error(80); // ERROR_FILE_EXISTS
        return 0;
    }
    match std::fs::copy(&from, &to) {
        Ok(_) => 1,
        Err(_) => {
            set_last_error(ERROR_FILE_NOT_FOUND);
            0
        }
    }
}

/// MoveFileA(from, to): both inside the game folder.
fn move_file(c: &mut Cpu) -> u32 {
    let (from, to) = (host_path(&cstr(arg(c, 0))), host_path(&cstr(arg(c, 1))));
    if !inside_game(&from) || !inside_game(&to) {
        log!(
            "MoveFileA {} -> {}: outside the game folder, kept",
            from.display(),
            to.display()
        );
        set_last_error(5);
        return 0;
    }
    if to.exists() {
        set_last_error(183); // ERROR_ALREADY_EXISTS
        return 0;
    }
    match std::fs::rename(&from, &to) {
        Ok(()) => 1,
        Err(_) => {
            set_last_error(ERROR_FILE_NOT_FOUND);
            0
        }
    }
}

/// GetTempFileNameA(folder, prefix, unique, out): folder\<3 of prefix><hex>.TMP; with unique 0
/// the first name not taken (the file is made, as Windows does).
fn get_temp_file_name(c: &mut Cpu) -> u32 {
    let (dir, prefix, unique, out) = (cstr(arg(c, 0)), cstr(arg(c, 1)), arg(c, 2), arg(c, 3));
    let prefix: String = prefix.chars().take(3).collect();
    let dir = dir.trim_end_matches('\\');
    let name = |n: u32| format!("{dir}\\{prefix}{n:X}.TMP");
    let n = if unique != 0 {
        unique & 0xffff
    } else {
        let n = (1..0xffff)
            .find(|&n| !host_path(&name(n)).exists())
            .unwrap_or(1);
        let path = host_path(&name(n));
        if inside_game(&path) {
            let _ = std::fs::File::create(&path);
        }
        n
    };
    put_cstr(out, &name(n), 260);
    n
}

// ---- .ini files ----------------------------------------------------------------------------------

/// The host path of a profile file: a bare name is in the Windows folder (GetWindowsDirectoryA).
fn profile_path(file: &str) -> std::path::PathBuf {
    if file.contains(['\\', '/', ':']) {
        host_path(file)
    } else {
        host_path(&format!("{WINDOWS_DIR}\\{file}"))
    }
}

/// The lines of a profile file (bytes as Latin-1), none if it does not exist.
fn profile_lines(file: &str) -> Vec<String> {
    std::fs::read(profile_path(file))
        .map(|b| {
            let t: String = b.iter().map(|&b| b as char).collect();
            t.lines().map(str::to_string).collect()
        })
        .unwrap_or_default()
}

/// The name in a section's header line.
fn profile_header(l: &str) -> Option<&str> {
    l.trim().strip_prefix('[')?.strip_suffix(']')
}

/// Where `section` starts (its header line) and ends (the next header or the end).
fn profile_section(lines: &[String], section: &str) -> Option<(usize, usize)> {
    let start = lines
        .iter()
        .position(|l| profile_header(l).is_some_and(|h| h.eq_ignore_ascii_case(section)))?;
    let end = lines[start + 1..]
        .iter()
        .position(|l| profile_header(l).is_some())
        .map_or(lines.len(), |k| start + 1 + k);
    Some((start, end))
}

/// The line of `key` in `lines[lo..hi]` and its value.
fn profile_key(lines: &[String], lo: usize, hi: usize, key: &str) -> Option<(usize, String)> {
    (lo..hi).find_map(|k| {
        let (name, v) = lines[k].split_once('=')?;
        name.trim()
            .eq_ignore_ascii_case(key)
            .then(|| (k, v.trim().to_string()))
    })
}

fn profile_value(file: &str, section: &str, key: &str) -> Option<String> {
    let lines = profile_lines(file);
    let found = profile_section(&lines, section)
        .and_then(|(lo, hi)| profile_key(&lines, lo + 1, hi, key).map(|(_, v)| v));
    // SYSTEM.INI names the video codecs we decode (avi.rs), as if they were installed
    let system_ini = file
        .rsplit(['\\', '/'])
        .next()
        .is_some_and(|f| f.eq_ignore_ascii_case("system.ini"));
    found.or_else(|| {
        (system_ini && section.eq_ignore_ascii_case("Drivers32"))
            .then(|| super::avi::codec_driver(key).map(str::to_string))
            .flatten()
    })
}

/// GetPrivateProfileIntA(section, key, default, file).
fn get_private_profile_int(c: &mut Cpu) -> u32 {
    let (section, key, default, file) =
        (cstr(arg(c, 0)), cstr(arg(c, 1)), arg(c, 2), cstr(arg(c, 3)));
    profile_value(&file, &section, &key)
        .and_then(|v| {
            let digits: String = v
                .chars()
                .enumerate()
                .take_while(|&(k, c)| c.is_ascii_digit() || (k == 0 && c == '-'))
                .map(|(_, c)| c)
                .collect();
            digits.parse::<i32>().ok()
        })
        .map_or(default, |v| v as u32)
}

/// GetPrivateProfileStringA(section, key, default, buf, n, file). A null section lists the
/// sections, a null key the section's keys (each NUL-terminated, a second NUL at the end).
fn get_private_profile_string(c: &mut Cpu) -> u32 {
    let (section, key, default, buf, n, file) = (
        arg(c, 0),
        arg(c, 1),
        arg(c, 2),
        arg(c, 3),
        arg(c, 4),
        cstr(arg(c, 5)),
    );
    if section == 0 || key == 0 {
        let lines = profile_lines(&file);
        let names: Vec<String> = if section == 0 {
            lines
                .iter()
                .filter_map(|l| profile_header(l).map(str::to_string))
                .collect()
        } else {
            profile_section(&lines, &cstr(section)).map_or(Vec::new(), |(lo, hi)| {
                lines[lo + 1..hi]
                    .iter()
                    .filter_map(|l| Some(l.split_once('=')?.0.trim().to_string()))
                    .collect()
            })
        };
        if n < 2 {
            return 0;
        }
        let mut out: Vec<u8> = Vec::new();
        for name in names {
            out.extend(name.chars().map(|c| c as u8));
            out.push(0);
        }
        out.push(0);
        let k = out.len().max(2).min(n as usize);
        out.resize(k, 0);
        out[k - 2] = 0;
        out[k - 1] = 0;
        mem().slice(buf, k).copy_from_slice(&out);
        return (k - 2) as u32;
    }
    let v = profile_value(&file, &cstr(section), &cstr(key)).unwrap_or_else(|| {
        if default == 0 {
            String::new()
        } else {
            cstr(default)
        }
    });
    put_cstr(buf, &v, n)
}

/// WritePrivateProfileStringA(section, key, value, file): a null key removes the section, a
/// null value the key. Only inside the game folder.
fn write_private_profile_string(c: &mut Cpu) -> u32 {
    let (section, key, value, file) = (cstr(arg(c, 0)), arg(c, 1), arg(c, 2), cstr(arg(c, 3)));
    let path = profile_path(&file);
    if !inside_game(&path) {
        log!(
            "WritePrivateProfileStringA {}: outside the game folder, not written",
            path.display()
        );
        return 0;
    }
    let mut lines = profile_lines(&file);
    let found = profile_section(&lines, &section);
    if key == 0 {
        if let Some((lo, hi)) = found {
            lines.drain(lo..hi);
        }
    } else {
        let key = cstr(key);
        let (lo, hi) = found.unwrap_or_else(|| {
            lines.push(format!("[{section}]"));
            (lines.len() - 1, lines.len())
        });
        match (profile_key(&lines, lo + 1, hi, &key), value) {
            (Some((k, _)), 0) => {
                lines.remove(k);
            }
            (Some((k, _)), v) => lines[k] = format!("{key}={}", cstr(v)),
            (None, 0) => {}
            (None, v) => lines.insert(hi, format!("{key}={}", cstr(v))),
        }
    }
    let text: Vec<u8> = lines
        .iter()
        .flat_map(|l| l.chars().map(|c| c as u8).chain(*b"\r\n"))
        .collect();
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    std::fs::write(&path, text).is_ok() as u32
}

/// The Windows folder the game is told about (GetWindowsDirectoryA); a profile file named
/// without a folder is there, below the game folder (`host_path`).
const WINDOWS_DIR: &str = "C:\\WINDOWS";

fn get_windows_directory(c: &mut Cpu) -> u32 {
    let (buf, n) = (arg(c, 0), arg(c, 1));
    if WINDOWS_DIR.len() as u32 >= n {
        return WINDOWS_DIR.len() as u32 + 1;
    }
    put_cstr(buf, WINDOWS_DIR, n)
}

/// VirtualQuery(address, &info, size): an address on the calling thread's stack (its TIB's
/// limits) is in one committed region from the stack's low end (Watcom's runtime takes the
/// allocation base as the stack's end for its stack check: "Stack Overflow!"); anything else
/// is a committed read-write page of its own.
fn virtual_query(c: &mut Cpu) -> u32 {
    let (a, p, n) = (arg(c, 0), arg(c, 1), arg(c, 2));
    if n < 28 {
        return 0;
    }
    let m = mem();
    let page = a & !0xfff;
    let (hi, lo) = (m.rd32(c.fs_base + 4), m.rd32(c.fs_base + 8));
    let (base, size) = if (lo..hi).contains(&a) {
        (lo, hi - page)
    } else {
        (page, 0x1000)
    };
    // base, allocation base, allocation protect, region size, state, protect, type
    let info = [page, base, 4, size, 0x1000, 4, 0x2_0000];
    for (k, v) in info.into_iter().enumerate() {
        m.wr32(p + 4 * k as u32, v);
    }
    28
}

/// GetExitCodeProcess(h, &code): the processes started (CreateProcessA) have ended with 0.
fn get_exit_code_process(c: &mut Cpu) -> u32 {
    if arg(c, 1) != 0 {
        mem().wr32(arg(c, 1), 0);
    }
    1
}

/// GetProfileIntA(section, key, default): win.ini has nothing.
fn get_profile_int(c: &mut Cpu) -> u32 {
    arg(c, 2)
}

/// GetProfileStringA(section, key, default, buf, n): win.ini has nothing, the default is
/// copied.
fn get_profile_string(c: &mut Cpu) -> u32 {
    let (def, buf, n) = (arg(c, 2), arg(c, 3), arg(c, 4));
    let def = if def == 0 { String::new() } else { cstr(def) };
    put_cstr(buf, &def, n)
}

/// GetPriorityClass(process): NORMAL_PRIORITY_CLASS.
fn get_priority_class(_: &mut Cpu) -> u32 {
    0x20
}

/// ReadProcessMemory(process, from, to, n, &done): our own memory only, copied.
fn read_process_memory(c: &mut Cpu) -> u32 {
    let (from, to, n, done) = (arg(c, 1), arg(c, 2), arg(c, 3), arg(c, 4));
    let m = mem();
    let bytes = m.slice(from, n as usize).to_vec();
    m.slice(to, n as usize).copy_from_slice(&bytes);
    if done != 0 {
        m.wr32(done, n);
    }
    1
}

/// SearchPathA(path, file, extension, n, buf, &file part): the file (with the extension if it
/// has none) in the folder given, else in the game's folder; its full path into buf.
fn search_path(c: &mut Cpu) -> u32 {
    let (dir, file, ext, n, buf, part) = (
        arg(c, 0),
        arg(c, 1),
        arg(c, 2),
        arg(c, 3),
        arg(c, 4),
        arg(c, 5),
    );
    let mut name = cstr(file);
    if ext != 0 && !name.rsplit(['\\', '/']).next().unwrap_or("").contains('.') {
        name += &cstr(ext);
    }
    let dir = if dir != 0 {
        cstr(dir)
    } else {
        crate::game::id().install_dir.to_string()
    };
    let full = if name.contains(':') || name.starts_with('\\') {
        name
    } else {
        format!("{}\\{name}", dir.trim_end_matches('\\'))
    };
    if !host_path(&full).exists() {
        set_last_error(ERROR_FILE_NOT_FOUND);
        return 0;
    }
    if full.len() as u32 >= n {
        return full.len() as u32 + 1;
    }
    let k = put_cstr(buf, &full, n);
    if part != 0 {
        let at = full.rfind('\\').map_or(0, |i| i + 1) as u32;
        mem().wr32(part, buf + at);
    }
    k
}

/// The views MapViewOfFile gave: address -> (file, offset, length, written back).
static VIEWS: Mutex<BTreeMap<u32, (Arc<Mutex<GuestFile>>, u64, u32, bool)>> =
    Mutex::new(BTreeMap::new());

/// CreateFileMappingA(file, security, protect, size high, size low, name): a mapping of a
/// file we opened; a size past the file's end makes the file that long (as Windows does).
fn create_file_mapping(c: &mut Cpu) -> u32 {
    let (h, hi, lo) = (arg(c, 0), arg(c, 3), arg(c, 4));
    let Some(f) = file_of(h) else {
        log!("CreateFileMappingA({h:#x}): only files can be mapped");
        set_last_error(ERROR_INVALID_HANDLE);
        return 0;
    };
    let size = (hi as u64) << 32 | lo as u64;
    {
        let g = f.lock().unwrap();
        if size > g.len() && g.set_len(size).is_err() {
            set_last_error(5); // ERROR_ACCESS_DENIED
            return 0;
        }
    }
    objects().add(Obj::Mapping(f))
}

/// MapViewOfFile(mapping, access, offset high, offset low, bytes): the file's bytes copied
/// into guest memory; a view with FILE_MAP_WRITE (2) is written back by UnmapViewOfFile.
fn map_view_of_file(c: &mut Cpu) -> u32 {
    let (h, access, hi, lo, n) = (arg(c, 0), arg(c, 1), arg(c, 2), arg(c, 3), arg(c, 4));
    let f = match objects().map.get(&h) {
        Some(Obj::Mapping(f)) => f.clone(),
        _ => {
            set_last_error(ERROR_INVALID_HANDLE);
            return 0;
        }
    };
    let at = (hi as u64) << 32 | lo as u64;
    let mut g = f.lock().unwrap();
    let len = g.len().saturating_sub(at);
    let n = if n == 0 { len } else { (n as u64).min(len) } as u32;
    let p = alloc(n.max(1));
    let pos = g.stream_position().unwrap_or(0);
    let ok =
        g.seek(SeekFrom::Start(at)).is_ok() && g.read_exact(mem().slice(p, n as usize)).is_ok();
    let _ = g.seek(SeekFrom::Start(pos));
    drop(g);
    if !ok {
        free(p);
        return 0;
    }
    VIEWS.lock().unwrap().insert(p, (f, at, n, access & 2 != 0));
    p
}

/// UnmapViewOfFile(address): a writable view goes back into its file.
fn unmap_view_of_file(c: &mut Cpu) -> u32 {
    let p = arg(c, 0);
    let Some((f, at, n, write)) = VIEWS.lock().unwrap().remove(&p) else {
        return 0;
    };
    if write {
        let mut g = f.lock().unwrap();
        let pos = g.stream_position().unwrap_or(0);
        let _ = g
            .seek(SeekFrom::Start(at))
            .and_then(|_| g.write_all(mem().slice(p, n as usize)));
        let _ = g.seek(SeekFrom::Start(pos));
    }
    free(p);
    1
}

/// WinExec(command, show): no other program is started; 2 is ERROR_FILE_NOT_FOUND.
fn win_exec(c: &mut Cpu) -> u32 {
    log!("WinExec {:?}: not started", cstr(arg(c, 0)));
    2
}

/// LoadModule(name, parameters): no other programs run (ERROR_FILE_NOT_FOUND, below 32).
fn load_module(c: &mut Cpu) -> u32 {
    log!("LoadModule {:?}: not started", cstr(arg(c, 0)));
    2
}

/// CreateProcessA: no other programs run (Mplayer, the setup).
fn create_process(c: &mut Cpu) -> u32 {
    log!(
        "CreateProcessA {:?} {:?}: not started",
        cstr(arg(c, 0)),
        cstr(arg(c, 1))
    );
    set_last_error(ERROR_FILE_NOT_FOUND);
    0
}

/// WriteConsoleA(h, text, n, written, reserved): into our log.
fn write_console(c: &mut Cpu) -> u32 {
    let (p, n, written) = (arg(c, 1), arg(c, 2), arg(c, 3));
    let text = String::from_utf8_lossy(mem().slice(p, n as usize)).into_owned();
    log!("console: {}", text.trim_end());
    if written != 0 {
        mem().wr32(written, n);
    }
    1
}

/// GetConsoleMode / SetConsoleMode / ReadConsoleInputA: there is no console.
fn no_console(_: &mut Cpu) -> u32 {
    set_last_error(6); // ERROR_INVALID_HANDLE
    0
}

/// Sectors a cluster, bytes a sector, free clusters, clusters of a drive: 1 GB free of 2 GB,
/// the CD (D:) full as every CD is. Games tell a CD from a copy on a hard disk by it (POD
/// before the championship's end video: "Please insert POD CD-ROM").
fn disk_space(drive: u8) -> [u32; 4] {
    match drive.to_ascii_uppercase() {
        b'D' => [1, 2048, 0, 330_000],
        _ => [8, 512, 262_144, 524_288],
    }
}

/// GetDiskFreeSpaceA(root, sectors a cluster, bytes a sector, free clusters, clusters); no
/// root: the current drive.
fn get_disk_free_space(c: &mut Cpu) -> u32 {
    let root = arg(c, 0);
    let drive = if root == 0 { b'C' } else { mem().rd8(root) };
    for (k, v) in (1..).zip(disk_space(drive)) {
        if arg(c, k) != 0 {
            mem().wr32(arg(c, k), v);
        }
    }
    1
}

fn file_of(h: u32) -> Option<Arc<Mutex<GuestFile>>> {
    match objects().map.get(&h) {
        Some(Obj::File(f)) => Some(f.clone()),
        _ => None,
    }
}

fn read_file(c: &mut Cpu) -> u32 {
    let (h, buf, n, done) = (arg(c, 0), arg(c, 1), arg(c, 2), arg(c, 3));
    let Some(f) = file_of(h) else {
        set_last_error(ERROR_INVALID_HANDLE);
        return 0;
    };
    if buf < 0x10000 && n != 0 {
        log!("ReadFile of {n:#x} bytes to {buf:#x}: no access");
        set_last_error(998); // ERROR_NOACCESS
        return 0;
    }
    // read beside guest memory and put in at once: a picture between logic frames does not
    // wait for the disk (`hold_memory`)
    let mut data = Vec::new();
    let read = (&mut *f.lock().unwrap())
        .take(n as u64)
        .read_to_end(&mut data);
    if read.is_err() {
        return 0;
    }
    let got = data.len();
    let _memory = super::hold_memory();
    mem().slice(buf, got).copy_from_slice(&data);
    if done != 0 {
        mem().wr32(done, got as u32);
    }
    1
}

fn write_file(c: &mut Cpu) -> u32 {
    let (h, buf, n, done) = (arg(c, 0), arg(c, 1), arg(c, 2), arg(c, 3));
    let data = mem().slice(buf, n as usize).to_vec();
    let ok = match objects().map.get(&h) {
        Some(Obj::Std(_)) => {
            eprint!("{}", String::from_utf8_lossy(&data));
            true
        }
        Some(Obj::File(f)) => f.lock().unwrap().write_all(&data).is_ok(),
        _ => false,
    };
    if done != 0 {
        mem().wr32(done, if ok { n } else { 0 });
    }
    ok as u32
}

fn set_file_pointer(c: &mut Cpu) -> u32 {
    let (h, lo, hi_p, how) = (arg(c, 0), arg(c, 1), arg(c, 2), arg(c, 3));
    let Some(f) = file_of(h) else {
        set_last_error(ERROR_INVALID_HANDLE);
        return 0xffff_ffff;
    };
    let d = if hi_p != 0 {
        ((mem().rd32(hi_p) as u64) << 32 | lo as u64) as i64
    } else {
        lo as i32 as i64
    };
    let pos = match how {
        0 => SeekFrom::Start(d as u64),
        1 => SeekFrom::Current(d),
        _ => SeekFrom::End(d),
    };
    match f.lock().unwrap().seek(pos) {
        Ok(p) => {
            if hi_p != 0 {
                mem().wr32(hi_p, (p >> 32) as u32);
            }
            p as u32
        }
        Err(_) => {
            set_last_error(131);
            0xffff_ffff
        }
    }
}

fn set_end_of_file(c: &mut Cpu) -> u32 {
    let Some(f) = file_of(arg(c, 0)) else {
        return 0;
    };
    let mut f = f.lock().unwrap();
    let Ok(p) = f.stream_position() else { return 0 };
    f.set_len(p).is_ok() as u32
}

fn flush_file_buffers(c: &mut Cpu) -> u32 {
    file_of(arg(c, 0)).map_or(0, |f| f.lock().unwrap().flush().is_ok() as u32)
}

fn get_std_handle(c: &mut Cpu) -> u32 {
    let n = arg(c, 0);
    let mut g = objects();
    if let Some((&h, _)) = g
        .map
        .iter()
        .find(|(_, o)| matches!(o, Obj::Std(k) if *k == n))
    {
        return h;
    }
    g.add(Obj::Std(n))
}

fn get_file_type(c: &mut Cpu) -> u32 {
    match objects().map.get(&arg(c, 0)) {
        Some(Obj::File(_)) => 1,
        Some(Obj::Std(_)) => 2,
        _ => 0,
    }
}

// ---- simple ones --------------------------------------------------------------------------------

fn ret0(_: &mut Cpu) -> u32 {
    0
}
fn ret1(_: &mut Cpu) -> u32 {
    1
}
fn get_last_error(_: &mut Cpu) -> u32 {
    super::LAST_ERROR.get()
}
fn set_last_error_imp(c: &mut Cpu) -> u32 {
    set_last_error(arg(c, 0));
    0
}
fn get_current_process(_: &mut Cpu) -> u32 {
    0xffff_ffff
}
fn get_current_thread(_: &mut Cpu) -> u32 {
    0xffff_fffe
}
fn first_arg(c: &mut Cpu) -> u32 {
    arg(c, 0)
}
/// The DLLs the game loads itself: glide2x.dll is ours (`glide.rs`).
fn load_library(c: &mut Cpu) -> u32 {
    let name = cstr(arg(c, 0));
    if name.eq_ignore_ascii_case("glide2x.dll") {
        return super::glide::MODULE;
    }
    // PowerVR's sgl.dll (`sgl.rs`): a PC with both boards, as many had; the game's own menu
    // chooses (Ultim@te Race)
    if name.eq_ignore_ascii_case("sgl.dll") {
        return super::sgl::MODULE;
    }
    // a game DLL: its DllMain runs now if it has not yet
    if let Some(m) = module::module(&name) {
        module::attach(c, m);
        return m.base;
    }
    if let Some(h) = module::system_module(&name) {
        return h;
    }
    log!("LoadLibraryA({name}): not available");
    // ERROR_DLL_NOT_FOUND, as Windows 95 and 98 answer (NT: 126). Ultim@te Race takes any
    // other code for a driver that is there but failed
    set_last_error(1157);
    0
}
fn get_proc_address(c: &mut Cpu) -> u32 {
    let (h, name) = (arg(c, 0), arg(c, 1));
    let name = if name > 0xffff {
        cstr(name)
    } else {
        format!("#{name}")
    };
    if h == super::glide::MODULE {
        return super::glide::proc_address(&name);
    }
    if h == super::sgl::MODULE {
        return super::sgl::proc_address(&name);
    }
    let a = match module::module_at(h) {
        Some(m) => m.export(&name),
        None => module::system_proc(h, &name),
    };
    if a == 0 {
        log!("GetProcAddress({h:#x}, {name}): not available");
        set_last_error(127);
    }
    a
}

pub const IMPORTS: &[Import] = &[
    ("GetVersion", 0, get_version),
    ("GetCommandLineA", 0, get_command_line),
    ("GetCommandLineW", 0, get_command_line_w),
    ("GetTimeZoneInformation", 1, get_time_zone_information),
    ("GetVersionExA", 1, get_version_ex),
    ("LocalAlloc", 2, local_alloc),
    ("LocalFree", 1, local_free),
    ("LocalReAlloc", 3, local_realloc),
    ("LocalLock", 1, global_same),
    ("LocalUnlock", 1, ret1),
    ("LocalSize", 1, local_size),
    ("GlobalReAlloc", 3, local_realloc),
    ("GlobalSize", 1, local_size),
    ("GlobalFlags", 1, ret0),
    ("GetSystemTime", 1, get_local_time),
    ("GetLocalTime", 1, get_local_time),
    ("FileTimeToLocalFileTime", 2, file_time_to_local_file_time),
    ("LocalFileTimeToFileTime", 2, file_time_to_local_file_time),
    ("FileTimeToSystemTime", 2, file_time_to_system_time),
    ("SystemTimeToFileTime", 2, system_time_to_file_time),
    ("CompareFileTime", 2, compare_file_time),
    ("GetUserDefaultLCID", 0, get_user_default_lcid),
    ("GetThreadLocale", 0, get_user_default_lcid),
    ("GetSystemDefaultLangID", 0, get_user_default_lcid),
    ("IsValidCodePage", 1, ret1),
    ("IsValidLocale", 2, ret1),
    ("IsDBCSLeadByte", 1, ret0),
    ("MulDiv", 3, mul_div),
    ("lstrcatA", 2, lstrcat),
    ("lstrcpynA", 3, lstrcpyn),
    ("lstrcmpA", 2, lstrcmp),
    ("FindResourceA", 3, find_resource),
    ("FindFirstFileA", 2, find_first_file),
    ("FindNextFileA", 2, find_next_file),
    ("FindClose", 1, find_close),
    ("GetFileAttributesA", 1, get_file_attributes),
    ("GetFileSize", 2, get_file_size),
    ("GetCurrentDirectoryA", 2, get_current_directory),
    ("SetCurrentDirectoryA", 1, set_current_directory),
    ("GetTempPathA", 2, get_temp_path),
    ("GetFullPathNameA", 4, get_full_path_name),
    ("CreateDirectoryA", 2, create_directory),
    ("DeleteFileA", 1, delete_file),
    ("GetDiskFreeSpaceA", 5, get_disk_free_space),
    ("FormatMessageA", 7, format_message),
    ("GetSystemDirectoryA", 2, get_system_directory),
    ("LoadResource", 2, load_resource),
    ("LockResource", 1, first_arg),
    ("SizeofResource", 2, sizeof_resource),
    ("FreeResource", 1, ret1),
    ("lstrcmpiA", 2, lstrcmpi),
    ("GlobalMemoryStatus", 1, global_memory_status),
    ("InterlockedExchange", 2, interlocked_exchange),
    ("GetCurrentProcessId", 0, get_current_process_id),
    ("GetProcessVersion", 1, get_process_version),
    ("SetUnhandledExceptionFilter", 1, ret0),
    ("IsBadReadPtr", 2, ret0),
    ("IsBadWritePtr", 2, ret0),
    ("IsBadCodePtr", 1, ret0),
    ("TlsFree", 1, ret1),
    ("DisableThreadLibraryCalls", 1, ret1),
    ("GetStartupInfoA", 1, get_startup_info),
    ("GetModuleHandleA", 1, get_module_handle),
    ("GetModuleFileNameA", 3, get_module_file_name),
    ("GetEnvironmentStrings", 0, get_environment_strings),
    ("GetEnvironmentStringsW", 0, get_environment_strings),
    ("FreeEnvironmentStringsA", 1, ret1),
    ("FreeEnvironmentStringsW", 1, ret1),
    ("SetEnvironmentVariableA", 2, ret1),
    ("SetEnvironmentVariableW", 2, ret1),
    ("ExitProcess", 1, exit_process),
    ("TerminateProcess", 2, exit_process_from_terminate),
    ("ExitThread", 1, exit_thread),
    ("GetSystemInfo", 1, get_system_info),
    ("GetComputerNameA", 2, get_computer_name),
    ("OutputDebugStringA", 1, output_debug_string),
    ("RaiseException", 4, raise_exception),
    ("RtlUnwind", 4, ret0),
    ("UnhandledExceptionFilter", 1, ret0),
    ("DebugBreak", 0, ret0),
    ("Beep", 2, ret1),
    ("SetErrorMode", 1, ret0),
    ("GetLastError", 0, get_last_error),
    ("SetLastError", 1, set_last_error_imp),
    ("GetCurrentProcess", 0, get_current_process),
    ("GetCurrentThread", 0, get_current_thread),
    ("GetCurrentThreadId", 0, get_current_thread_id),
    ("SetHandleCount", 1, first_arg),
    ("SetStdHandle", 2, ret1),
    ("LoadLibraryA", 1, load_library),
    ("FreeLibrary", 1, ret1),
    ("GetProcAddress", 2, get_proc_address),
    ("GetLogicalDrives", 0, get_logical_drives),
    ("GetDriveTypeA", 1, get_drive_type),
    ("GetLogicalDriveStringsA", 2, get_logical_drive_strings),
    ("GetVolumeInformationA", 8, get_volume_information),
    ("GetACP", 0, get_acp),
    ("GetOEMCP", 0, get_oemcp),
    ("GetCPInfo", 2, get_cp_info),
    ("MultiByteToWideChar", 6, multi_byte_to_wide_char),
    ("WideCharToMultiByte", 8, wide_char_to_multi_byte),
    ("GetStringTypeA", 5, get_string_type_a),
    ("GetStringTypeW", 4, get_string_type_w),
    ("LCMapStringA", 6, lc_map_string_a),
    ("LCMapStringW", 6, lc_map_string_w),
    ("CompareStringA", 6, compare_string_a),
    ("CompareStringW", 6, compare_string_w),
    ("GetLocaleInfoA", 4, get_locale_info_a),
    ("GetLocaleInfoW", 4, get_locale_info_w),
    ("lstrlenA", 1, lstrlen),
    ("lstrcpyA", 2, lstrcpy),
    ("HeapCreate", 3, heap_create),
    ("HeapDestroy", 1, ret1),
    ("HeapAlloc", 3, heap_alloc),
    ("HeapFree", 3, heap_free),
    ("HeapReAlloc", 4, heap_realloc),
    ("HeapSize", 3, heap_size),
    ("VirtualAlloc", 4, virtual_alloc),
    ("VirtualFree", 3, virtual_free),
    ("VirtualProtect", 4, virtual_protect),
    ("GlobalAlloc", 2, global_alloc),
    ("GlobalFree", 1, global_free),
    ("GlobalLock", 1, global_same),
    ("GlobalHandle", 1, global_same),
    ("GlobalUnlock", 1, global_unlock),
    ("TlsAlloc", 0, tls_alloc),
    ("TlsGetValue", 1, tls_get_value),
    ("TlsSetValue", 2, tls_set_value),
    ("InitializeCriticalSection", 1, init_cs),
    ("DeleteCriticalSection", 1, delete_cs),
    ("EnterCriticalSection", 1, enter_cs),
    ("LeaveCriticalSection", 1, leave_cs),
    ("InterlockedIncrement", 1, interlocked_increment),
    ("InterlockedDecrement", 1, interlocked_decrement),
    ("CreateEventA", 4, create_event),
    ("SetEvent", 1, set_event),
    ("ResetEvent", 1, reset_event),
    ("PulseEvent", 1, pulse_event),
    ("CreateMutexA", 3, create_mutex),
    ("ReleaseMutex", 1, release_mutex),
    ("CopyFileA", 3, copy_file),
    ("MoveFileA", 2, move_file),
    ("GetTempFileNameA", 4, get_temp_file_name),
    ("CreateProcessA", 10, create_process),
    ("GetProfileIntA", 3, get_profile_int),
    ("GetProfileStringA", 5, get_profile_string),
    ("GetPriorityClass", 1, get_priority_class),
    ("ReadProcessMemory", 5, read_process_memory),
    ("SearchPathA", 6, search_path),
    ("CreateFileMappingA", 6, create_file_mapping),
    ("MapViewOfFile", 5, map_view_of_file),
    ("UnmapViewOfFile", 1, unmap_view_of_file),
    ("WinExec", 2, win_exec),
    ("GetPrivateProfileIntA", 4, get_private_profile_int),
    ("GetPrivateProfileStringA", 6, get_private_profile_string),
    (
        "WritePrivateProfileStringA",
        4,
        write_private_profile_string,
    ),
    ("GetWindowsDirectoryA", 2, get_windows_directory),
    ("VirtualQuery", 3, virtual_query),
    ("DosDateTimeToFileTime", 3, dos_date_time_to_file_time),
    ("FileTimeToDosDateTime", 3, file_time_to_dos_date_time),
    ("WriteProfileStringA", 3, write_profile_string),
    ("GetExitCodeProcess", 2, get_exit_code_process),
    ("GetModuleFileNameW", 3, get_module_file_name_w),
    ("CreateSemaphoreA", 4, create_semaphore),
    ("ReleaseSemaphore", 3, release_semaphore),
    ("SetPriorityClass", 2, ret1),
    // serial ports (a link cable): there are none, CreateFileA("COM1") fails before these
    ("SetupComm", 3, ret0),
    ("GetCommState", 2, ret0),
    ("SetCommState", 2, ret0),
    ("SetCommTimeouts", 2, ret0),
    ("GetCommProperties", 2, ret0),
    ("PurgeComm", 2, ret0),
    ("ClearCommBreak", 1, ret0),
    ("ClearCommError", 3, ret0),
    ("GetOverlappedResult", 4, ret0),
    ("LoadModule", 2, load_module),
    ("WriteConsoleA", 5, write_console),
    ("GetConsoleMode", 2, no_console),
    ("SetConsoleMode", 2, no_console),
    ("ReadConsoleInputA", 4, no_console),
    ("SetConsoleCtrlHandler", 2, ret1),
    ("GetUserDefaultLangID", 0, get_user_default_lcid),
    ("WaitForSingleObject", 2, wait_for_single_object),
    ("WaitForMultipleObjects", 4, wait_for_multiple_objects),
    ("WaitForMultipleObjectsEx", 5, wait_for_multiple_objects),
    ("CloseHandle", 1, close_handle),
    ("DuplicateHandle", 7, duplicate_handle),
    ("CreateThread", 6, create_thread),
    ("ResumeThread", 1, resume_thread),
    ("SuspendThread", 1, suspend_thread),
    ("TerminateThread", 2, terminate_thread),
    ("SetThreadPriority", 2, set_thread_priority),
    ("GetThreadPriority", 1, get_thread_priority),
    ("GetTickCount", 0, get_tick_count),
    ("QueryPerformanceFrequency", 1, query_performance_frequency),
    ("QueryPerformanceCounter", 1, query_performance_counter),
    ("Sleep", 1, sleep),
    ("SleepEx", 2, sleep),
    ("CreateFileA", 7, create_file),
    ("ReadFile", 5, read_file),
    ("WriteFile", 5, write_file),
    ("SetFilePointer", 4, set_file_pointer),
    ("SetEndOfFile", 1, set_end_of_file),
    ("FlushFileBuffers", 1, flush_file_buffers),
    ("GetStdHandle", 1, get_std_handle),
    ("GetFileType", 1, get_file_type),
];

fn exit_process_from_terminate(c: &mut Cpu) -> u32 {
    let code = arg(c, 1);
    log!("TerminateProcess({code})");
    super::advapi32::save();
    terminate(code)
}

#[cfg(test)]
mod tests {
    use super::{disk_space, inside};

    /// Granny (0x484093) takes itself for running already unless GetLastError is 0 after
    /// CreateMutexA("CRUX_MUTEX"); an earlier call's error was still there.
    #[test]
    fn a_new_mutex_clears_the_last_error() {
        use recomp::rt::{Cpu, ESP};
        crate::platform::reserve_memory();
        let m = crate::platform::mem();
        let mut c = Cpu::new(m);
        c.r[ESP] = crate::platform::alloc(0x20);
        for k in 0..4 {
            m.wr32(c.r[ESP] + 4 + 4 * k, 0);
        }
        crate::platform::set_last_error(2);
        assert_ne!(super::create_mutex(&mut c), 0);
        assert_eq!(super::get_last_error(&mut c), 0);
    }

    #[test]
    fn a_cd_has_no_free_space() {
        // POD's CD check (0x4a9258) takes a drive with free clusters for a copy
        assert_eq!(disk_space(b'D')[2], 0);
        assert_eq!(disk_space(b'd')[2], 0);
        // the hard disk has room for saves
        assert!(disk_space(b'C')[2] > 0);
    }

    #[test]
    fn writes_inside_the_game_folder_also_into_missing_folders() {
        let root = std::env::temp_dir().join(format!("inside_test_{}", std::process::id()));
        let game = root.join("game");
        std::fs::create_dir_all(game.join("Game")).unwrap();
        assert!(inside(&game, &game.join("Game").join("a.cfg")));
        // Motorhead's HiScores: a folder the setup did not make
        assert!(inside(&game, &game.join("HiScores").join("x.MHI")));
        assert!(inside(&game, &game.join("a").join("b").join("c.txt")));
        // never above the game folder
        assert!(!inside(&game, &root.join("x.txt")));
        assert!(!inside(
            &game,
            &game.join("Missing").join("..").join("..").join("x.txt")
        ));
        std::fs::remove_dir_all(&root).unwrap();
    }
}
