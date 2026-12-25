//! The platform layer: the Windows and DirectX functions the game imports, implemented in
//! Rust on guest memory, and everything around them (process start, guest heap, handles,
//! threads that take turns, calls back into game code).
//!
//! Imports are reached through thunks: every IAT slot holds an address in the thunk area,
//! a call there ends in `rt_foreign` and our event handler, which runs the Rust function,
//! puts its result in eax and removes the return address and (stdcall) arguments.

pub mod adpcm;
pub mod advapi32;
pub mod avi;
pub mod bloom;
pub mod cdaudio;
pub mod cheats;
pub mod cinepak;
pub mod comctl;
pub mod cursor;
pub mod cxx_eh;
pub mod d3d;
pub mod ddraw;
pub mod dialog;
pub mod dinput;
pub mod display;
pub mod dplay;
pub mod dshow;
pub mod dsound;
#[cfg(windows)]
pub mod dualsense;
pub mod fill;
pub mod force_feedback;
pub mod frame_limit;
pub mod gdi32;
pub mod gl;
pub mod glide;
pub mod hd;
pub mod input_clock;
pub mod kernel32;
pub mod menu;
pub mod menupad;
pub mod miles;
pub mod misc;
pub mod mmio;
pub mod module;
pub mod options;
pub mod picture_log;
pub mod pvr;
pub mod record;
pub mod sample;
pub mod savestate;
pub mod setting;
pub mod sgl;
pub mod smooth;
pub mod stats;
pub mod sysinfo;
pub mod text;
pub mod tween;
pub mod user32;
pub mod vblank;
pub mod vfs;
pub mod waveout;
pub mod wheel;
pub mod wheel_force;
pub mod window;

use recomp::image::Image;
pub use recomp::image::ResId;
use recomp::rt::{self, Cpu, EAX, ESP, Event, Memory};
use std::cell::Cell;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::{Condvar, Mutex, MutexGuard, OnceLock};

// guest address space
pub const TIB: u32 = 0x0001_0000;
pub const STACK_LO: u32 = 0x0010_0000;
pub const STACK_HI: u32 = 0x0040_0000;
pub const IMAGE_BASE: u32 = 0x0040_0000;
const ARENA_LO: u32 = 0x0100_0000;
const ARENA_HI: u32 = 0x4000_0000;
const THUNK_LO: u32 = 0x7f00_0000;
const THUNK_N: u32 = 0x4000;
/// return address of host calls into guest code (never jumped to: `ret` returns to the host)
const RET_MAGIC: u32 = 0x7ffe_0000;

static MEM: OnceLock<Memory> = OnceLock::new();

/// Reserve the guest memory, at `rt::FIXED_BASE` if it is free: done before the game is
/// compiled (the code then takes the base as a constant, `lift::FIXED_BASE`), and early,
/// before other allocations may take the place.
pub fn reserve_memory() {
    let m = MEM.get_or_init(Memory::reserve_fixed);
    if m.base as usize == rt::FIXED_BASE {
        recomp::lift::FIXED_BASE.store(m.base as u64, Ordering::Relaxed);
    } else {
        eprintln!(
            "guest memory at {:#x}, not {:#x}: its base is read at run time",
            m.base as usize,
            rt::FIXED_BASE
        );
    }
}

/// Guest memory.
pub fn mem() -> &'static Memory {
    MEM.get().expect("guest memory not set up")
}

macro_rules! log {
    ($($t:tt)*) => { eprintln!($($t)*) };
}
pub(crate) use log;

/// One imported function: name, number of 32-bit argument slots it removes (stdcall; -1 for
/// cdecl), and the implementation, which returns eax.
pub type ImpFn = fn(&mut Cpu) -> u32;
pub type Import = (&'static str, i32, ImpFn);

/// The n-th 32-bit argument of the import being called.
pub fn arg(c: &Cpu, n: u32) -> u32 {
    mem().rd32(c.r[ESP] + 4 + 4 * n)
}

// ---- guest memory helpers ---------------------------------------------------------------------

/// A NUL-terminated guest string (bytes as Latin-1).
pub fn cstr(a: u32) -> String {
    let m = mem();
    (0..)
        .map(|k| m.rd8(a + k))
        .take_while(|&b| b != 0)
        .map(|b| b as char)
        .collect()
}

/// Copy a string into a guest buffer of `n` bytes, NUL-terminated and cut to fit; returns the
/// number of bytes copied without the NUL.
pub fn put_cstr(a: u32, s: &str, n: u32) -> u32 {
    if n == 0 {
        return 0;
    }
    let b: Vec<u8> = s
        .chars()
        .map(|c| if (c as u32) < 256 { c as u8 } else { b'?' })
        .collect();
    let k = b.len().min(n as usize - 1);
    let m = mem();
    m.slice(a, k).copy_from_slice(&b[..k]);
    m.wr8(a + k as u32, 0);
    k as u32
}

/// A new guest string (from the heap, never freed).
pub fn new_cstr(s: &str) -> u32 {
    let p = alloc(s.len() as u32 + 1);
    put_cstr(p, s, s.len() as u32 + 1);
    p
}

// ---- guest heap -------------------------------------------------------------------------------

/// Blocks from one arena, 16-byte aligned; free blocks are merged with their neighbours.
#[derive(Clone)]
struct Heap {
    top: u32,
    mapped: u32,
    used: BTreeMap<u32, u32>,
    free_at: BTreeMap<u32, u32>,
    free_size: BTreeMap<(u32, u32), ()>,
}

static HEAP: Mutex<Heap> = Mutex::new(Heap {
    top: ARENA_LO,
    mapped: ARENA_LO,
    used: BTreeMap::new(),
    free_at: BTreeMap::new(),
    free_size: BTreeMap::new(),
});

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Heap {
    fn take_free(&mut self, at: u32, size: u32) {
        self.free_at.remove(&at);
        self.free_size.remove(&(size, at));
    }
    fn put_free(&mut self, mut at: u32, mut size: u32) {
        if let Some((&a, &s)) = self.free_at.range(..at).next_back() {
            if a + s == at {
                self.take_free(a, s);
                at = a;
                size += s;
            }
        }
        if let Some(&s) = self.free_at.get(&(at + size)) {
            self.take_free(at + size, s);
            size += s;
        }
        if at + size == self.top {
            self.top = at;
        } else {
            self.free_at.insert(at, size);
            self.free_size.insert((size, at), ());
        }
    }
    fn alloc(&mut self, size: u32, align: u32) -> u32 {
        let size = (size.max(1) + 15) & !15;
        let align = align.max(16);
        if align == 16 {
            if let Some((&(s, a), _)) = self.free_size.range((size, 0)..).next() {
                self.take_free(a, s);
                if s - size >= 64 {
                    self.put_free(a + size, s - size);
                    self.used.insert(a, size);
                } else {
                    self.used.insert(a, s);
                }
                return a;
            }
        }
        let a = (self.top + align - 1) & !(align - 1);
        if a as u64 + size as u64 > ARENA_HI as u64 {
            return 0;
        }
        if a > self.top {
            let gap = a - self.top;
            let t = self.top;
            self.top = a;
            self.put_free_gap(t, gap);
        }
        self.top = a + size;
        if self.top > self.mapped {
            let hi = (self.top + 0xf_ffff) & !0xf_ffff;
            mem().map(self.mapped, hi);
            self.mapped = hi;
        }
        self.used.insert(a, size);
        a
    }
    fn put_free_gap(&mut self, at: u32, size: u32) {
        self.free_at.insert(at, size);
        self.free_size.insert((size, at), ());
    }
}

/// Held while guest memory is changed by host code without the turn, and by a picture between
/// logic frames from keeping the memory to putting it back.
static MEMORY: Mutex<()> = Mutex::new(());

thread_local! {
    /// This thread holds `MEMORY`.
    static MEMORY_MINE: Cell<bool> = const { Cell::new(false) };
}

/// `MEMORY`, held until dropped.
pub struct MemoryHeld(#[allow(dead_code)] MutexGuard<'static, ()>);

impl Drop for MemoryHeld {
    fn drop(&mut self) {
        MEMORY_MINE.set(false);
    }
}

/// Hold guest memory for this thread: from keeping it to putting it back (`tween::Statics`),
/// and around changes an import makes to it. An import runs without the turn, so another
/// thread's could change memory in the middle of a picture, and the putting back undid it:
/// Pandemonium's loading thread reads a level with one ReadFile while the map is drawn, and
/// the level came out broken. None: this thread holds it already. Nothing that waits for
/// another thread may run while it is held.
pub fn hold_memory() -> Option<MemoryHeld> {
    if MEMORY_MINE.get() {
        return None;
    }
    let g = lock(&MEMORY);
    MEMORY_MINE.set(true);
    Some(MemoryHeld(g))
}

/// Zeroed guest memory, 16-byte aligned; 0 when the arena is full.
pub fn alloc(size: u32) -> u32 {
    alloc_aligned(size, 16)
}

pub fn alloc_aligned(size: u32, align: u32) -> u32 {
    let _memory = hold_memory();
    let mut h = lock(&HEAP);
    keep_before_change(&h);
    let p = h.alloc(size, align);
    drop(h);
    if p != 0 {
        mem().slice(p, size as usize).fill(0);
    }
    p
}

/// The guest memory a savestate keeps besides the heap: the EXE's pages, the main thread's
/// TIB and stack.
static FIXED: OnceLock<Vec<(u32, u32)>> = OnceLock::new();

/// A copy of the guest's memory (`savestate.rs`): the fixed ranges, the heap's used part and
/// its bookkeeping.
pub struct MemoryCopy {
    heap: Heap,
    parts: Vec<(u32, Vec<u8>)>,
}

impl MemoryCopy {
    pub fn take() -> MemoryCopy {
        let h = lock(&HEAP);
        let m = mem();
        let mut ranges = FIXED.get().cloned().unwrap_or_default();
        ranges.push((ARENA_LO, h.top));
        let parts = ranges
            .into_iter()
            .map(|(lo, hi)| (lo, m.slice(lo, (hi - lo) as usize).to_vec()))
            .collect();
        MemoryCopy {
            heap: h.clone(),
            parts,
        }
    }

    /// Put the copy back (the arena stays mapped as far as it is now).
    pub fn restore(&self) {
        let mut h = lock(&HEAP);
        let m = mem();
        if self.heap.mapped > h.mapped {
            m.map(h.mapped, self.heap.mapped);
        }
        let mapped = h.mapped.max(self.heap.mapped);
        *h = self.heap.clone();
        h.mapped = mapped;
        for (lo, bytes) in &self.parts {
            m.slice(*lo, bytes.len()).copy_from_slice(bytes);
        }
    }

    /// A dword of the copy (0 outside it).
    pub fn rd32(&self, a: u32) -> u32 {
        self.parts
            .iter()
            .find(|(lo, b)| a >= *lo && (a - lo) as usize + 4 <= b.len())
            .map_or(0, |(lo, b)| {
                u32::from_le_bytes(b[(a - lo) as usize..][..4].try_into().unwrap())
            })
    }

    /// The heap's used blocks (address, size) in the copy.
    pub fn heap_blocks(&self) -> Vec<(u32, u32)> {
        self.heap.used.iter().map(|(&a, &s)| (a, s)).collect()
    }

    pub fn bytes(&self) -> usize {
        self.parts.iter().map(|p| p.1.len()).sum()
    }

    pub fn write(&self, w: &mut impl std::io::Write) -> std::io::Result<()> {
        let h = &self.heap;
        let pairs = |w: &mut dyn std::io::Write, m: &BTreeMap<u32, u32>| -> std::io::Result<()> {
            w.write_all(&(m.len() as u32).to_le_bytes())?;
            for (&a, &b) in m {
                w.write_all(&a.to_le_bytes())?;
                w.write_all(&b.to_le_bytes())?;
            }
            Ok(())
        };
        w.write_all(&h.top.to_le_bytes())?;
        w.write_all(&h.mapped.to_le_bytes())?;
        pairs(w, &h.used)?;
        pairs(w, &h.free_at)?;
        w.write_all(&(self.parts.len() as u32).to_le_bytes())?;
        for (lo, b) in &self.parts {
            w.write_all(&lo.to_le_bytes())?;
            w.write_all(&(b.len() as u32).to_le_bytes())?;
            w.write_all(b)?;
        }
        Ok(())
    }

    pub fn read(r: &mut impl std::io::Read) -> std::io::Result<MemoryCopy> {
        fn u(r: &mut impl std::io::Read) -> std::io::Result<u32> {
            let mut b = [0; 4];
            r.read_exact(&mut b)?;
            Ok(u32::from_le_bytes(b))
        }
        let (top, mapped) = (u(r)?, u(r)?);
        let mut used = BTreeMap::new();
        for _ in 0..u(r)? {
            used.insert(u(r)?, u(r)?);
        }
        let mut free_at = BTreeMap::new();
        for _ in 0..u(r)? {
            free_at.insert(u(r)?, u(r)?);
        }
        let free_size = free_at.iter().map(|(&a, &s)| ((s, a), ())).collect();
        let n = u(r)?;
        let mut parts = Vec::new();
        for _ in 0..n {
            let (lo, len) = (u(r)?, u(r)?);
            // the fixed ranges hold the game's DLLs too, above the arena (Smacker at 0x5f400000)
            if lo as u64 + len as u64 > 1 << 32 {
                return Err(std::io::Error::other("a part outside guest memory"));
            }
            let mut b = vec![0; len as usize];
            r.read_exact(&mut b)?;
            parts.push((lo, b));
        }
        Ok(MemoryCopy {
            heap: Heap {
                top,
                mapped,
                used,
                free_at,
                free_size,
            },
            parts,
        })
    }
}

/// The heap's arena as far as it is used (start, top): what a picture between logic frames
/// puts back besides the game's static data (`tween::Statics`).
pub fn heap_range() -> (u32, u32) {
    (ARENA_LO, lock(&HEAP).top)
}

/// The heap's bookkeeping as it was before its first change since `heap_keep(true)` (None:
/// unchanged), and whether it is being kept.
static HEAP_KEPT: Mutex<(bool, Option<Heap>)> = Mutex::new((false, None));

fn keep_before_change(h: &Heap) {
    let mut k = lock(&HEAP_KEPT);
    if k.0 && k.1.is_none() {
        k.1 = Some(h.clone());
    }
}

/// Keep the heap's bookkeeping (`on`), then put it back as it was (`!on`): a picture between
/// logic frames puts back the memory it changed (`tween::Statics` over `heap_range`), so a
/// block it took or gave back must be given back or taken again too. Copied only at the first
/// change. Returns whether there was one.
pub fn heap_keep(on: bool) -> bool {
    let mut k = lock(&HEAP_KEPT);
    if on {
        *k = (true, None);
        return false;
    }
    k.0 = false;
    let Some(old) = k.1.take() else {
        return false;
    };
    let mut h = lock(&HEAP);
    // (the arena stays mapped as far as it is now)
    let mapped = h.mapped.max(old.mapped);
    *h = old;
    h.mapped = mapped;
    true
}

/// For a savestate's fingerprint: the heap's blocks.
pub fn heap_blocks() -> Vec<(u32, u32)> {
    lock(&HEAP).used.iter().map(|(&a, &s)| (a, s)).collect()
}

/// Free a block from `alloc`; anything else is ignored (returns false).
pub fn free(p: u32) -> bool {
    let _memory = hold_memory();
    let mut h = lock(&HEAP);
    keep_before_change(&h);
    match h.used.remove(&p) {
        Some(s) => {
            h.put_free(p, s);
            true
        }
        None => false,
    }
}

/// The usable size of a block from `alloc` (0 if it is none).
pub fn block_size(p: u32) -> u32 {
    lock(&HEAP).used.get(&p).copied().unwrap_or(0)
}

/// Grow or shrink a block, keeping its contents; new bytes are zero.
pub fn realloc(p: u32, size: u32) -> u32 {
    if p == 0 {
        return alloc(size);
    }
    let old = block_size(p);
    if old == 0 {
        return 0;
    }
    if old >= size {
        return p;
    }
    let _memory = hold_memory();
    let q = alloc(size);
    if q != 0 {
        mem()
            .slice(q, old as usize)
            .copy_from_slice(&mem().slice(p, old as usize).to_vec());
        free(p);
    }
    q
}

// ---- thunks -------------------------------------------------------------------------------------

struct Thunk {
    name: String,
    nargs: i32,
    f: Option<ImpFn>,
    /// not implemented: returns 0, and its first call is logged
    stub: bool,
    /// never waits (Glide's drawing and state): the caller keeps the turn (`on_event`)
    quick: bool,
}

static THUNKS: Mutex<Vec<Thunk>> = Mutex::new(Vec::new());

fn thunk_add(name: String, nargs: i32, f: Option<ImpFn>) -> u32 {
    let mut t = lock(&THUNKS);
    assert!((t.len() as u32) < THUNK_N, "out of thunks");
    let quick = name
        .strip_prefix("glide2x!")
        .or_else(|| name.strip_prefix("sgl!"))
        .is_some_and(|n| !SLOW_GLIDE.contains(&n));
    t.push(Thunk {
        name,
        nargs,
        stub: false,
        quick,
        f,
    });
    THUNK_LO + 4 * (t.len() as u32 - 1)
}

/// Glide (and SGL) functions that may wait (the swap's pace, the window) or make the window: the turn is
/// given up during them.
const SLOW_GLIDE: &[&str] = &[
    "grBufferSwap",
    "sgltri_render",
    "sgl_create_screen_device",
    "sgl_delete_device",
    "grSstWinOpen",
    "grSstWinClose",
    "grGlideInit",
    "grGlideShutdown",
    "grSstQueryHardware",
    "grSstQueryBoards",
];

fn ret0(_: &mut Cpu) -> u32 {
    0
}

/// A guest address for a function without an implementation yet: it returns 0, and its first
/// call is logged by name.
pub fn thunk_not_implemented(name: &str, nargs: i32) -> u32 {
    let a = thunk_add(name.to_string(), nargs, Some(ret0));
    lock(&THUNKS).last_mut().unwrap().stub = true;
    a
}

/// A guest address that runs `f` when called.
pub fn thunk(name: &str, nargs: i32, f: ImpFn) -> u32 {
    thunk_add(name.to_string(), nargs, Some(f))
}

// ---- COM objects --------------------------------------------------------------------------------

static VTABLES: Mutex<Vec<(usize, u32)>> = Mutex::new(Vec::new());

/// A new COM object: a guest block whose first dword points at a guest vtable of thunks for
/// `methods` (one vtable per method table, shared by all objects). `extra` bytes follow the
/// vtable pointer for the caller's use.
pub fn com_new(methods: &'static [Import], extra: u32) -> u32 {
    let vt = {
        let key = methods.as_ptr() as usize;
        let found = lock(&VTABLES).iter().find(|e| e.0 == key).map(|e| e.1);
        match found {
            Some(v) => v,
            None => {
                let v = alloc(4 * methods.len() as u32);
                for (k, &(name, n, f)) in methods.iter().enumerate() {
                    mem().wr32(v + 4 * k as u32, thunk(name, n, f));
                }
                lock(&VTABLES).push((key, v));
                v
            }
        }
    };
    let obj = alloc(4 + extra);
    mem().wr32(obj, vt);
    obj
}

// ---- guest threads take turns ------------------------------------------------------------------

/// Only one thread runs guest code at a time: the game's threads race when they truly run in
/// parallel. Host code (imports) runs without the turn. Waiting threads get it by priority
/// (SetThreadPriority), then in the order they came; a thread that gave it up at a loop head
/// only because its slice ran out (`polite`) comes after all others.
struct Turn {
    state: Mutex<TurnState>,
    cv: Condvar,
}

struct TurnState {
    held: bool,
    next: u64,
    waiting: Vec<Waiter>,
}

#[derive(Clone, Copy)]
struct Waiter {
    prio: i32,
    polite: bool,
    ticket: u64,
}

impl TurnState {
    /// The ticket of the waiter that gets the turn next.
    fn first(&self) -> Option<u64> {
        self.waiting
            .iter()
            .max_by_key(|w| (!w.polite, w.prio, std::cmp::Reverse(w.ticket)))
            .map(|w| w.ticket)
    }

    /// The highest priority among the waiters, polite ones included (`BEST`).
    fn best(&self) -> i32 {
        self.waiting
            .iter()
            .map(|w| w.prio)
            .max()
            .unwrap_or(i32::MIN)
    }
}

static TURN: Turn = Turn {
    state: Mutex::new(TurnState {
        held: false,
        next: 0,
        waiting: Vec::new(),
    }),
    cv: Condvar::new(),
};

/// The highest priority of a thread waiting for the turn (i32::MIN: none), read at loop heads.
static BEST: AtomicI32 = AtomicI32::new(i32::MIN);

thread_local! {
    static HELD: Cell<bool> = const { Cell::new(false) };
    pub static LAST_ERROR: Cell<u32> = const { Cell::new(0) };
}

fn turn_take() {
    turn_take_as(false)
}

fn turn_take_as(polite: bool) {
    let ctl = my_thread();
    // SuspendThread: a thread stops before it runs guest code again
    ctl.wait_resumed();
    let mut t = lock(&TURN.state);
    let me = t.next;
    t.next += 1;
    t.waiting.push(Waiter {
        prio: ctl.prio.load(Ordering::Relaxed),
        polite,
        ticket: me,
    });
    BEST.store(t.best(), Ordering::SeqCst);
    while t.held || t.first() != Some(me) {
        // the running thread hands over at its next loop head; it stops looking while its
        // slice lasts (`turn_yield`), so the waiters ask again now and then
        rt::POLL.store(1, Ordering::SeqCst);
        t = TURN
            .cv
            .wait_timeout(t, SLICE / 2)
            .unwrap_or_else(|e| e.into_inner())
            .0;
    }
    t.waiting.retain(|w| w.ticket != me);
    t.held = true;
    BEST.store(t.best(), Ordering::SeqCst);
    rt::POLL.store(!t.waiting.is_empty() as u32, Ordering::Relaxed);
    HELD.set(true);
    TAKEN.set(tsc());
}

fn turn_give() {
    HELD.set(false);
    let mut t = lock(&TURN.state);
    t.held = false;
    rt::POLL.store(!t.waiting.is_empty() as u32, Ordering::Relaxed);
    drop(t);
    TURN.cv.notify_all();
}

// ---- guest threads: suspension and priority -----------------------------------------------------

/// What other threads may do to a guest thread: suspend it (SuspendThread / ResumeThread, or
/// CreateThread's CREATE_SUSPENDED) and set its priority. A suspended thread stops at its next
/// loop head, or before it runs guest code after an import: never inside host code, so it holds
/// none of our locks (on Windows it stops anywhere). Nuclear Strike suspends its game thread when its
/// window loses the focus.
pub struct GuestThread {
    suspend: Mutex<u32>,
    /// the same count, read at loop heads without the lock
    suspends: std::sync::atomic::AtomicU32,
    cv: Condvar,
    /// THREAD_PRIORITY_* (-15..15)
    pub prio: AtomicI32,
    /// TerminateThread: suspended for good (ResumeThread does nothing)
    killed: std::sync::atomic::AtomicBool,
}

impl GuestThread {
    fn wait_resumed(&self) {
        let mut n = lock(&self.suspend);
        while *n > 0 || self.killed() {
            if self.killed() {
                drop(n);
                window::close_here();
                kernel32::end_thread();
            }
            n = self.cv.wait(n).unwrap_or_else(|e| e.into_inner());
        }
    }

    fn suspended(&self) -> bool {
        self.suspends.load(Ordering::Relaxed) > 0
    }

    /// SuspendThread: the count before. The thread stops at its next loop head.
    pub fn suspend(&self) -> u32 {
        let mut n = lock(&self.suspend);
        let was = *n;
        *n += 1;
        self.suspends.store(*n, Ordering::Relaxed);
        rt::POLL.store(1, Ordering::Relaxed);
        was
    }

    /// TerminateThread: the thread ends where a suspension would stop it.
    pub fn terminate(&self) {
        if !self.killed.swap(true, Ordering::Relaxed) {
            self.suspend();
            // suspended before: it waits already
            self.cv.notify_all();
        }
    }

    /// Whether TerminateThread ended this thread.
    pub fn killed(&self) -> bool {
        self.killed.load(Ordering::Relaxed)
    }

    /// The calling thread, ended by TerminateThread: it stops here for good.
    pub fn stop_if_killed(&self) {
        if self.killed() {
            self.wait_resumed();
        }
    }

    /// The calling thread sleeps for `d`, or ends as soon as TerminateThread asks for it.
    pub fn sleep(&self, d: std::time::Duration) {
        let until = std::time::Instant::now() + d;
        let mut n = lock(&self.suspend);
        while !self.killed() {
            let left = until.saturating_duration_since(std::time::Instant::now());
            if left.is_zero() {
                return;
            }
            n = self
                .cv
                .wait_timeout(n, left)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
        drop(n);
        self.stop_if_killed();
    }

    /// ResumeThread: the count before; the thread goes on when it reaches 0.
    pub fn resume(&self) -> u32 {
        let mut n = lock(&self.suspend);
        let was = *n;
        if was > 0 && !self.killed() {
            *n -= 1;
            self.suspends.store(*n, Ordering::Relaxed);
            if *n == 0 {
                self.cv.notify_all();
            }
        }
        was
    }

    /// The calling thread: if it suspended itself, it waits here (it has not the turn).
    pub fn wait_if_self(self: &std::sync::Arc<Self>) {
        if std::sync::Arc::ptr_eq(self, &my_thread()) {
            self.wait_resumed();
        }
    }
}

static GUEST_THREADS: Mutex<BTreeMap<u32, std::sync::Arc<GuestThread>>> =
    Mutex::new(BTreeMap::new());

/// The guest thread with this id (kernel32's thread_id); made at its first use.
pub fn guest_thread(id: u32) -> std::sync::Arc<GuestThread> {
    lock(&GUEST_THREADS)
        .entry(id)
        .or_insert_with(|| {
            std::sync::Arc::new(GuestThread {
                suspend: Mutex::new(0),
                suspends: std::sync::atomic::AtomicU32::new(0),
                cv: Condvar::new(),
                prio: AtomicI32::new(0),
                killed: std::sync::atomic::AtomicBool::new(false),
            })
        })
        .clone()
}

/// The program ends: all guest threads but the calling one end as by TerminateThread.
pub fn end_other_threads() {
    let me = my_thread();
    for t in lock(&GUEST_THREADS).values() {
        if !std::sync::Arc::ptr_eq(t, &me) {
            t.terminate();
        }
    }
    kernel32::wake_waiting();
}

thread_local! {
    static MY_THREAD: std::sync::Arc<GuestThread> = guest_thread(kernel32::thread_id());
}

pub fn my_thread() -> std::sync::Arc<GuestThread> {
    MY_THREAD.with(|t| t.clone())
}

/// Run host code that waits (a sleep) from a hook, with the turn handed over meanwhile; not
/// while the turn is held (`hold_turn`: a picture between frames, whose buffer swap paces
/// here; Motorhead 1.0's sound timer ran inside it, its changes were put back with the
/// picture's and its lock stayed taken: no more sound).
pub fn without_turn<R>(f: impl FnOnce() -> R) -> R {
    let held = HELD.get() && !HOLD.get();
    if held {
        turn_give();
    }
    let r = f();
    if held {
        turn_take();
    }
    r
}

/// Whether another guest thread runs or waits for the turn (asked by a thread without it).
pub fn others_running() -> bool {
    let t = lock(&TURN.state);
    t.held || !t.waiting.is_empty()
}

/// How long a thread keeps the turn at loop heads while another waits. Handing it over at
/// every loop head made the game thread and a thread polling input every few ms trade it tens
/// of thousands of times a second, each time waking a thread (Nuclear Strike: 15% of the
/// game thread's time).
const SLICE: std::time::Duration = std::time::Duration::from_micros(500);

thread_local! {
    /// When this thread took the turn (`tsc`).
    static TAKEN: Cell<u64> = const { Cell::new(0) };
}

/// The processor's time stamp counter: loop heads ask for the time while another thread waits,
/// and Instant::now cost 8% of the game thread's time there.
fn tsc() -> u64 {
    #[cfg(target_arch = "x86_64")]
    return unsafe { std::arch::x86_64::_rdtsc() };
    #[cfg(not(target_arch = "x86_64"))]
    return std::time::Instant::now()
        .duration_since(*START.get_or_init(std::time::Instant::now))
        .as_nanos() as u64;
}

#[cfg(not(target_arch = "x86_64"))]
static START: OnceLock<std::time::Instant> = OnceLock::new();

/// SLICE in `tsc` ticks (measured once).
fn slice_ticks() -> u64 {
    static T: OnceLock<u64> = OnceLock::new();
    *T.get_or_init(|| {
        let (t0, c0) = (std::time::Instant::now(), tsc());
        std::thread::sleep(std::time::Duration::from_millis(20));
        let (dt, dc) = (t0.elapsed(), tsc() - c0);
        (dc as f64 * SLICE.as_secs_f64() / dt.as_secs_f64()) as u64
    })
}

thread_local! {
    /// This thread keeps the turn at loop heads (`hold_turn`).
    static HOLD: Cell<bool> = const { Cell::new(false) };
}

/// Keep the turn (true) until released (false), at loop heads and in imports: for guest code
/// whose changes are put back afterwards (a picture between logic frames, `tween`), so no
/// other thread's change is undone with them (Nuclear Strike lost sounds: its audio timer ran
/// meanwhile). Must not wrap code that waits for another guest thread.
pub fn hold_turn(on: bool) {
    HOLD.set(on);
}

/// At a loop head with another thread waiting: let it run first, at once if its priority is
/// higher (as Windows preempts), else after this thread's slice (a higher priority thread
/// spinning does not starve the others: Windows lifts starved threads after a few seconds).
/// A suspended thread stops here.
fn turn_yield() {
    if !HELD.get() {
        return;
    }
    if HOLD.get() {
        // a picture between frames keeps the turn: loop heads stop calling here (the waiters
        // ask again when their wait times out)
        rt::POLL.store(0, Ordering::SeqCst);
        return;
    }
    // (by reference: my_thread's Arc clone at every loop head cost too)
    let (suspended, prio) = MY_THREAD.with(|me| (me.suspended(), me.prio.load(Ordering::Relaxed)));
    if suspended {
        turn_give();
        turn_take();
        return;
    }
    let best = BEST.load(Ordering::Relaxed);
    if best == i32::MIN {
        // nobody waits (POLL was set for a suspension of another thread, or is stale)
        let t = lock(&TURN.state);
        rt::POLL.store(!t.waiting.is_empty() as u32, Ordering::Relaxed);
        return;
    }
    if best > prio {
        turn_give();
        turn_take();
    } else if tsc().wrapping_sub(TAKEN.get()) >= slice_ticks() {
        turn_give();
        turn_take_as(true);
    } else {
        // only lower or equal priorities wait: loop heads stop calling here until a waiter
        // asks again (its wait times out): each loop head called here while a lower thread
        // waited (Nuclear Strike: WinMain's, ~3% of the game thread). Looked at again after clearing: a higher priority
        // or a suspension that came meanwhile is not missed.
        rt::POLL.store(0, Ordering::SeqCst);
        if BEST.load(Ordering::SeqCst) > prio || MY_THREAD.with(|me| me.suspended()) {
            rt::POLL.store(1, Ordering::SeqCst);
        }
    }
}

/// Sleep with the turn given away: for a hook that waits (guest threads run one at a time, a
/// hook that slept with the turn would stop them all).
pub fn pause(d: std::time::Duration) {
    let held = HELD.get();
    if held {
        turn_give();
    }
    std::thread::sleep(d);
    if held {
        turn_take();
    }
}

pub fn set_last_error(e: u32) {
    LAST_ERROR.set(e);
}

// ---- calls between guest and host ---------------------------------------------------------------

/// Call guest code at `addr` with 32-bit arguments (cdecl or stdcall); returns eax.
pub fn guest_call(c: &mut Cpu, addr: u32, args: &[u32]) -> u32 {
    // the turn first: the arguments go onto the thread's stack, which for a new thread lies in
    // the heap, and a picture between logic frames puts that back (Pandemonium's loading thread
    // got 0 for its buffer)
    let took = !HELD.get();
    if took {
        turn_take();
    }
    let m = mem();
    let esp = c.r[ESP];
    for &a in args.iter().rev() {
        c.r[ESP] -= 4;
        m.wr32(c.r[ESP], a);
    }
    c.r[ESP] -= 4;
    m.wr32(c.r[ESP], RET_MAGIC);
    rt::run(c, addr);
    if took {
        turn_give();
    }
    c.r[ESP] = esp;
    c.r[EAX]
}

fn trace_api() -> bool {
    static T: OnceLock<bool> = OnceLock::new();
    *T.get_or_init(|| recomp::config::env("TRACE_API").is_some())
}

/// `--prof`: time spent in imports (and waiting for the turn after them), per import,
/// logged every 2 s with the share of the wall time.
fn prof() -> bool {
    static P: OnceLock<bool> = OnceLock::new();
    *P.get_or_init(|| recomp::config::env("PROF").is_some_and(|v| v != "0"))
}

fn prof_add(k: usize, call: std::time::Duration, wait: std::time::Duration) {
    use std::time::{Duration, Instant};
    static P: Mutex<Option<(Instant, BTreeMap<usize, (u32, Duration, Duration)>)>> =
        Mutex::new(None);
    let mut p = lock(&P);
    let (t0, per) = p.get_or_insert_with(|| (Instant::now(), BTreeMap::new()));
    let e = per.entry(k).or_default();
    e.0 += 1;
    e.1 += call;
    e.2 += wait;
    let wall = t0.elapsed();
    if wall.as_secs_f32() < 2.0 {
        return;
    }
    let mut v: Vec<_> = per.iter().collect();
    v.sort_by_key(|e| std::cmp::Reverse(e.1.1 + e.1.2));
    let names = lock(&THUNKS);
    let pct = |d: Duration| 100.0 * d.as_secs_f32() / wall.as_secs_f32();
    let (call, wait) = v.iter().fold((Duration::ZERO, Duration::ZERO), |a, e| {
        (a.0 + e.1.1, a.1 + e.1.2)
    });
    log!(
        "prof: imports {:.1}% (+{:.1}% waiting for the turn) of {:.1} s",
        pct(call),
        pct(wait),
        wall.as_secs_f32()
    );
    for (k, (n, call, wait)) in v.iter().take(8) {
        log!(
            "prof:   {:<28} {:>8} calls {:>5.1}% +{:.1}%",
            names[**k].name,
            n,
            pct(*call),
            pct(*wait)
        );
    }
    *p = None;
}

fn on_event(c: &mut Cpu, e: Event) {
    match e {
        Event::Foreign(a) if (THUNK_LO..THUNK_LO + 4 * THUNK_N).contains(&a) => {
            let k = ((a - THUNK_LO) / 4) as usize;
            // this thread's copy of the thunks it called: THUNKS' lock at each of ~400 000
            // calls a second was ~1.5% of a game thread (stubs and traced runs not kept)
            thread_local! {
                static KNOWN: std::cell::RefCell<Vec<Option<(ImpFn, i32, bool)>>> = const { std::cell::RefCell::new(Vec::new()) };
            }
            let known = KNOWN.with_borrow(|v| v.get(k).copied().flatten());
            let (f, nargs, quick) = if let Some(e) = known {
                e
            } else {
                let t = lock(&THUNKS);
                let Some(th) = t.get(k) else {
                    fatal(c, &format!("call to unused thunk {a:#x}"))
                };
                if trace_api() {
                    log!("api {} from {:#x}", th.name, mem().rd32(c.r[ESP]));
                }
                match th.f {
                    Some(f) => {
                        if th.stub {
                            static SEEN: Mutex<BTreeMap<String, ()>> = Mutex::new(BTreeMap::new());
                            if lock(&SEEN).insert(th.name.clone(), ()).is_none() {
                                log!("warn: {} is not implemented (returns 0)", th.name);
                            }
                        }
                        if !th.stub && !trace_api() {
                            KNOWN.with_borrow_mut(|v| {
                                if v.len() <= k {
                                    v.resize(k + 1, None);
                                }
                                v[k] = Some((f, th.nargs, th.quick));
                            });
                        }
                        (f, th.nargs, th.quick)
                    }
                    None => fatal(c, &format!("import {} is not implemented yet", th.name)),
                }
            };
            LAST_CALL.store(mem().rd32(c.r[ESP]), std::sync::atomic::Ordering::Relaxed);
            if WATCHING.load(Ordering::Relaxed) {
                lock(&THREAD_CALLS).insert(kernel32::thread_id(), mem().rd32(c.r[ESP]));
            }
            let t0 = prof().then(std::time::Instant::now);
            // hundreds of thousands of Glide calls a second: handing the turn over at each made
            // the game thread wait for the others again and again. Those that never wait keep
            // it (Glide draws on the window's thread here).
            // (once the thread has its GL context: getting it may wait for the window's thread)
            let keep = (quick && window::gl_ready_here()) || HOLD.get();
            if !keep {
                turn_give();
            }
            let r = f(c);
            let t1 = prof().then(std::time::Instant::now);
            if !keep {
                turn_take();
            }
            if let (Some(t0), Some(t1)) = (t0, t1) {
                prof_add(k, t1 - t0, t1.elapsed());
            }
            c.r[EAX] = r;
            c.r[ESP] += 4 + 4 * nargs.max(0) as u32;
        }
        Event::Foreign(a) => fatal(c, &format!("call to unknown address {a:#x}")),
        Event::Trap(a, 0) if crate::game::game().div_by_zero_goes_on() => {
            static SEEN: Mutex<BTreeMap<u32, ()>> = Mutex::new(BTreeMap::new());
            if lock(&SEEN).insert(a, ()).is_none() {
                log!("division by zero at {a:#x}: divided by 1");
            }
        }
        Event::Trap(a, 0) => fatal(c, &format!("division by zero at {a:#x}")),
        Event::Trap(a, _) => fatal(c, &format!("int3/hlt/ud2 at {a:#x}")),
        Event::Unimpl(a) => fatal(c, &format!("unsupported instruction at {a:#x}")),
    }
}

/// --watch: each guest thread's last import call (its return address).
static WATCHING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static THREAD_CALLS: Mutex<BTreeMap<u32, u32>> = Mutex::new(BTreeMap::new());

/// Return address of the last import call, for crash reports.
static LAST_CALL: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// Report an access violation in guest memory (a bad game pointer) before the process dies.
fn report_fault(kind: &str, a: usize, pc: usize) {
    let base = mem().base as usize;
    if a >= base && a - base < rt::GUEST_SPAN {
        // the recompiled function the host code belongs to: the nearest start below it
        let func = rt::DISPATCH.get().and_then(|d| {
            d.table
                .iter()
                .filter(|e| e.1 <= pc)
                .max_by_key(|e| e.1)
                .map(|e| e.0)
        });
        // the guest instruction itself, when the compiler kept the places (`--sample`)
        let insn =
            recomp::jit::guest_at(pc).map_or(String::new(), |g| format!(", instruction {g:#x}"));
        // a fault in our own code (a hook) is no recompiled function's, whatever lies below it
        #[cfg(windows)]
        let host = format!(
            ", host code {}",
            sample::module_of(pc, &mut std::collections::HashMap::new())
        );
        #[cfg(not(windows))]
        let host = format!(", host code {pc:#x}");
        log!(
            "fatal: guest memory {kind} at {:#x} in the function at {}{insn} (last import call returned to {:#x}{host})",
            a - base,
            func.map_or("?".into(), recomp::image::named),
            LAST_CALL.load(std::sync::atomic::Ordering::Relaxed)
        );
    } else {
        log!("fatal: host memory {kind} at {a:#x} (code {pc:#x})");
    }
}

#[cfg(windows)]
fn catch_faults() {
    use windows_sys::Win32::Foundation::{EXCEPTION_ACCESS_VIOLATION, NTSTATUS};
    use windows_sys::Win32::System::Diagnostics::Debug::{
        AddVectoredExceptionHandler, EXCEPTION_POINTERS,
    };
    unsafe extern "system" fn on_fault(info: *mut EXCEPTION_POINTERS) -> i32 {
        let rec = unsafe { &*(*info).ExceptionRecord };
        if rec.ExceptionCode == EXCEPTION_ACCESS_VIOLATION as NTSTATUS {
            let kind = ["read", "write", "execute"]
                .get(rec.ExceptionInformation[0])
                .unwrap_or(&"access");
            report_fault(
                kind,
                rec.ExceptionInformation[1],
                rec.ExceptionAddress as usize,
            );
        }
        0 // EXCEPTION_CONTINUE_SEARCH
    }
    recomp::image::symbols(); // read now, not while handling a fault
    unsafe { AddVectoredExceptionHandler(0, Some(on_fault)) };
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn catch_faults() {
    extern "C" fn on_fault(sig: i32, info: *mut libc::siginfo_t, ctx: *mut libc::c_void) {
        unsafe {
            let g = &(*(ctx as *const libc::ucontext_t)).uc_mcontext.gregs;
            // page fault error code: bit 1 a write, bit 4 an instruction fetch
            let err = g[libc::REG_ERR as usize];
            let kind = if err & 0x10 != 0 {
                "execute"
            } else if err & 2 != 0 {
                "write"
            } else {
                "read"
            };
            report_fault(
                kind,
                (*info).si_addr() as usize,
                g[libc::REG_RIP as usize] as usize,
            );
            // the default action at the next try: the process ends as it would have
            libc::signal(sig, libc::SIG_DFL);
        }
    }
    recomp::image::symbols(); // read now, not while handling a fault
    unsafe {
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = on_fault as *const () as usize;
        sa.sa_flags = libc::SA_SIGINFO;
        libc::sigaction(libc::SIGSEGV, &sa, std::ptr::null_mut());
        libc::sigaction(libc::SIGBUS, &sa, std::ptr::null_mut());
    }
}

#[cfg(not(any(windows, all(target_os = "linux", target_arch = "x86_64"))))]
fn catch_faults() {}

fn fatal(c: &Cpu, msg: &str) -> ! {
    let m = mem();
    let sp = c.r[ESP];
    let stack: Vec<String> = (0..8)
        .map(|k| format!("{:08x}", m.rd32(sp + 4 * k)))
        .collect();
    log!("fatal: {msg}");
    log!(
        "  eax {:08x} ecx {:08x} edx {:08x} ebx {:08x}",
        c.r[0],
        c.r[1],
        c.r[2],
        c.r[3]
    );
    log!(
        "  esp {:08x} ebp {:08x} esi {:08x} edi {:08x}",
        c.r[4],
        c.r[5],
        c.r[6],
        c.r[7]
    );
    log!("  stack: {}", stack.join(" "));
    std::process::exit(101)
}

// ---- threads ------------------------------------------------------------------------------------

/// A thread information block at `tib` for a stack [lo, hi).
fn init_tib(tib: u32, lo: u32, hi: u32) {
    let m = mem();
    m.wr32(tib, 0xffff_ffff); // end of the SEH chain
    m.wr32(tib + 4, hi);
    m.wr32(tib + 8, lo);
    m.wr32(tib + 0x18, tib);
}

/// A new thread's TIB and stack (TIB address, stack top). Taken by the thread that creates it,
/// in its order: taken by the new thread when it first ran, their place in the heap depended on
/// timing, and so did every block after them (Future Cop's savestate heap check failed at
/// random).
pub fn thread_stack() -> (u32, u32) {
    let _memory = hold_memory();
    let tib = alloc(0x1000);
    let lo = alloc_aligned(1 << 20, 0x1000);
    let hi = lo + (1 << 20);
    init_tib(tib, lo, hi);
    (tib, hi)
}

/// Guest state for a new thread: its own TIB and a 1 MB stack from `thread_stack`.
pub fn thread_cpu((tib, hi): (u32, u32)) -> Cpu {
    let mut c = Cpu::new(mem());
    c.fs_base = tib;
    c.fcw = 0x27f;
    c.r[ESP] = hi - 64;
    c
}

// ---- files --------------------------------------------------------------------------------------

static GAME_DIR: OnceLock<PathBuf> = OnceLock::new();

/// The folder with the game's EXE.
pub fn game_dir() -> &'static Path {
    GAME_DIR.get().expect("game folder not set")
}

/// Outside the game (the launcher, which edits its settings): the game folder, once. False
/// when another one was set before.
pub fn set_game_dir(dir: PathBuf) -> bool {
    GAME_DIR.set(dir).is_ok()
}

/// The game folder is known (not in the start window's own process, nor before the game runs).
pub fn has_game_dir() -> bool {
    GAME_DIR.get().is_some()
}

/// One path below `root`, matching each part case-insensitively against what exists.
fn host_path_in(root: &Path, parts: &[&str]) -> PathBuf {
    let mut p = root.to_path_buf();
    for (k, part) in parts.iter().enumerate() {
        // the CD keeps the game in a folder ("D:\FCopLAPD\Missions\..."): the game folder
        if k == 0
            && crate::game::id()
                .cd_folder
                .is_some_and(|f| part.eq_ignore_ascii_case(f))
        {
            continue;
        }
        let found = std::fs::read_dir(&p).ok().and_then(|d| {
            d.flatten()
                .map(|e| e.file_name())
                .find(|n| n.to_string_lossy().eq_ignore_ascii_case(part))
        });
        match found {
            Some(n) => p.push(n),
            None => p.push(part),
        }
    }
    p
}

/// A guest path ("D:\FCopLAPD\Missions\x.mis", "missions\x.mis") as a host path inside the game
/// folder. Files the installer would have copied from the CD (the Video folder) may only exist
/// in the CD's top folder, the game folder's parent: that is tried second.
pub fn host_path(guest: &str) -> PathBuf {
    // the installed game's folder (GetModuleFileNameA, an .ini file's "Directory=") is the
    // game folder
    let dir = crate::game::id().install_dir.trim_end_matches('\\');
    let guest = match guest.get(..dir.len()) {
        Some(head)
            if head.eq_ignore_ascii_case(dir)
                && matches!(guest.as_bytes().get(dir.len()), None | Some(b'\\' | b'/')) =>
        {
            &guest[dir.len()..]
        }
        _ => guest,
    };
    let g = if guest.len() >= 2 && guest.as_bytes()[1] == b':' {
        &guest[2..]
    } else {
        guest
    };
    let parts: Vec<&str> = g
        .split(['\\', '/'])
        .filter(|s| !s.is_empty() && *s != ".")
        .collect();
    let p = host_path_in(game_dir(), &parts);
    if p.exists() {
        return p;
    }
    match game_dir().parent() {
        Some(up) => {
            let q = host_path_in(up, &parts);
            if q.exists() { q } else { p }
        }
        None => p,
    }
}

// ---- process start -------------------------------------------------------------------------------

/// The names of system DLL exports some games import by ordinal.
fn ordinal_name(dll: &str, name: &str) -> Option<&'static str> {
    let n: u32 = name.strip_prefix('#')?.parse().ok()?;
    Some(match (dll.to_ascii_uppercase().as_str(), n) {
        ("DSOUND.DLL", 1) => "DirectSoundCreate",
        ("DSOUND.DLL", 2) => "DirectSoundEnumerateA",
        ("DPLAYX.DLL", 1) => "DirectPlayCreate",
        ("DPLAYX.DLL", 2) => "DirectPlayEnumerateA",
        ("DPLAYX.DLL", 4) => "DirectPlayLobbyCreateA",
        ("WS2_32.DLL" | "WSOCK32.DLL", 2) => "bind",
        ("WS2_32.DLL" | "WSOCK32.DLL", 3) => "closesocket",
        ("WS2_32.DLL" | "WSOCK32.DLL", 8) => "htonl",
        ("WS2_32.DLL" | "WSOCK32.DLL", 9) => "htons",
        ("WS2_32.DLL" | "WSOCK32.DLL", 10) => "ioctlsocket",
        ("WS2_32.DLL" | "WSOCK32.DLL", 11) => "inet_addr",
        ("WS2_32.DLL" | "WSOCK32.DLL", 12) => "inet_ntoa",
        ("WS2_32.DLL" | "WSOCK32.DLL", 14) => "ntohl",
        ("WS2_32.DLL" | "WSOCK32.DLL", 15) => "ntohs",
        ("WS2_32.DLL" | "WSOCK32.DLL", 16) => "recv",
        ("WS2_32.DLL" | "WSOCK32.DLL", 17) => "recvfrom",
        ("WS2_32.DLL" | "WSOCK32.DLL", 19) => "send",
        ("WS2_32.DLL" | "WSOCK32.DLL", 20) => "sendto",
        ("WS2_32.DLL" | "WSOCK32.DLL", 23) => "socket",
        ("WS2_32.DLL" | "WSOCK32.DLL", 52) => "gethostbyname",
        ("WS2_32.DLL" | "WSOCK32.DLL", 57) => "gethostname",
        ("WS2_32.DLL" | "WSOCK32.DLL", 111) => "WSAGetLastError",
        ("WS2_32.DLL" | "WSOCK32.DLL", 115) => "WSAStartup",
        ("WS2_32.DLL" | "WSOCK32.DLL", 116) => "WSACleanup",
        _ => return None,
    })
}

pub(crate) fn find_import(dll: &str, name: &str) -> Option<&'static Import> {
    let name = ordinal_name(dll, name).unwrap_or(name);
    if let Some(i) = crate::game::game().import(dll, name) {
        return Some(i);
    }
    let tables: &[&[Import]] = match dll.to_ascii_uppercase().as_str() {
        "KERNEL32.DLL" => &[kernel32::IMPORTS],
        "USER32.DLL" => &[dialog::IMPORTS, user32::IMPORTS, menu::IMPORTS],
        "GDI32.DLL" => &[gdi32::IMPORTS],
        "ADVAPI32.DLL" => &[advapi32::IMPORTS],
        "DDRAW.DLL" => &[ddraw::IMPORTS],
        "DSOUND.DLL" => &[dsound::IMPORTS],
        "WINMM.DLL" => &[
            dsound::IMPORTS,
            misc::IMPORTS,
            mmio::IMPORTS,
            waveout::IMPORTS,
            dinput::JOY_IMPORTS,
        ],
        "OLE32.DLL" => &[dshow::IMPORTS, misc::IMPORTS],
        "DINPUT.DLL" => &[dinput::IMPORTS],
        "MSS32.DLL" => &[miles::IMPORTS],
        "AVIFIL32.DLL" | "MSVFW32.DLL" => &[avi::IMPORTS, misc::IMPORTS],
        "COMDLG32.DLL" => &[dialog::file::IMPORTS],
        "COMCTL32.DLL" => &[comctl::IMPORTS, misc::IMPORTS],
        _ => &[misc::IMPORTS],
    };
    tables.iter().flat_map(|t| t.iter()).find(|i| i.0 == name)
}

/// Copy a PE image into guest memory at its base (headers and sections); its pages go to
/// `ranges` (what a savestate keeps).
fn map_image(img: &Image, ranges: &mut Vec<(u32, u32)>) {
    let m = mem();
    m.map(img.base, img.base + 0x1000);
    let hdr = &img.data[..0x1000.min(img.data.len())];
    m.slice(img.base, hdr.len()).copy_from_slice(hdr);
    ranges.push((img.base, img.base + 0x1000));
    for sec in &img.sections {
        let size = sec.vsize.max(sec.rsize);
        m.map(sec.va, sec.va + size);
        ranges.push((sec.va & !0xfff, (sec.va + size + 0xfff) & !0xfff));
        let bytes = img.read(sec.va, size as usize).unwrap();
        m.slice(sec.va, bytes.len()).copy_from_slice(&bytes);
    }
}

/// Fill an image's import slots: game DLLs' imports with their exports, the others with
/// thunks to our functions. The ones we do not have go to `missing`.
fn bind_imports(img: &Image, missing: &mut Vec<String>) {
    let m = mem();
    for i in img.imports() {
        let full = format!("{}!{}", i.dll, i.name);
        if i.dll.eq_ignore_ascii_case("glide2x.dll") {
            // imported by its decorated names (_grBufferSwap@4)
            m.wr32(i.iat, glide::proc_address(&i.name));
            continue;
        }
        let a = match module::module(&i.dll) {
            Some(dll) => match dll.export(&i.name) {
                0 => {
                    missing.push(full.clone());
                    thunk_add(full, 0, None)
                }
                a => a,
            },
            None => match find_import(&i.dll, &i.name) {
                Some(&(name, n, f)) => thunk(name, n, f),
                None => {
                    missing.push(full.clone());
                    thunk_add(full, 0, None)
                }
            },
        };
        m.wr32(i.iat, a);
    }
}

/// Load the EXE and the game's DLLs (`dlls`, as `module::load` gave them) into a new guest
/// address space, bind their imports, run the DLLs' DllMain and then the EXE on this thread
/// (which needs a large stack: guest calls nest on it). Returns the exit code.
pub fn run_game(img: &Image, dlls: &[Image], game_dir: PathBuf) -> u32 {
    sysinfo::start(&game_dir);
    let _ = GAME_DIR.set(game_dir);
    reserve_memory();
    let m = mem();
    let mut ranges = vec![(TIB, TIB + 0x1000), (STACK_LO, STACK_HI)];
    map_image(img, &mut ranges);
    for d in dlls {
        map_image(d, &mut ranges);
    }
    let _ = FIXED.set(ranges);
    glide::init();
    crate::game::game().on_start();
    m.map(TIB, TIB + 0x1000);
    m.map(STACK_LO, STACK_HI);
    m.map(THUNK_LO, THUNK_LO + 4 * THUNK_N);
    m.map(RET_MAGIC, RET_MAGIC + 0x1000);
    init_tib(TIB, STACK_LO, STACK_HI);

    let mut missing = Vec::new();
    for d in dlls {
        bind_imports(d, &mut missing);
    }
    bind_imports(img, &mut missing);
    missing.sort();
    missing.dedup();
    if !missing.is_empty() {
        log!(
            "{} imports not implemented yet: {}",
            missing.len(),
            missing.join(" ")
        );
    }

    rt::set_handler(on_event);
    slice_ticks(); // measured now, not at a loop head
    rt::set_yield(turn_yield);
    catch_faults();
    if recomp::config::env("WATCH").is_some() {
        // where the game is, every 2 s (for hangs): the last import call, and per thread its
        // last one and what it waits for
        WATCHING.store(true, Ordering::Relaxed);
        std::thread::spawn(|| {
            loop {
                std::thread::sleep(std::time::Duration::from_secs(2));
                let (held, waiting) = {
                    let t = lock(&TURN.state);
                    (t.held, t.waiting.len())
                };
                log!(
                    "watch: last import call returned to {:#x}, turn held {held}, {waiting} waiting, poll {}",
                    LAST_CALL.load(Ordering::Relaxed),
                    rt::POLL.load(Ordering::Relaxed)
                );
                for (id, ret) in lock(&THREAD_CALLS).iter() {
                    log!("watch:   thread {id:#x}: last import call returns to {ret:#x}");
                    if let Some(w) = kernel32::waits_of(*id) {
                        log!("watch:     waits for {w}");
                    }
                }
            }
        });
    }
    if let Some(path) = rt::count_file() {
        // calls per function, every second: "second address calls [name]" lines
        std::thread::spawn(move || {
            use std::io::Write;
            let mut out = std::io::BufWriter::new(std::fs::File::create(path).expect("COUNT file"));
            let mut before = BTreeMap::new();
            for sec in 1.. {
                std::thread::sleep(std::time::Duration::from_secs(1));
                for (a, total) in rt::counts() {
                    let n = total - before.insert(a, total).unwrap_or(0);
                    if n != 0 {
                        let name = recomp::image::symbols().get(&a).map_or("", |n| n.as_str());
                        let _ = writeln!(out, "{sec} {a:x} {n} {name}");
                    }
                }
                let _ = out.flush();
            }
        });
    }
    let mut c = Cpu::new(m);
    c.fs_base = TIB;
    c.r[ESP] = STACK_HI - 64;
    turn_take();
    module::attach_imports(&mut c, img);
    c.r[ESP] -= 4;
    m.wr32(c.r[ESP], RET_MAGIC);
    rt::run(&mut c, img.entry);
    turn_give();
    c.r[EAX]
}

/// C `printf` formatting with 32-bit arguments (`arg(k)` is the k-th one): flags, width,
/// precision, h/l, and d i u x X o c s p (what wsprintf knows).
pub fn printf(fmt: &str, mut arg: impl FnMut(u32) -> u32) -> String {
    let f: Vec<char> = fmt.chars().collect();
    let mut out = String::new();
    let mut next = 0;
    let mut take = move || {
        let v = arg(next);
        next += 1;
        v
    };
    let mut i = 0;
    while i < f.len() {
        if f[i] != '%' {
            out.push(f[i]);
            i += 1;
            continue;
        }
        i += 1;
        let (mut left, mut zero, mut plus, mut space, mut alt) =
            (false, false, false, false, false);
        while i < f.len() && "-0+ #".contains(f[i]) {
            match f[i] {
                '-' => left = true,
                '0' => zero = true,
                '+' => plus = true,
                ' ' => space = true,
                _ => alt = true,
            }
            i += 1;
        }
        let num = |i: &mut usize, take: &mut dyn FnMut() -> u32| -> Option<usize> {
            if *i < f.len() && f[*i] == '*' {
                *i += 1;
                return Some(take() as usize);
            }
            let s = *i;
            while *i < f.len() && f[*i].is_ascii_digit() {
                *i += 1;
            }
            (s != *i).then(|| f[s..*i].iter().collect::<String>().parse().unwrap_or(0))
        };
        let width = num(&mut i, &mut take).unwrap_or(0);
        let prec = if i < f.len() && f[i] == '.' {
            i += 1;
            Some(num(&mut i, &mut take).unwrap_or(0))
        } else {
            None
        };
        while i < f.len() && "hlL".contains(f[i]) {
            i += 1;
        }
        let Some(&conv) = f.get(i) else { break };
        i += 1;
        let mut sign = String::new();
        let mut body = match conv {
            'd' | 'i' => {
                let v = take() as i32;
                if v < 0 {
                    sign.push('-');
                } else if plus {
                    sign.push('+');
                } else if space {
                    sign.push(' ');
                }
                v.unsigned_abs().to_string()
            }
            'u' => take().to_string(),
            'x' => format!("{}{:x}", if alt { "0x" } else { "" }, take()),
            'X' => format!("{}{:X}", if alt { "0X" } else { "" }, take()),
            'o' => format!("{:o}", take()),
            'p' => format!("{:08X}", take()),
            'c' => (take() as u8 as char).to_string(),
            's' => {
                let p = take();
                let s = if p == 0 {
                    "(null)".to_string()
                } else {
                    cstr(p)
                };
                match prec {
                    Some(n) => s.chars().take(n).collect(),
                    None => s,
                }
            }
            other => other.to_string(),
        };
        if let (Some(p), true) = (prec, "diuxXo".contains(conv)) {
            while body.len() < p {
                body.insert(0, '0');
            }
        }
        let len = sign.len() + body.len();
        let pad = width.saturating_sub(len);
        if left {
            out += &sign;
            out += &body;
            out.extend(std::iter::repeat_n(' ', pad));
        } else if zero && prec.is_none() && !"sc%".contains(conv) {
            out += &sign;
            out.extend(std::iter::repeat_n('0', pad));
            out += &body;
        } else {
            out.extend(std::iter::repeat_n(' ', pad));
            out += &sign;
            out += &body;
        }
    }
    out
}

/// A resource of the loaded EXE (first language): guest address and size of its data.
pub fn resource(ty: ResId, id: ResId) -> Option<(u32, u32)> {
    resource_in(IMAGE_BASE, ty, id)
}

/// A resource of the module at `base` (the EXE or a game DLL; 0 is the EXE).
pub fn resource_in(base: u32, ty: ResId, id: ResId) -> Option<(u32, u32)> {
    let base = if base == 0 { IMAGE_BASE } else { base };
    if base != IMAGE_BASE && module::module_at(base).is_none() {
        return None;
    }
    let m = mem();
    recomp::image::find_resource(&|a| m.rd8(a), base, ty, id)
}

/// String `id` of a module's string table (RT_STRING blocks of 16 counted UTF-16 strings).
pub fn load_string(base: u32, id: u32) -> Option<String> {
    let (mut at, _) = resource_in(base, ResId::Id(6), ResId::Id(id / 16 + 1))?;
    let m = mem();
    for _ in 0..id % 16 {
        at += 2 + 2 * m.rd16(at) as u32;
    }
    let n = m.rd16(at) as u32;
    if n == 0 {
        return None;
    }
    let units: Vec<u16> = (0..n).map(|k| m.rd16(at + 2 + 2 * k)).collect();
    Some(String::from_utf16_lossy(&units))
}

#[cfg(test)]
mod memory_tests {
    use super::*;

    /// Another thread's change waits until the picture has put the memory back; the holder's
    /// own changes go on.
    #[test]
    fn held_memory_keeps_others_out() {
        let held = hold_memory();
        assert!(held.is_some());
        assert!(hold_memory().is_none(), "held by this thread already");
        let (tx, rx) = std::sync::mpsc::channel();
        let other = std::thread::spawn(move || {
            let _memory = hold_memory();
            tx.send(()).unwrap();
        });
        let wait = std::time::Duration::from_millis(50);
        assert!(rx.recv_timeout(wait).is_err(), "the other thread got in");
        drop(held);
        rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
        other.join().unwrap();
        assert!(hold_memory().is_some());
    }
}

#[cfg(all(test, windows))]
mod end_tests {
    use std::os::windows::io::AsRawHandle;
    use std::time::Duration;
    use windows_sys::Win32::Foundation::WAIT_OBJECT_0;
    use windows_sys::Win32::System::Threading::WaitForSingleObject;

    /// TerminateThread ends a thread in a long Sleep at once, also one suspended before (POD's
    /// game thread at the end: its OpenGL context stayed open, issue #14).
    #[test]
    fn terminate_ends_a_sleeping_thread() {
        for suspended in [false, true] {
            let (tx, rx) = std::sync::mpsc::channel();
            let t = std::thread::spawn(move || {
                let me = super::my_thread();
                tx.send(me.clone()).unwrap();
                me.sleep(Duration::from_secs(if suspended { 0 } else { 30 }));
                std::thread::sleep(Duration::from_millis(100));
                me.wait_resumed();
            });
            let guest = rx.recv().unwrap();
            if suspended {
                guest.suspend();
            }
            std::thread::sleep(Duration::from_millis(200));
            guest.terminate();
            let r = unsafe { WaitForSingleObject(t.as_raw_handle() as _, 5000) };
            assert_eq!(r, WAIT_OBJECT_0, "still there (suspended: {suspended})");
        }
    }
}
