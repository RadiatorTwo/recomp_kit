//! USER32: window classes and windows, the message queue, timers, keyboard and mouse state.
//! The game's window procedures are guest code; input comes from `window`.

use super::dialog;
use super::window::{self, Input};
use super::{Import, arg, cstr, guest_call, log, mem, put_cstr};
use recomp::rt::Cpu;
use std::collections::{BTreeMap, VecDeque};
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

/// The desktop the game sees. Windowed, DirectDraw's primary surface is this whole desktop and
/// only the main window's part of it is shown.
pub const DESKTOP_W: u32 = 1600;
pub const DESKTOP_H: u32 = 1200;

pub const WM_CREATE: u32 = 0x01;
pub const WM_DESTROY: u32 = 0x02;
pub const WM_NCDESTROY: u32 = 0x82;
pub const WM_SIZE: u32 = 0x05;
pub const WM_ACTIVATE: u32 = 0x06;
pub const WM_SETFOCUS: u32 = 0x07;
pub const WM_KILLFOCUS: u32 = 0x08;
pub const WM_PAINT: u32 = 0x0f;
pub const WM_CLOSE: u32 = 0x10;
pub const WM_QUIT: u32 = 0x12;
pub const WM_ACTIVATEAPP: u32 = 0x1c;
pub const WM_KEYDOWN: u32 = 0x100;
pub const WM_KEYUP: u32 = 0x101;
pub const WM_CHAR: u32 = 0x102;
pub const WM_SYSKEYDOWN: u32 = 0x104;
pub const WM_SYSKEYUP: u32 = 0x105;
pub const WM_TIMER: u32 = 0x113;
pub const WM_MOUSEMOVE: u32 = 0x200;
pub const WM_MOUSEWHEEL: u32 = 0x20a;

#[derive(Clone, Copy, Debug)]
pub struct Msg {
    pub hwnd: u32,
    pub msg: u32,
    pub wp: u32,
    pub lp: u32,
}

struct Win {
    proc_: u32,
    style: u32,
    exstyle: u32,
    rect: [i32; 4],
    title: String,
    user: u32,
    id: u32,
    shown: bool,
    /// needs painting (Windows' update region, whole or nothing): WM_PAINT comes when the
    /// queue is empty, until ValidateRect or BeginPaint
    dirty: bool,
    class: String,
    parent: u32,
    /// the window's extra bytes (GetWindowLongA with an index from 0), by index
    extra: BTreeMap<i32, u32>,
    /// SetPropA's values, by name (an atom as `#n`)
    props: BTreeMap<String, u32>,
}

struct Timer {
    hwnd: u32,
    id: u32,
    ms: u32,
    proc_: u32,
    due: u32,
}

struct State {
    /// registered classes by name (lower case): their WNDCLASSA
    classes: BTreeMap<String, [u32; 10]>,
    wins: BTreeMap<u32, Win>,
    next: u32,
    main: u32,
    focus: u32,
    queue: VecDeque<Msg>,
    timers: Vec<Timer>,
    /// GetAsyncKeyState: bit 7 down, bit 0 pressed since the last query
    keys: [u8; 256],
    mouse: (i32, i32),
    /// hooks: id, kind, procedure
    hooks: Vec<(u32, u32, u32)>,
}

static STATE: Mutex<State> = Mutex::new(State {
    classes: BTreeMap::new(),
    wins: BTreeMap::new(),
    next: 0x10000,
    main: 0,
    focus: 0,
    queue: VecDeque::new(),
    timers: Vec::new(),
    keys: [0; 256],
    mouse: (0, 0),
    hooks: Vec::new(),
});

fn st() -> MutexGuard<'static, State> {
    STATE.lock().unwrap_or_else(|e| e.into_inner())
}

/// The game's main window (the first top-level one).
pub fn main_window() -> u32 {
    st().main
}

/// What a window's panel is drawn from (`comctl`).
pub struct Info {
    pub rect: [i32; 4],
    pub shown: bool,
    pub title: String,
}

pub fn info(hwnd: u32) -> Option<Info> {
    st().wins.get(&hwnd).map(|w| Info {
        rect: w.rect,
        shown: w.shown,
        title: w.title.clone(),
    })
}

/// A window without a procedure of the game's, shown: a control of ours (`comctl`'s toolbar).
pub fn create_control(class: &str, parent: u32, id: u32, style: u32, rect: [i32; 4]) -> u32 {
    let mut s = st();
    s.next += 4;
    let hwnd = s.next;
    s.wins.insert(
        hwnd,
        Win {
            proc_: 0,
            style,
            exstyle: 0,
            rect,
            title: String::new(),
            user: 0,
            id,
            shown: true,
            dirty: false,
            class: class.to_string(),
            parent,
            extra: BTreeMap::new(),
            props: BTreeMap::new(),
        },
    );
    hwnd
}

/// The main window's client rectangle on the desktop.
pub fn main_rect() -> [i32; 4] {
    let s = st();
    s.wins.get(&s.main).map_or([0, 0, 640, 480], |w| w.rect)
}

pub fn key_down(vk: u8) -> bool {
    st().keys[vk as usize] & 0x80 != 0
}

fn trace_msg() -> bool {
    static T: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *T.get_or_init(|| recomp::config::env("TRACE_MSG").is_some())
}

/// Call a window's procedure.
pub fn send(c: &mut Cpu, hwnd: u32, msg: u32, wp: u32, lp: u32) -> u32 {
    if dialog::owns(hwnd) {
        return dialog::send(c, hwnd, msg, wp, lp);
    }
    if let Some(r) = super::comctl::message(c, hwnd, msg, wp, lp) {
        return r;
    }
    let proc_ = st().wins.get(&hwnd).map(|w| w.proc_);
    if trace_msg() {
        log!("msg {hwnd:#x} {msg:#x} {wp:#x} {lp:#x}");
    }
    match proc_ {
        Some(p) if p != 0 => guest_call(c, p, &[hwnd, msg, wp, lp]),
        _ => def_window_proc_for(c, hwnd, msg, wp, lp),
    }
}

pub fn post(hwnd: u32, msg: u32, wp: u32, lp: u32) {
    st().queue.push_back(Msg { hwnd, msg, wp, lp });
}

/// Messages posted to a thread (PostThreadMessageA, waveOut's CALLBACK_THREAD): only that
/// thread takes them.
static THREAD_MSGS: Mutex<Vec<(u32, Msg)>> = Mutex::new(Vec::new());

/// The thread that made the first window: only it takes the windows' messages (POD's sound
/// thread waits in GetMessageA for waveOut's messages and must not take the game's input).
static WINDOW_THREAD: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

pub fn post_to_thread(tid: u32, msg: u32, wp: u32, lp: u32) {
    let m = Msg {
        hwnd: 0,
        msg,
        wp,
        lp,
    };
    THREAD_MSGS.lock().unwrap().push((tid, m));
    THREAD_POSTED.notify_all();
}

/// Signalled when a message is posted to a thread.
static THREAD_POSTED: std::sync::Condvar = std::sync::Condvar::new();

/// GetMessageA off the window thread: wait until a message is posted to this thread, at most
/// `wait`. (The window system is pumped only on its own thread; without the wait POD's sound
/// thread spun, taking the mixer's lock from the audio callback all the time, and waited for
/// the CD's lock while a track was read.)
fn wait_thread_msg(wait: Duration) {
    let me = super::kernel32::thread_id();
    let t = THREAD_MSGS.lock().unwrap();
    if !t.iter().any(|(tid, _)| *tid == me) {
        drop(THREAD_POSTED.wait_timeout(t, wait).unwrap());
    }
}

/// When input was last fetched (ms since start).
static LAST_POLL: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// Fetch the window system's input for a DirectInput read, if the game's message loop has not
/// done so in the last 20 ms (a game may wait for a key without reading messages: Recoil's
/// briefing). Fetching it at every read would hand a new key event to whichever read came
/// first: Recoil reads its keyboard in two places in turn, and only one of them (0x46fa90,
/// right after its PeekMessage) skips a video; it then missed about every second key press.
/// At a logic frame's start (`input_clock::logic_frame`): the input due reaches the game.
pub fn poll_now() {
    poll(Duration::ZERO);
}

pub fn poll_input() {
    let now = super::kernel32::ms_since_start();
    if now.wrapping_sub(LAST_POLL.load(std::sync::atomic::Ordering::Relaxed)) >= 20 {
        poll(Duration::ZERO);
    }
}

/// Turn window-system input into messages and key state; due timers post WM_TIMER.
fn poll(wait: Duration) {
    LAST_POLL.store(
        super::kernel32::ms_since_start(),
        std::sync::atomic::Ordering::Relaxed,
    );
    super::ddraw::show_pending();
    super::comctl::refresh();
    window::pump(wait);
    super::cdaudio::poll();
    let mut guard = st();
    let s = &mut *guard;
    let hwnd = s.main;
    // a key repeat folded into a pending WM_KEYDOWN: its character is not queued again
    let mut folded = false;
    // in a logic loop the input waits for the next frame's start (`input_clock`)
    while let Some(i) = (!super::input_clock::gated())
        .then(window::next_input)
        .flatten()
    {
        let m = |msg, wp, lp| Msg { hwnd, msg, wp, lp };
        match i {
            Input::Key {
                vk,
                scan,
                down,
                repeat,
            } => {
                if !repeat {
                    super::dinput::key(super::dinput::dik(vk, scan), down);
                }
                let k = &mut s.keys[vk as usize];
                if down {
                    *k = if *k & 0x80 == 0 { 0x81 } else { *k | 0x80 };
                } else {
                    *k &= !0x80;
                }
                let lp = 1
                    | (scan as u32) << 16
                    | if repeat { 1 << 30 } else { 0 }
                    | if down { 0 } else { 3 << 30 };
                let sys = vk == 0x12 || key_alt(&s.keys) && vk != 0x12;
                let msg = match (down, sys) {
                    (true, false) => WM_KEYDOWN,
                    (false, false) => WM_KEYUP,
                    (true, true) => WM_SYSKEYDOWN,
                    (false, true) => WM_SYSKEYUP,
                };
                folded = repeat && fold_repeat(&mut s.queue, msg, vk as u32);
                if !folded {
                    s.queue.push_back(m(msg, vk as u32, lp));
                }
            }
            Input::Char(ch) => {
                if !std::mem::take(&mut folded) {
                    s.queue.push_back(m(WM_CHAR, ch as u32, 1));
                }
            }
            Input::Move(x, y) => {
                s.mouse = (x, y);
                // over a tool window's panel: its messages, not the main window's
                if let Some(ms) = super::comctl::mouse(x, y, super::comctl::Mouse::Move) {
                    for m in ms {
                        push_move(&mut s.queue, m);
                    }
                    continue;
                }
                push_move(
                    &mut s.queue,
                    m(
                        WM_MOUSEMOVE,
                        buttons(&s.keys),
                        (x as u32 & 0xffff) | (y as u32) << 16,
                    ),
                );
            }
            Input::Button(b, down) => {
                let (x, y) = s.mouse;
                let what = if down {
                    super::comctl::Mouse::Down(b)
                } else {
                    super::comctl::Mouse::Up(b)
                };
                if let Some(ms) = super::comctl::mouse(x, y, what) {
                    s.queue.extend(ms);
                    continue;
                }
                super::dinput::button(b, down);
                let vk = [1u8, 2, 4, 5, 6][b as usize];
                let k = &mut s.keys[vk as usize];
                *k = if down { 0x81 } else { *k & !0x80 };
                let msg = if b < 3 {
                    [0x201, 0x204, 0x207][b as usize]
                } else {
                    0x20b
                } + if down { 0 } else { 1 };
                let (x, y) = s.mouse;
                let which = if b < 3 { 0 } else { (b as u32 - 2) << 16 };
                s.queue.push_back(m(
                    msg,
                    buttons(&s.keys) | which,
                    (x as u32 & 0xffff) | (y as u32) << 16,
                ));
            }
            Input::Wheel(n) => {
                let (x, y) = s.mouse;
                if super::comctl::mouse(x, y, super::comctl::Mouse::Wheel(n)).is_some() {
                    continue;
                }
                super::dinput::wheel(n);
                s.queue.push_back(m(
                    WM_MOUSEWHEEL,
                    buttons(&s.keys) | ((n * 120) as u32) << 16,
                    (x as u32 & 0xffff) | (y as u32) << 16,
                ));
            }
            Input::Close => s.queue.push_back(m(WM_CLOSE, 0, 0)),
            // The game pauses itself when it is deactivated (WM_ACTIVATEAPP 0), as Windows 98
            // games did; here it keeps running in the background. Keys held when the window
            // loses the focus would never see their release: they are let go.
            Input::Focus(false) => {
                super::dinput::release_keys();
                for vk in 0..256 {
                    if s.keys[vk] & 0x80 != 0 {
                        s.keys[vk] &= !0x80;
                        s.queue.push_back(m(WM_KEYUP, vk as u32, 0xc000_0001));
                    }
                }
            }
            Input::Focus(true)
            | Input::Poke(..)
            | Input::Cheat(_)
            | Input::Pad(..)
            | Input::Sync => {}
        }
    }
    let now = super::kernel32::ms_since_start();
    let mut due = Vec::new();
    for t in &mut s.timers {
        if now.wrapping_sub(t.due) as i32 >= 0 {
            t.due = now + t.ms.max(1);
            due.push(Msg {
                hwnd: t.hwnd,
                msg: WM_TIMER,
                wp: t.id,
                lp: t.proc_,
            });
        }
    }
    for m in due {
        // one pending WM_TIMER per timer, as Windows does
        if !s
            .queue
            .iter()
            .any(|q| q.msg == WM_TIMER && q.hwnd == m.hwnd && q.wp == m.wp)
        {
            s.queue.push_back(m);
        }
    }
}

/// A key's auto-repeat while its last WM_KEYDOWN still waits in the queue: Windows counts it
/// in that message's repeat count (lParam bits 0..15) instead of queueing another. A game that
/// takes one message a frame (Pandemonium's 0x436e20) otherwise falls behind a held key, by
/// two messages per repeat (WM_KEYDOWN and WM_CHAR), and still sees it held long after its
/// release, the longer the longer it was held. Returns whether the repeat was folded in.
fn fold_repeat(queue: &mut VecDeque<Msg>, msg: u32, vk: u32) -> bool {
    let last = queue.iter_mut().rev().find(|q| {
        q.wp == vk && matches!(q.msg, WM_KEYDOWN | WM_KEYUP | WM_SYSKEYDOWN | WM_SYSKEYUP)
    });
    match last {
        Some(q) if q.msg == msg => {
            let count = (q.lp & 0xffff).saturating_add(1).min(0xffff);
            q.lp = q.lp & !0xffff | count;
            true
        }
        _ => false,
    }
}

/// Keys that went down or up since the logic frame's start (`keys_frame`).
static CHANGED: Mutex<Vec<u32>> = Mutex::new(Vec::new());

/// A game that takes one message a frame, after its logic has read the keys, sees each key a
/// frame late and a second key two frames later still. Its port can take the keys waiting before
/// the logic frame (`input_clock::logic_frame`) instead: `keys_frame`, then the game's own round
/// of messages while `key_due`.
pub fn keys_frame() {
    CHANGED.lock().unwrap().clear();
}

/// The next message is a key's (or a character, a mouse move) that this logic frame can take. A
/// key's second change waits for the next frame: pressed and released in one, the logic would
/// not see it. Escape stays where the game takes it (its pause).
pub fn key_due() -> bool {
    let front = st().queue.front().copied();
    front.is_some_and(|m| m.wp != 0x1b && key_turn(&m, &mut CHANGED.lock().unwrap()))
}

/// The next message is a key's second change in this logic frame: to be left for the next.
pub fn key_held_back() -> bool {
    let front = st().queue.front().copied();
    front.is_some_and(|m| key_change(&m) && CHANGED.lock().unwrap().contains(&m.wp))
}

/// A key goes down or up (not an auto-repeat).
fn key_change(m: &Msg) -> bool {
    match m.msg {
        WM_KEYDOWN | WM_SYSKEYDOWN => m.lp & 1 << 30 == 0,
        WM_KEYUP | WM_SYSKEYUP => true,
        _ => false,
    }
}

fn key_turn(m: &Msg, changed: &mut Vec<u32>) -> bool {
    if key_change(m) {
        let first = !changed.contains(&m.wp);
        if first {
            changed.push(m.wp);
        }
        return first;
    }
    matches!(m.msg, WM_KEYDOWN | WM_SYSKEYDOWN | WM_CHAR | WM_MOUSEMOVE)
}

/// WM_MOUSEMOVE: Windows keeps one pending, at the cursor's latest place; a new move replaces a
/// move still last in the queue (a move before a click stays, so the click is where it was).
fn push_move(queue: &mut VecDeque<Msg>, m: Msg) {
    match queue.back_mut() {
        Some(q) if q.msg == WM_MOUSEMOVE && q.hwnd == m.hwnd => *q = m,
        _ => queue.push_back(m),
    }
}

fn key_alt(keys: &[u8; 256]) -> bool {
    keys[0x12] & 0x80 != 0
}

/// MK_* flags for mouse messages
fn buttons(keys: &[u8; 256]) -> u32 {
    (keys[1] >> 7) as u32
        | ((keys[2] >> 7) as u32) << 1
        | ((keys[0x10] >> 7) as u32) << 2
        | ((keys[0x11] >> 7) as u32) << 3
        | ((keys[4] >> 7) as u32) << 4
        | ((keys[5] >> 7) as u32) << 5
        | ((keys[6] >> 7) as u32) << 6
}

/// Dialogs open that another thread than the window's runs (Granny opens its file dialogs
/// from the thread its scenes run in, while the window's thread goes on taking messages).
static DIALOG_THREADS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// The input the window's thread took from the queue while such a dialog is open: the
/// dialog's, not the game's.
static DIALOG_INPUT: Mutex<VecDeque<Msg>> = Mutex::new(VecDeque::new());

/// Keys and the mouse (what a modal dialog takes for itself).
pub fn is_dialog_input(msg: u32) -> bool {
    (0x100..=0x109).contains(&msg) || (0x200..=0x20e).contains(&msg)
}

/// A dialog that another thread than the window's runs opens (`open`) or ends: while one is
/// open, the input goes to `next_dialog_message` instead of the game.
pub fn dialog_off_thread(open: bool) {
    use std::sync::atomic::Ordering::Relaxed;
    if open {
        DIALOG_THREADS.fetch_add(1, Relaxed);
    } else if DIALOG_THREADS.fetch_sub(1, Relaxed) == 1 {
        DIALOG_INPUT.lock().unwrap().clear();
    }
}

/// The next input for a dialog run off the window's thread, waiting up to `wait` for it.
pub fn next_dialog_message(wait: Duration) -> Option<Msg> {
    let m = DIALOG_INPUT.lock().unwrap().pop_front();
    if m.is_none() {
        std::thread::sleep(wait);
    }
    m
}

/// The next message for this thread, waiting up to `wait` for one (modal loops).
pub fn next_message(c: &mut Cpu, wait: Duration) -> Option<Msg> {
    poll(Duration::ZERO);
    if let Some(m) = take_hooked(c, 0, 0, true) {
        return Some(m);
    }
    poll(wait);
    take_hooked(c, 0, 0, true)
}

/// Take a message; key messages pass the keyboard hooks first, which may swallow them.
fn take_hooked(c: &mut Cpu, min: u32, max: u32, remove: bool) -> Option<Msg> {
    loop {
        let m = take_msg(min, max, remove)?;
        if !remove {
            return Some(m);
        }
        if let Some(lp) = set_cursor_lparam(m.msg) {
            send(c, m.hwnd, WM_SETCURSOR, m.hwnd, lp);
        }
        // which hooks get it, with which key: the game decides (default: key messages)
        let game = crate::game::game();
        let hooks: Vec<(u32, u32)> = st()
            .hooks
            .iter()
            .filter(|h| h.1 == WH_KEYBOARD)
            .filter_map(|h| Some((h.2, game.keyboard_hook_key(m.msg, m.wp, m.lp, h.2)?)))
            .collect();
        if hooks.is_empty() {
            return Some(m);
        }
        // a keyboard hook gets the key, the repeat count and flags as in the message
        let flags = if is_keyboard_hook_message(m.msg) {
            m.lp
        } else {
            0
        };
        let swallowed = hooks
            .into_iter()
            .any(|(p, key)| guest_call(c, p, &[0, key, flags]) != 0);
        if !swallowed {
            return Some(m);
        }
    }
}

const WM_SETCURSOR: u32 = 0x20;
const HTCLIENT: u32 = 1;

/// WM_SETCURSOR's lParam for a mouse message taken from the queue (the hit test in the low
/// word, the message in the high one), none for any other message. Windows sends it to the
/// window before each mouse message: a game that sets its own pointer there (Granny, whose
/// animated pointer is set nowhere else) has none without it. Our window is all client area.
fn set_cursor_lparam(msg: u32) -> Option<u32> {
    (WM_MOUSEMOVE..=0x209).contains(&msg).then_some(HTCLIENT | msg << 16)
}

fn is_keyboard_hook_message(msg: u32) -> bool {
    // WM_CHAR and WM_DEADCHAR numerically sit between KEYDOWN and SYSKEYUP, but a
    // WH_KEYBOARD hook must receive only the four actual key messages.
    matches!(msg, WM_KEYDOWN | WM_KEYUP | WM_SYSKEYDOWN | WM_SYSKEYUP)
}

/// What DispatchMessageA does with a message.
pub fn dispatch(c: &mut Cpu, m: &Msg) -> u32 {
    if m.msg == WM_TIMER && m.lp != 0 {
        return guest_call(
            c,
            m.lp,
            &[m.hwnd, m.msg, m.wp, super::kernel32::ms_since_start()],
        );
    }
    send(c, m.hwnd, m.msg, m.wp, m.lp)
}

fn take_msg(min: u32, max: u32, remove: bool) -> Option<Msg> {
    let wanted = |msg| min == 0 && max == 0 || (min..=max).contains(&msg);
    let me = super::kernel32::thread_id();
    {
        let mut t = THREAD_MSGS.lock().unwrap();
        if let Some(k) = t.iter().position(|(tid, m)| *tid == me && wanted(m.msg)) {
            return Some(if remove { t.remove(k).1 } else { t[k].1 });
        }
    }
    let window_thread = WINDOW_THREAD.load(std::sync::atomic::Ordering::Relaxed);
    if window_thread != 0 && window_thread != me {
        return None;
    }
    let mut s = st();
    // a dialog another thread runs takes the input (in Windows its window has the focus)
    if DIALOG_THREADS.load(std::sync::atomic::Ordering::Relaxed) != 0 {
        let main = s.main;
        let mut d = DIALOG_INPUT.lock().unwrap();
        s.queue.retain(|m| {
            let input = is_dialog_input(m.msg) || m.msg == WM_CLOSE && m.hwnd == main;
            if input {
                d.push_back(*m);
            }
            !input
        });
    }
    let Some(k) = s.queue.iter().position(|m| wanted(m.msg)) else {
        // WM_PAINT is not queued: it comes when nothing else is waiting
        let h = s
            .wins
            .iter()
            .find(|(_, w)| w.dirty)
            .map(|(&h, _)| h)
            .filter(|_| wanted(WM_PAINT))?;
        return Some(Msg {
            hwnd: h,
            msg: WM_PAINT,
            wp: 0,
            lp: 0,
        });
    };
    if remove {
        s.queue.remove(k)
    } else {
        s.queue.get(k).copied()
    }
}

/// InvalidateRect: the window (0: every window) needs painting.
pub fn invalidate(hwnd: u32) {
    for (&h, w) in st().wins.iter_mut() {
        if hwnd == 0 || h == hwnd {
            w.dirty = true;
        }
    }
}

fn validate(hwnd: u32) {
    if let Some(w) = st().wins.get_mut(&hwnd) {
        w.dirty = false;
    }
}

fn write_msg(p: u32, m: &Msg) {
    let mm = mem();
    let (x, y) = st().mouse;
    for (k, v) in [
        m.hwnd,
        m.msg,
        m.wp,
        m.lp,
        super::kernel32::ms_since_start(),
        x as u32,
        y as u32,
    ]
    .into_iter()
    .enumerate()
    {
        mm.wr32(p + 4 * k as u32, v);
    }
}

fn peek_message(c: &mut Cpu) -> u32 {
    let (p, min, max, flags) = (arg(c, 0), arg(c, 2), arg(c, 3), arg(c, 4));
    poll(Duration::ZERO);
    match take_hooked(c, min, max, flags & 1 != 0) {
        Some(m) => {
            write_msg(p, &m);
            1
        }
        None => {
            std::thread::yield_now();
            0
        }
    }
}

fn get_message(c: &mut Cpu) -> u32 {
    let (p, min, max) = (arg(c, 0), arg(c, 2), arg(c, 3));
    // only the window thread pumps the window system (and the CD's notifications)
    let main = window::on_main();
    loop {
        if main {
            poll(Duration::ZERO);
        }
        if let Some(m) = take_hooked(c, min, max, true) {
            write_msg(p, &m);
            return (m.msg != WM_QUIT) as u32;
        }
        if main {
            poll(Duration::from_millis(5));
        } else {
            wait_thread_msg(Duration::from_millis(5));
        }
    }
}

fn read_msg(p: u32) -> Msg {
    let m = mem();
    Msg {
        hwnd: m.rd32(p),
        msg: m.rd32(p + 4),
        wp: m.rd32(p + 8),
        lp: m.rd32(p + 12),
    }
}

fn dispatch_message(c: &mut Cpu) -> u32 {
    let m = read_msg(arg(c, 0));
    dispatch(c, &m)
}

fn translate_message(_: &mut Cpu) -> u32 {
    // WM_CHAR comes from the window system's text input already
    0
}

fn post_message(c: &mut Cpu) -> u32 {
    post(arg(c, 0), arg(c, 1), arg(c, 2), arg(c, 3));
    1
}

fn send_message(c: &mut Cpu) -> u32 {
    let (h, m, wp, lp) = (arg(c, 0), arg(c, 1), arg(c, 2), arg(c, 3));
    send(c, h, m, wp, lp)
}

fn post_quit_message(c: &mut Cpu) -> u32 {
    post(0, WM_QUIT, arg(c, 0), 0);
    0
}

fn def_window_proc_for(c: &mut Cpu, hwnd: u32, msg: u32, wp: u32, lp: u32) -> u32 {
    match msg {
        WM_CLOSE => {
            destroy(c, hwnd);
            0
        }
        0x0d => {
            // WM_GETTEXT
            let t = st()
                .wins
                .get(&hwnd)
                .map(|w| w.title.clone())
                .unwrap_or_default();
            put_cstr(lp, &t, wp)
        }
        0x0e => st().wins.get(&hwnd).map_or(0, |w| w.title.len() as u32),
        WM_PAINT => {
            // BeginPaint and EndPaint
            validate(hwnd);
            0
        }
        0x14 | 0x20 => 1, // WM_ERASEBKGND, WM_SETCURSOR
        WM_NCCREATE => 1,
        0x84 => 1, // WM_NCHITTEST: client
        _ => {
            let _ = (wp, lp);
            0
        }
    }
}

fn def_window_proc(c: &mut Cpu) -> u32 {
    let (h, m, wp, lp) = (arg(c, 0), arg(c, 1), arg(c, 2), arg(c, 3));
    def_window_proc_for(c, h, m, wp, lp)
}

/// A class or property name: a string, or an atom below 0x10000 (`#n`).
fn name_or_atom(p: u32) -> String {
    if p > 0xffff { cstr(p) } else { format!("#{p}") }
}

fn register_class(c: &mut Cpu) -> u32 {
    let p = arg(c, 0);
    let wc: [u32; 10] = std::array::from_fn(|k| mem().rd32(p + 4 * k as u32));
    let name = name_or_atom(wc[9]);
    let mut s = st();
    s.classes.insert(name.to_ascii_lowercase(), wc);
    0xc000 + s.classes.len() as u32
}

/// GetClassInfoA(instance, name, WNDCLASSA*): a class registered here.
fn get_class_info(c: &mut Cpu) -> u32 {
    let (name, p) = (name_or_atom(arg(c, 1)), arg(c, 2));
    let Some(wc) = st().classes.get(&name.to_ascii_lowercase()).copied() else {
        super::set_last_error(1411); // ERROR_CLASS_DOES_NOT_EXIST
        return 0;
    };
    for (k, v) in wc.into_iter().enumerate() {
        // the name pointer stays the caller's
        if k != 9 {
            mem().wr32(p + 4 * k as u32, v);
        }
    }
    1
}

const WH_CBT: u32 = 5;
const HCBT_CREATEWND: u32 = 3;
const WM_NCCREATE: u32 = 0x81;

fn create_window_ex(c: &mut Cpu) -> u32 {
    let _ = WINDOW_THREAD.compare_exchange(
        0,
        super::kernel32::thread_id(),
        std::sync::atomic::Ordering::Relaxed,
        std::sync::atomic::Ordering::Relaxed,
    );
    let a: Vec<u32> = (0..12).map(|k| arg(c, k)).collect();
    let class = if a[1] > 0xffff {
        cstr(a[1])
    } else {
        format!("#{}", a[1])
    };
    let title = if a[2] != 0 { cstr(a[2]) } else { String::new() };
    let def = |v: u32, d: i32| if v == 0x8000_0000 { d } else { v as i32 };
    let (x, y) = (def(a[4], 0), def(a[5], 0));
    let (w, h) = (def(a[6], 640), def(a[7], 480));
    let (hwnd, first) = {
        let mut s = st();
        let proc_ = s
            .classes
            .get(&class.to_ascii_lowercase())
            .map_or(0, |wc| wc[1]);
        s.next += 4;
        let hwnd = s.next;
        let win = Win {
            proc_,
            style: a[3],
            exstyle: a[0],
            rect: [x, y, x + w, y + h],
            title: title.clone(),
            user: 0,
            id: a[9],
            shown: false,
            dirty: false,
            class: class.clone(),
            parent: a[8],
            extra: BTreeMap::new(),
            props: BTreeMap::new(),
        };
        s.wins.insert(hwnd, win);
        super::comctl::created(hwnd, &class, a[8], a[9]);
        let first = becomes_main(s.main, a[8], a[3]);
        if first {
            s.main = hwnd;
            s.focus = hwnd;
        }
        (hwnd, first)
    };
    if first {
        window::open(if title.is_empty() {
            crate::game::id().title
        } else {
            &title
        });
    }
    // CREATESTRUCT
    let cs = super::alloc(48);
    for (k, v) in [
        a[11], a[10], a[9], a[8], h as u32, w as u32, y as u32, x as u32, a[3], a[2], a[1], a[0],
    ]
    .into_iter()
    .enumerate()
    {
        mem().wr32(cs + 4 * k as u32, v);
    }
    // the CBT hooks see the window before its first message (MFC subclasses it there)
    let cbt: Vec<u32> = st()
        .hooks
        .iter()
        .filter(|h| h.1 == WH_CBT)
        .map(|h| h.2)
        .collect();
    let cw = super::alloc(8);
    mem().wr32(cw, cs);
    let refused = cbt
        .into_iter()
        .any(|p| guest_call(c, p, &[HCBT_CREATEWND, hwnd, cw]) != 0);
    super::free(cw);
    if refused || send(c, hwnd, WM_NCCREATE, 0, cs) == 0 {
        super::free(cs);
        st().wins.remove(&hwnd);
        return 0;
    }
    let r = send(c, hwnd, WM_CREATE, 0, cs);
    super::free(cs);
    if r == 0xffff_ffff {
        st().wins.remove(&hwnd);
        return 0;
    }
    if a[3] & 0x1000_0000 != 0 {
        show(c, hwnd);
    }
    hwnd
}

const WS_DISABLED: u32 = 0x0800_0000;

/// Does a new window become the main window (the one shown and given the input)? The first
/// top-level window that takes input: a disabled one is a program's hidden owner window
/// (Granny's first: a popup of no size, `DefWindowProc` its procedure), never the one played in.
fn becomes_main(main: u32, parent: u32, style: u32) -> bool {
    main == 0 && parent == 0 && style & WS_DISABLED == 0
}

fn show(c: &mut Cpu, hwnd: u32) {
    let first = match st().wins.get_mut(&hwnd) {
        Some(w) if !w.shown => {
            w.shown = true;
            w.dirty = true;
            true
        }
        _ => false,
    };
    if first && hwnd == main_window() {
        // what Windows sends when the window shows and becomes active
        send(c, hwnd, WM_ACTIVATEAPP, 1, 0);
        send(c, hwnd, WM_ACTIVATE, 1, 0);
        send(c, hwnd, WM_SETFOCUS, 0, 0);
    }
}

fn destroy(c: &mut Cpu, hwnd: u32) {
    if !st().wins.contains_key(&hwnd) {
        return;
    }
    send(c, hwnd, WM_DESTROY, 0, 0);
    // the last message a window gets: MFC posts WM_QUIT here when its main window goes
    send(c, hwnd, WM_NCDESTROY, 0, 0);
    let controls = super::comctl::destroyed(hwnd);
    let mut s = st();
    s.wins.remove(&hwnd);
    for k in controls {
        s.wins.remove(&k);
    }
    s.timers.retain(|t| t.hwnd != hwnd);
}

fn destroy_window(c: &mut Cpu) -> u32 {
    let h = arg(c, 0);
    if dialog::owns(h) {
        return dialog::with(h, |d, k| match k {
            None => d.result = Some(0),
            Some(k) => d.controls[k].visible = false,
        })
        .is_some() as u32;
    }
    destroy(c, h);
    1
}

fn show_window(c: &mut Cpu) -> u32 {
    let (h, cmd) = (arg(c, 0), arg(c, 1));
    if dialog::owns(h) {
        return dialog::with(h, |d, k| {
            // the dialog itself is always shown
            k.map_or(1, |k| {
                std::mem::replace(&mut d.controls[k].visible, cmd != 0) as u32
            })
        })
        .unwrap_or(0);
    }
    let was = st().wins.get(&h).is_some_and(|w| w.shown);
    if cmd != 0 {
        show(c, h);
    } else if h != main_window() {
        // SW_HIDE: a tool window's panel goes (the main window is the screen: it stays)
        if let Some(w) = st().wins.get_mut(&h) {
            w.shown = false;
        }
    }
    super::comctl::touch();
    was as u32
}

fn set_window_pos(c: &mut Cpu) -> u32 {
    let (h, x, y, w, hh, flags) = (
        arg(c, 0),
        arg(c, 2) as i32,
        arg(c, 3) as i32,
        arg(c, 4) as i32,
        arg(c, 5) as i32,
        arg(c, 6),
    );
    set_pos(h, x, y, w, hh, flags)
}

/// BeginDeferWindowPos: the moves are done at once (DeferWindowPos), the handle is a token.
fn begin_defer_window_pos(_: &mut Cpu) -> u32 {
    0xdef0
}

/// DeferWindowPos(hdwp, hwnd, after, x, y, cx, cy, flags)
fn defer_window_pos(c: &mut Cpu) -> u32 {
    let (h, x, y, w, hh, flags) = (
        arg(c, 1),
        arg(c, 3) as i32,
        arg(c, 4) as i32,
        arg(c, 5) as i32,
        arg(c, 6) as i32,
        arg(c, 7),
    );
    set_pos(h, x, y, w, hh, flags);
    arg(c, 0)
}

/// MoveWindow(hwnd, x, y, cx, cy, repaint)
fn move_window(c: &mut Cpu) -> u32 {
    let (h, x, y, w, hh) = (
        arg(c, 0),
        arg(c, 1) as i32,
        arg(c, 2) as i32,
        arg(c, 3) as i32,
        arg(c, 4) as i32,
    );
    set_pos(h, x, y, w, hh, 0)
}

fn set_pos(h: u32, x: i32, y: i32, w: i32, hh: i32, flags: u32) -> u32 {
    if dialog::owns(h) {
        // controls: client coordinates of the dialog; the dialog stays centred
        dialog::with(h, |d, k| {
            if let Some(k) = k {
                let (cap, o) = (if d.caption { 14 } else { 0 }, d.rect);
                let r = &mut d.controls[k].rect;
                if flags & 2 == 0 {
                    let (dx, dy) = (o[0] + x - r[0], o[1] + cap + y - r[1]);
                    *r = [r[0] + dx, r[1] + dy, r[2] + dx, r[3] + dy];
                }
                if flags & 1 == 0 {
                    r[2] = r[0] + w;
                    r[3] = r[1] + hh;
                }
                if flags & 0x80 != 0 {
                    d.controls[k].visible = false;
                } else if flags & 0x40 != 0 {
                    d.controls[k].visible = true;
                }
            }
        });
        return 1;
    }
    let mut s = st();
    if let Some(win) = s.wins.get_mut(&h) {
        let r = win.rect;
        let (nx, ny) = if flags & 2 != 0 { (r[0], r[1]) } else { (x, y) };
        let (nw, nh) = if flags & 1 != 0 {
            (r[2] - r[0], r[3] - r[1])
        } else {
            (w, hh)
        };
        win.rect = [nx, ny, nx + nw, ny + nh];
    }
    super::comctl::touch();
    1
}

fn write_rect(p: u32, r: [i32; 4]) {
    for (k, v) in r.into_iter().enumerate() {
        mem().wr32(p + 4 * k as u32, v as u32);
    }
}

/// GetWindowPlacement(window, WINDOWPLACEMENT*: length, flags, show command, minimized
/// position, maximized position, normal rectangle): our windows are never minimized or
/// maximized (`IsIconic`, `IsZoomed`): shown normally (1) at their rectangle, or hidden (0).
fn get_window_placement(c: &mut Cpu) -> u32 {
    let (h, p) = (arg(c, 0), arg(c, 1));
    let Some((rect, shown)) = st().wins.get(&h).map(|w| (w.rect, w.shown)) else {
        super::set_last_error(1400); // ERROR_INVALID_WINDOW_HANDLE
        return 0;
    };
    let m = mem();
    m.wr32(p, 44);
    m.wr32(p + 4, 0);
    m.wr32(p + 8, shown as u32);
    for k in 0..4 {
        m.wr32(p + 12 + 4 * k, u32::MAX);
    }
    write_rect(p + 28, rect);
    1
}

/// SetWindowPlacement(window, WINDOWPLACEMENT*): the normal rectangle, and shown unless the
/// show command is SW_HIDE (minimized and maximized there are not).
fn set_window_placement(c: &mut Cpu) -> u32 {
    let (h, p) = (arg(c, 0), arg(c, 1));
    if !st().wins.contains_key(&h) {
        super::set_last_error(1400);
        return 0;
    }
    let m = mem();
    let r = [0, 4, 8, 12].map(|o| m.rd32(p + 28 + o) as i32);
    set_pos(h, r[0], r[1], r[2] - r[0], r[3] - r[1], 0);
    if m.rd32(p + 8) != 0 {
        show(c, h);
    }
    1
}

fn get_window_rect(c: &mut Cpu) -> u32 {
    if let Some(r) = dialog::rect(arg(c, 0)) {
        write_rect(arg(c, 1), r);
        return 1;
    }
    let r = st()
        .wins
        .get(&arg(c, 0))
        .map_or([0, 0, DESKTOP_W as i32, DESKTOP_H as i32], |w| w.rect);
    write_rect(arg(c, 1), r);
    1
}

fn get_client_rect(c: &mut Cpu) -> u32 {
    if let Some(r) = dialog::rect(arg(c, 0)) {
        write_rect(arg(c, 1), [0, 0, r[2] - r[0], r[3] - r[1]]);
        return 1;
    }
    let r = st()
        .wins
        .get(&arg(c, 0))
        .map_or([0, 0, DESKTOP_W as i32, DESKTOP_H as i32], |w| w.rect);
    write_rect(arg(c, 1), [0, 0, r[2] - r[0], r[3] - r[1]]);
    1
}

fn get_window_long(c: &mut Cpu) -> u32 {
    let (h, i) = (arg(c, 0), arg(c, 1) as i32);
    let s = st();
    let Some(w) = s.wins.get(&h) else { return 0 };
    match i {
        0.. => w.extra.get(&i).copied().unwrap_or(0),
        -4 => w.proc_,
        -6 => super::IMAGE_BASE,
        -8 => w.parent,
        -12 => w.id,
        -16 => w.style,
        -20 => w.exstyle,
        -21 => w.user,
        _ => 0,
    }
}

fn set_window_long(c: &mut Cpu) -> u32 {
    let (h, i, v) = (arg(c, 0), arg(c, 1) as i32, arg(c, 2));
    let mut s = st();
    let Some(w) = s.wins.get_mut(&h) else {
        return 0;
    };
    let f = match i {
        0.. => w.extra.entry(i).or_insert(0),
        -4 => &mut w.proc_,
        -8 => &mut w.parent,
        -12 => &mut w.id,
        -16 => &mut w.style,
        -20 => &mut w.exstyle,
        -21 => &mut w.user,
        _ => return 0,
    };
    std::mem::replace(f, v)
}

fn set_window_text(c: &mut Cpu) -> u32 {
    let (h, p) = (arg(c, 0), arg(c, 1));
    if dialog::owns(h) {
        dialog::send(c, h, 0x0c, 0, p);
        return 1;
    }
    let t = cstr(p);
    if let Some(w) = st().wins.get_mut(&h) {
        w.title = t;
    }
    1
}

fn set_timer(c: &mut Cpu) -> u32 {
    let (hwnd, id, ms, proc_) = (arg(c, 0), arg(c, 1), arg(c, 2), arg(c, 3));
    let mut s = st();
    let id = if hwnd == 0 {
        0x100 + s.timers.len() as u32
    } else {
        id
    };
    s.timers.retain(|t| !(t.hwnd == hwnd && t.id == id));
    let due = super::kernel32::ms_since_start() + ms.max(1);
    s.timers.push(Timer {
        hwnd,
        id,
        ms,
        proc_,
        due,
    });
    if id == 0 { 1 } else { id }
}

fn kill_timer(c: &mut Cpu) -> u32 {
    let (hwnd, id) = (arg(c, 0), arg(c, 1));
    let mut s = st();
    s.timers.retain(|t| !(t.hwnd == hwnd && t.id == id));
    s.queue
        .retain(|m| !(m.msg == WM_TIMER && m.hwnd == hwnd && m.wp == id));
    1
}

fn get_async_key_state(c: &mut Cpu) -> u32 {
    let vk = (arg(c, 0) & 0xff) as usize;
    let mut s = st();
    let k = s.keys[vk];
    s.keys[vk] &= !1;
    ((k as u32 & 0x80) << 8) | (k as u32 & 1)
}

fn get_key_state(c: &mut Cpu) -> u32 {
    let vk = (arg(c, 0) & 0xff) as usize;
    // Num Lock reads as on: the default controls are the keypad's number keys
    let toggled = (vk == 0x90) as u32;
    let k = st().keys[vk] as u32;
    (if k & 0x80 != 0 { 0xff80 } else { 0 }) | toggled
}

/// The US keyboard: (virtual key, set-1 scan code, extended, name as GetKeyNameTextA gives it).
const KEYS: &[(u8, u8, bool, &str)] = &[
    (0x1b, 0x01, false, "Esc"),
    (0x08, 0x0e, false, "Backspace"),
    (0x09, 0x0f, false, "Tab"),
    (0x0d, 0x1c, false, "Enter"),
    (0x11, 0x1d, false, "Ctrl"),
    (0x10, 0x2a, false, "Shift"),
    (0xa1, 0x36, false, "Right Shift"),
    (0x12, 0x38, false, "Alt"),
    (0x20, 0x39, false, "Space"),
    (0x14, 0x3a, false, "Caps Lock"),
    (0x90, 0x45, false, "Num Lock"),
    (0x91, 0x46, false, "Scroll Lock"),
    (0x6a, 0x37, false, "Num *"),
    (0x6d, 0x4a, false, "Num -"),
    (0x6b, 0x4e, false, "Num +"),
    (0x6e, 0x53, false, "Num Del"),
    (0x67, 0x47, false, "Num 7"),
    (0x68, 0x48, false, "Num 8"),
    (0x69, 0x49, false, "Num 9"),
    (0x64, 0x4b, false, "Num 4"),
    (0x65, 0x4c, false, "Num 5"),
    (0x66, 0x4d, false, "Num 6"),
    (0x61, 0x4f, false, "Num 1"),
    (0x62, 0x50, false, "Num 2"),
    (0x63, 0x51, false, "Num 3"),
    (0x60, 0x52, false, "Num 0"),
    (0x24, 0x47, true, "Home"),
    (0x26, 0x48, true, "Up"),
    (0x21, 0x49, true, "Page Up"),
    (0x25, 0x4b, true, "Left"),
    (0x27, 0x4d, true, "Right"),
    (0x23, 0x4f, true, "End"),
    (0x28, 0x50, true, "Down"),
    (0x22, 0x51, true, "Page Down"),
    (0x2d, 0x52, true, "Insert"),
    (0x2e, 0x53, true, "Delete"),
    (0x6f, 0x35, true, "Num /"),
    (0xa3, 0x1d, true, "Right Ctrl"),
    (0xa5, 0x38, true, "Right Alt"),
    (0xbd, 0x0c, false, "-"),
    (0xbb, 0x0d, false, "="),
    (0xdb, 0x1a, false, "["),
    (0xdd, 0x1b, false, "]"),
    (0xba, 0x27, false, ";"),
    (0xde, 0x28, false, "'"),
    (0xc0, 0x29, false, "`"),
    (0xdc, 0x2b, false, "\\"),
    (0xbc, 0x33, false, ","),
    (0xbe, 0x34, false, "."),
    (0xbf, 0x35, false, "/"),
];

/// Scan codes of the letters A..Z.
const LETTER_SCAN: [u8; 26] = [
    0x1e, 0x30, 0x2e, 0x20, 0x12, 0x21, 0x22, 0x23, 0x17, 0x24, 0x25, 0x26, 0x32, 0x31, 0x18, 0x19,
    0x10, 0x13, 0x1f, 0x14, 0x16, 0x2f, 0x11, 0x2d, 0x15, 0x2c,
];

/// Scan code of a virtual key (0 if none).
fn scan_of(vk: u8) -> u8 {
    match vk {
        b'A'..=b'Z' => LETTER_SCAN[(vk - b'A') as usize],
        b'1'..=b'9' => vk - b'1' + 2,
        b'0' => 0x0b,
        0x70..=0x79 => vk - 0x70 + 0x3b,
        0x7a | 0x7b => vk - 0x7a + 0x57,
        0xa0 => 0x2a,
        0xa2 => 0x1d,
        0xa4 => 0x38,
        _ => KEYS.iter().find(|k| k.0 == vk).map_or(0, |k| k.1),
    }
}

/// Virtual key of a scan code (not extended), 0 if none.
fn vk_of_scan(scan: u8) -> u8 {
    if let Some(i) = LETTER_SCAN.iter().position(|&s| s == scan) {
        return b'A' + i as u8;
    }
    match scan {
        0x02..=0x0a => b'1' + scan - 2,
        0x0b => b'0',
        0x3b..=0x44 => 0x70 + scan - 0x3b,
        0x57 | 0x58 => 0x7a + scan - 0x57,
        _ => KEYS.iter().find(|k| k.1 == scan && !k.2).map_or(0, |k| k.0),
    }
}

/// The character a virtual key types (US layout), with or without shift.
fn char_of(vk: u8, shift: bool) -> Option<u8> {
    const SHIFTED_DIGITS: &[u8; 10] = b")!@#$%^&*(";
    const SIGNS: [(u8, u8, u8); 11] = [
        (0xbd, b'-', b'_'),
        (0xbb, b'=', b'+'),
        (0xdb, b'[', b'{'),
        (0xdd, b']', b'}'),
        (0xba, b';', b':'),
        (0xde, b'\'', b'"'),
        (0xc0, b'`', b'~'),
        (0xdc, b'\\', b'|'),
        (0xbc, b',', b'<'),
        (0xbe, b'.', b'>'),
        (0xbf, b'/', b'?'),
    ];
    Some(match vk {
        b'A'..=b'Z' if shift => vk,
        b'A'..=b'Z' => vk + 32,
        b'0'..=b'9' if shift => SHIFTED_DIGITS[(vk - b'0') as usize],
        b'0'..=b'9' => vk,
        0x60..=0x69 => b'0' + vk - 0x60,
        0x20 | 0x08 | 0x09 | 0x0d | 0x1b => vk,
        0x6a => b'*',
        0x6b => b'+',
        0x6d => b'-',
        0x6e => b'.',
        0x6f => b'/',
        _ => {
            let s = SIGNS.iter().find(|s| s.0 == vk)?;
            if shift { s.2 } else { s.1 }
        }
    })
}

/// GetKeyNameTextA(lParam, buf, n): the key's name from its scan code (bits 16-23) and the
/// extended bit (24).
fn get_key_name_text(c: &mut Cpu) -> u32 {
    let (lp, buf, n) = (arg(c, 0), arg(c, 1), arg(c, 2));
    let (scan, ext) = (((lp >> 16) & 0xff) as u8, lp & (1 << 24) != 0);
    let name = match KEYS.iter().find(|k| k.1 == scan && k.2 == ext) {
        Some(k) => k.3.to_string(),
        None => match vk_of_scan(scan) {
            v @ 0x70..=0x7b => format!("F{}", v - 0x6f),
            v @ (b'0'..=b'9' | b'A'..=b'Z') => (v as char).to_string(),
            _ => String::new(),
        },
    };
    if n == 0 {
        return 0;
    }
    put_cstr(buf, &name, n);
    name.len().min(n as usize - 1) as u32
}

/// MapVirtualKeyA(code, type): 0 virtual key to scan code, 1 scan code to virtual key,
/// 2 virtual key to its character, 3 scan code to the left/right virtual key.
fn map_virtual_key(c: &mut Cpu) -> u32 {
    let (code, ty) = ((arg(c, 0) & 0xff) as u8, arg(c, 1));
    match ty {
        0 => scan_of(code) as u32,
        1 | 3 => match (vk_of_scan(code), ty) {
            (0x10, 3) => 0xa0,
            (0x11, 3) => 0xa2,
            (0x12, 3) => 0xa4,
            (v, _) => v as u32,
        },
        2 => char_of(code, true).map_or(0, |ch| ch.to_ascii_uppercase() as u32),
        _ => 0,
    }
}

/// ToAscii(vk, scan, key state[256], out word, flags): the character, 1 if there is one.
/// Without one the word is 0: games read it without looking at the result (Motorhead's
/// name field took the last key's character for Shift and the arrows).
fn to_ascii(c: &mut Cpu) -> u32 {
    let (vk, state, out) = ((arg(c, 0) & 0xff) as u8, arg(c, 2), arg(c, 3));
    let shift = state != 0 && mem().rd8(state + 0x10) & 0x80 != 0;
    let ch = char_of(vk, shift);
    mem().wr16(out, ch.unwrap_or(0) as u16);
    ch.is_some() as u32
}

/// GetKeyboardState(buf[256]): bit 7 down (Num Lock toggled on, as GetKeyState says).
fn get_keyboard_state(c: &mut Cpu) -> u32 {
    let mut keys = st().keys;
    for k in keys.iter_mut() {
        *k &= 0x80;
    }
    keys[0x90] |= 1;
    mem().slice(arg(c, 0), 256).copy_from_slice(&keys);
    1
}

/// GetKeyboardLayoutNameA(buf): US.
fn get_keyboard_layout_name(c: &mut Cpu) -> u32 {
    put_cstr(arg(c, 0), "00000409", 9);
    1
}

/// GetUpdateRect(hwnd, rect, erase): nothing to paint (the game draws with DirectDraw/Glide).
fn get_update_rect(c: &mut Cpu) -> u32 {
    if arg(c, 1) != 0 {
        mem().slice(arg(c, 1), 16).fill(0);
    }
    0
}

fn keybd_event(c: &mut Cpu) -> u32 {
    let (vk, flags) = (arg(c, 0) & 0xff, arg(c, 2));
    let mut s = st();
    if flags & 2 != 0 {
        s.keys[vk as usize] &= !0x80;
    } else {
        s.keys[vk as usize] |= 0x81;
    }
    0
}

fn system_parameters_info(c: &mut Cpu) -> u32 {
    let (action, pv) = (arg(c, 0), arg(c, 2));
    match action {
        0x30 if pv != 0 => write_rect(pv, [0, 0, DESKTOP_W as i32, DESKTOP_H as i32]), // SPI_GETWORKAREA
        0x61 | 0x11 => {} // screen saver
        _ => log!("warn: SystemParametersInfoA({action:#x}) ignored"),
    }
    1
}

fn get_system_metrics(c: &mut Cpu) -> u32 {
    match arg(c, 0) {
        0 | 16 | 61 | 59 => DESKTOP_W,
        1 | 17 | 62 | 60 => DESKTOP_H,
        2 | 3 => 16,
        4 => 19,
        5 | 6 => 1,
        32 | 33 => 4,
        45 | 46 => 2,
        _ => 0,
    }
}

fn adjust_window_rect(_: &mut Cpu) -> u32 {
    // the window is all client area: the rectangle stays
    1
}

fn client_to_screen(_: &mut Cpu) -> u32 {
    // the window's client area starts at its own position on the desktop
    1
}

fn set_rect(c: &mut Cpu) -> u32 {
    write_rect(
        arg(c, 0),
        [
            arg(c, 1) as i32,
            arg(c, 2) as i32,
            arg(c, 3) as i32,
            arg(c, 4) as i32,
        ],
    );
    1
}

fn begin_paint(c: &mut Cpu) -> u32 {
    let (h, ps) = (arg(c, 0), arg(c, 1));
    validate(h);
    mem().slice(ps, 64).fill(0);
    mem().wr32(ps, super::gdi32::SCREEN_DC);
    let r = st().wins.get(&h).map_or([0; 4], |w| w.rect);
    write_rect(ps + 8, [0, 0, r[2] - r[0], r[3] - r[1]]);
    super::gdi32::SCREEN_DC
}

/// InvertRect on a dialog control's DC: the game marks the key box waiting for a key.
fn invert_rect(c: &mut Cpu) -> u32 {
    let dc = arg(c, 0);
    if dialog::owns(dc) {
        dialog::with(dc, |d, k| {
            if let Some(k) = k {
                d.controls[k].inverted ^= true;
            }
        });
    }
    1
}

fn get_dc(c: &mut Cpu) -> u32 {
    // a dialog control's DC is its window handle (for InvertRect)
    let h = arg(c, 0);
    if dialog::owns(h) {
        return h;
    }
    super::gdi32::SCREEN_DC
}

fn set_focus(c: &mut Cpu) -> u32 {
    let h = arg(c, 0);
    if dialog::owns(h) {
        dialog::with(h, |d, k| d.focus = k);
        return 0;
    }
    let mut s = st();
    std::mem::replace(&mut s.focus, arg(c, 0))
}

fn find_window(_: &mut Cpu) -> u32 {
    0 // no other copy of the game is running
}

fn enable_window(c: &mut Cpu) -> u32 {
    let (h, on) = (arg(c, 0), arg(c, 1) != 0);
    // returns whether it was disabled before
    dialog::with(h, |d, k| {
        k.map_or(0, |k| {
            !std::mem::replace(&mut d.controls[k].enabled, on) as u32
        })
    })
    .unwrap_or(0)
}

fn wsprintf(c: &mut Cpu) -> u32 {
    let (buf, fmt) = (arg(c, 0), cstr(arg(c, 1)));
    let s = super::printf(&fmt, |k| arg(c, 2 + k));
    put_cstr(buf, &s, s.len() as u32 + 1)
}

/// RegisterWindowMessageA: a number from 0xc000 up, the same for the same name (any case).
fn register_window_message(c: &mut Cpu) -> u32 {
    static NAMES: Mutex<Vec<String>> = Mutex::new(Vec::new());
    let name = cstr(arg(c, 0)).to_ascii_lowercase();
    let mut names = NAMES.lock().unwrap_or_else(|e| e.into_inner());
    let k = names.iter().position(|n| *n == name).unwrap_or_else(|| {
        names.push(name);
        names.len() - 1
    });
    0xc000 + k as u32
}

/// LoadStringA(module, id, buf, n): the string's length copied, 0 if there is none.
fn load_string(c: &mut Cpu) -> u32 {
    let (h, id, buf, n) = (arg(c, 0), arg(c, 1), arg(c, 2), arg(c, 3));
    match super::load_string(h, id) {
        Some(s) => put_cstr(buf, &s, n),
        None => {
            if n != 0 {
                mem().wr8(buf, 0);
            }
            0
        }
    }
}

/// CallWindowProcA(proc, hwnd, msg, wp, lp): the procedure MFC subclassed away (0: the default).
fn call_window_proc(c: &mut Cpu) -> u32 {
    let (p, h, m, wp, lp) = (arg(c, 0), arg(c, 1), arg(c, 2), arg(c, 3), arg(c, 4));
    if p == 0 {
        def_window_proc_for(c, h, m, wp, lp)
    } else {
        guest_call(c, p, &[h, m, wp, lp])
    }
}

fn set_prop(c: &mut Cpu) -> u32 {
    let (h, name, v) = (arg(c, 0), name_or_atom(arg(c, 1)), arg(c, 2));
    st().wins
        .get_mut(&h)
        .map(|w| w.props.insert(name.to_ascii_lowercase(), v))
        .is_some() as u32
}

fn get_prop(c: &mut Cpu) -> u32 {
    let (h, name) = (arg(c, 0), name_or_atom(arg(c, 1)));
    st().wins
        .get(&h)
        .and_then(|w| w.props.get(&name.to_ascii_lowercase()).copied())
        .unwrap_or(0)
}

fn remove_prop(c: &mut Cpu) -> u32 {
    let (h, name) = (arg(c, 0), name_or_atom(arg(c, 1)));
    st().wins
        .get_mut(&h)
        .and_then(|w| w.props.remove(&name.to_ascii_lowercase()))
        .unwrap_or(0)
}

/// The desktop window: no window of ours, but a handle.
const DESKTOP: u32 = 0xdee0;

fn get_desktop_window(_: &mut Cpu) -> u32 {
    DESKTOP
}

fn get_parent(c: &mut Cpu) -> u32 {
    let h = arg(c, 0);
    // a dialog control's parent is its dialog
    if dialog::owns(h) {
        return if h & 0xff != 0 { h & !0xff } else { 0 };
    }
    st().wins.get(&h).map_or(0, |w| w.parent)
}

/// EnumChildWindows(parent, callback, lparam): every window below `parent` (children and
/// theirs), until the callback returns 0.
fn enum_child_windows(c: &mut Cpu) -> u32 {
    let (p, cb, lp) = (arg(c, 0), arg(c, 1), arg(c, 2));
    let below: Vec<u32> = {
        let s = st();
        s.wins
            .keys()
            .copied()
            .filter(|&h| {
                let mut up = s.wins[&h].parent;
                while up != 0 && up != p {
                    up = s.wins.get(&up).map_or(0, |w| w.parent);
                }
                up == p && p != 0
            })
            .collect()
    };
    for h in below {
        if guest_call(c, cb, &[h, lp]) == 0 {
            break;
        }
    }
    1
}

fn is_window(c: &mut Cpu) -> u32 {
    let h = arg(c, 0);
    (dialog::owns(h) || st().wins.contains_key(&h)) as u32
}

fn is_window_visible(c: &mut Cpu) -> u32 {
    let h = arg(c, 0);
    if dialog::owns(h) {
        return 1;
    }
    st().wins
        .get(&h)
        .is_some_and(|w| w.shown && w.style & 0x1000_0000 != 0 || w.shown) as u32
}

fn is_child(c: &mut Cpu) -> u32 {
    let (p, mut h) = (arg(c, 0), arg(c, 1));
    let s = st();
    while let Some(w) = s.wins.get(&h) {
        if w.parent == p {
            return 1;
        }
        h = w.parent;
    }
    0
}

/// GetWindow(hwnd, cmd): GW_OWNER (4) is the parent; there are no others to walk.
fn get_window(c: &mut Cpu) -> u32 {
    match arg(c, 1) {
        4 => st().wins.get(&arg(c, 0)).map_or(0, |w| w.parent),
        _ => 0,
    }
}

fn get_focus(_: &mut Cpu) -> u32 {
    st().focus
}

fn get_active_window(_: &mut Cpu) -> u32 {
    st().main
}

fn get_class_name(c: &mut Cpu) -> u32 {
    let (h, buf, n) = (arg(c, 0), arg(c, 1), arg(c, 2));
    let name = st()
        .wins
        .get(&h)
        .map(|w| w.class.clone())
        .unwrap_or_default();
    put_cstr(buf, &name, n)
}

fn get_window_text(c: &mut Cpu) -> u32 {
    let (h, buf, n) = (arg(c, 0), arg(c, 1), arg(c, 2));
    let t = st()
        .wins
        .get(&h)
        .map(|w| w.title.clone())
        .unwrap_or_default();
    put_cstr(buf, &t, n)
}

fn get_window_text_length(c: &mut Cpu) -> u32 {
    st().wins
        .get(&arg(c, 0))
        .map_or(0, |w| w.title.len() as u32)
}

fn get_dlg_ctrl_id(c: &mut Cpu) -> u32 {
    st().wins.get(&arg(c, 0)).map_or(0, |w| w.id)
}

/// The mouse in the game's screen pixels, as the last mouse message had it.
pub fn mouse_pos() -> (i32, i32) {
    st().mouse
}

fn get_cursor_pos(c: &mut Cpu) -> u32 {
    let (x, y) = st().mouse;
    mem().wr32(arg(c, 0), x as u32);
    mem().wr32(arg(c, 0) + 4, y as u32);
    1
}

fn get_message_pos(_: &mut Cpu) -> u32 {
    let (x, y) = st().mouse;
    (x as u32 & 0xffff) | (y as u32) << 16
}

fn get_message_time(_: &mut Cpu) -> u32 {
    super::kernel32::ms_since_start()
}

/// GetWindowThreadProcessId(hwnd, &pid): every window is the main thread's.
fn get_window_thread_process_id(c: &mut Cpu) -> u32 {
    if arg(c, 1) != 0 {
        mem().wr32(arg(c, 1), 0x100);
    }
    super::kernel32::thread_id()
}

fn wait_message(_: &mut Cpu) -> u32 {
    poll(Duration::from_millis(5));
    1
}

fn wvsprintf(c: &mut Cpu) -> u32 {
    let (buf, fmt, va) = (arg(c, 0), cstr(arg(c, 1)), arg(c, 2));
    let s = super::printf(&fmt, |k| mem().rd32(va + 4 * k));
    put_cstr(buf, &s, s.len() as u32 + 1)
}

/// CharNextA: the next character (single-byte code page).
fn char_next(c: &mut Cpu) -> u32 {
    let p = arg(c, 0);
    if mem().rd8(p) == 0 { p } else { p + 1 }
}

/// CharUpperA: a string in place, or one character in the low word.
/// CharUpperBuffA(text, n): n bytes in place.
fn char_upper_buff(c: &mut Cpu) -> u32 {
    let (p, n) = (arg(c, 0), arg(c, 1));
    let m = mem();
    for a in p..p + n {
        m.wr8(a, m.rd8(a).to_ascii_uppercase());
    }
    n
}

/// MsgWaitForMultipleObjects(n, handles, all, ms, wake mask): n when a message is waiting,
/// else as WaitForMultipleObjects, looking at the queue every 5 ms.
fn msg_wait_for_multiple_objects(c: &mut Cpu) -> u32 {
    let (n, p, all, ms) = (arg(c, 0), arg(c, 1), arg(c, 2) != 0, arg(c, 3));
    let hs: Vec<u32> = (0..n).map(|k| mem().rd32(p + 4 * k)).collect();
    let start = std::time::Instant::now();
    loop {
        poll(Duration::ZERO);
        if !st().queue.is_empty() {
            return n;
        }
        let spent = start.elapsed().as_millis() as u32;
        let left = if ms == u32::MAX {
            5
        } else {
            ms.saturating_sub(spent).min(5)
        };
        let r = super::kernel32::wait(&hs, all, left);
        if r != super::kernel32::WAIT_TIMEOUT
            || (ms != u32::MAX && start.elapsed().as_millis() as u32 >= ms)
        {
            return r;
        }
    }
}

/// PostThreadMessageA(thread, msg, wp, lp)
fn post_thread_message(c: &mut Cpu) -> u32 {
    post_to_thread(arg(c, 0), arg(c, 1), arg(c, 2), arg(c, 3));
    1
}

/// SendMessageCallbackA(h, msg, wp, lp, callback, data): sent at once; the callback is not
/// called (no game seen uses its answer).
fn send_message_callback(c: &mut Cpu) -> u32 {
    let (h, m, wp, lp) = (arg(c, 0), arg(c, 1), arg(c, 2), arg(c, 3));
    send(c, h, m, wp, lp);
    1
}

/// GetClipCursor(&rect): the whole screen.
fn get_clip_cursor(c: &mut Cpu) -> u32 {
    let p = arg(c, 0);
    let (w, h) = window::frame_size();
    for (k, v) in [0, 0, w, h].into_iter().enumerate() {
        mem().wr32(p + 4 * k as u32, v);
    }
    1
}

/// MessageBoxW(owner, text, caption, type): only logged, answered with OK.
fn message_box_w(c: &mut Cpu) -> u32 {
    let wstr = |mut a: u32| {
        let mut v = Vec::new();
        while a != 0 && mem().rd16(a) != 0 {
            v.push(mem().rd16(a));
            a += 2;
        }
        String::from_utf16_lossy(&v)
    };
    log!("MessageBoxW {}: {}", wstr(arg(c, 2)), wstr(arg(c, 1)));
    1
}

fn char_upper(c: &mut Cpu) -> u32 {
    let p = arg(c, 0);
    if p <= 0xffff {
        return (p as u8).to_ascii_uppercase() as u32;
    }
    let m = mem();
    let mut a = p;
    loop {
        let b = m.rd8(a);
        if b == 0 {
            return p;
        }
        m.wr8(a, b.to_ascii_uppercase());
        a += 1;
    }
}

fn read_rect(p: u32) -> [i32; 4] {
    std::array::from_fn(|k| mem().rd32(p + 4 * k as u32) as i32)
}

fn copy_rect(c: &mut Cpu) -> u32 {
    write_rect(arg(c, 0), read_rect(arg(c, 1)));
    1
}

fn set_rect_empty(c: &mut Cpu) -> u32 {
    write_rect(arg(c, 0), [0; 4]);
    1
}

fn is_rect_empty(c: &mut Cpu) -> u32 {
    let r = read_rect(arg(c, 0));
    (r[2] <= r[0] || r[3] <= r[1]) as u32
}

fn equal_rect(c: &mut Cpu) -> u32 {
    (read_rect(arg(c, 0)) == read_rect(arg(c, 1))) as u32
}

fn offset_rect(c: &mut Cpu) -> u32 {
    let (p, dx, dy) = (arg(c, 0), arg(c, 1) as i32, arg(c, 2) as i32);
    let r = read_rect(p);
    write_rect(p, [r[0] + dx, r[1] + dy, r[2] + dx, r[3] + dy]);
    1
}

fn inflate_rect(c: &mut Cpu) -> u32 {
    let (p, dx, dy) = (arg(c, 0), arg(c, 1) as i32, arg(c, 2) as i32);
    let r = read_rect(p);
    write_rect(p, [r[0] - dx, r[1] - dy, r[2] + dx, r[3] + dy]);
    1
}

fn intersect_rect(c: &mut Cpu) -> u32 {
    let (a, b) = (read_rect(arg(c, 1)), read_rect(arg(c, 2)));
    let r = [
        a[0].max(b[0]),
        a[1].max(b[1]),
        a[2].min(b[2]),
        a[3].min(b[3]),
    ];
    let empty = r[2] <= r[0] || r[3] <= r[1];
    write_rect(arg(c, 0), if empty { [0; 4] } else { r });
    !empty as u32
}

fn union_rect(c: &mut Cpu) -> u32 {
    let (a, b) = (read_rect(arg(c, 1)), read_rect(arg(c, 2)));
    write_rect(
        arg(c, 0),
        [
            a[0].min(b[0]),
            a[1].min(b[1]),
            a[2].max(b[2]),
            a[3].max(b[3]),
        ],
    );
    1
}

/// PtInRect(rect, POINT by value: x, y).
fn pt_in_rect(c: &mut Cpu) -> u32 {
    let (r, x, y) = (read_rect(arg(c, 0)), arg(c, 1) as i32, arg(c, 2) as i32);
    (x >= r[0] && x < r[2] && y >= r[1] && y < r[3]) as u32
}

fn ret0(_: &mut Cpu) -> u32 {
    0
}
fn ret1(_: &mut Cpu) -> u32 {
    1
}
fn invalidate_rect(c: &mut Cpu) -> u32 {
    invalidate(arg(c, 0));
    1
}
fn validate_rect(c: &mut Cpu) -> u32 {
    validate(arg(c, 0));
    1
}
/// GetDoubleClickTime: Windows' usual half second.
fn get_double_click_time(_c: &mut Cpu) -> u32 {
    500
}
/// CloseWindow minimises a window: ours stays as it is.
fn close_window(_c: &mut Cpu) -> u32 {
    1
}
/// RedrawWindow: RDW_INVALIDATE marks the window for painting, RDW_UPDATENOW paints at once.
fn redraw_window(c: &mut Cpu) -> u32 {
    let (h, flags) = (arg(c, 0), arg(c, 3));
    if flags & 0x1 != 0 {
        invalidate(h);
    }
    if flags & 0x100 != 0 {
        update_window(c);
    }
    1
}
/// UpdateWindow: WM_PAINT at once if the window needs painting.
fn update_window(c: &mut Cpu) -> u32 {
    let h = arg(c, 0);
    if st().wins.get(&h).is_some_and(|w| w.dirty) {
        send(c, h, WM_PAINT, 0, 0);
    }
    1
}
fn first_arg(c: &mut Cpu) -> u32 {
    arg(c, 0)
}
const WH_KEYBOARD: u32 = 2;

fn set_hook(c: &mut Cpu) -> u32 {
    let (kind, proc_) = (arg(c, 0), arg(c, 1));
    if kind != WH_KEYBOARD && kind != WH_CBT {
        log!("warn: SetWindowsHookExA({kind}) not supported");
    }
    let mut s = st();
    let id = 0x4400 + s.hooks.len() as u32;
    s.hooks.push((id, kind, proc_));
    id
}

fn unhook(c: &mut Cpu) -> u32 {
    let id = arg(c, 0);
    st().hooks.retain(|h| h.0 != id);
    1
}
/// CharToOemA(from, to): the text as it is (ASCII stays the same).
fn char_to_oem(c: &mut Cpu) -> u32 {
    let (from, to) = (arg(c, 0), arg(c, 1));
    if from != to {
        let s = cstr(from);
        put_cstr(to, &s, s.len() as u32 + 1);
    }
    1
}

/// EnumWindows(callback, lparam): every window, until the callback answers 0.
fn enum_windows(c: &mut Cpu) -> u32 {
    let (cb, lp) = (arg(c, 0), arg(c, 1));
    let wins: Vec<u32> = st().wins.keys().copied().collect();
    for h in wins {
        if guest_call(c, cb, &[h, lp]) == 0 {
            break;
        }
    }
    1
}

/// CreateDialogParamA(instance, template, parent, procedure, lparam): modeless dialogs are
/// not made (Ultim@te Race shows "waiting" boxes with them and goes on without one).
fn create_dialog_param(c: &mut Cpu) -> u32 {
    log!(
        "CreateDialogParamA template {:#x}: no modeless dialog",
        arg(c, 1)
    );
    0
}

fn load_resource_handle(_: &mut Cpu) -> u32 {
    super::cursor::ARROW
}
/// ShowCursor(show): Windows' display counter, the cursor shown while it is not negative. The
/// game hides it for a mission (0x415e30) and shows it again for the menus (0x415e00); a hidden
/// cursor is also kept inside the window (`window::hide_cursor`).
fn show_cursor(c: &mut Cpu) -> u32 {
    static COUNT: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);
    let step = if arg(c, 0) != 0 { 1 } else { -1 };
    let n = COUNT.fetch_add(step, std::sync::atomic::Ordering::Relaxed) + step;
    window::hide_cursor(n < 0);
    n as u32
}

pub const IMPORTS: &[Import] = &[
    ("RegisterWindowMessageA", 1, register_window_message),
    ("DrawTextA", 5, super::gdi32::draw_text_a),
    ("GetSysColor", 1, super::gdi32::get_sys_color),
    ("GetSysColorBrush", 1, super::gdi32::get_sys_color_brush),
    ("RegisterClipboardFormatA", 1, register_window_message),
    ("GetClassInfoA", 3, get_class_info),
    ("BeginDeferWindowPos", 1, begin_defer_window_pos),
    ("DeferWindowPos", 8, defer_window_pos),
    ("EndDeferWindowPos", 1, ret1),
    ("MoveWindow", 6, move_window),
    ("LoadBitmapA", 2, super::gdi32::load_bitmap),
    ("LoadStringA", 4, load_string),
    ("CallWindowProcA", 5, call_window_proc),
    ("SetPropA", 3, set_prop),
    ("GetPropA", 2, get_prop),
    ("RemovePropA", 2, remove_prop),
    ("GetDesktopWindow", 0, get_desktop_window),
    ("GetParent", 1, get_parent),
    ("IsWindow", 1, is_window),
    ("IsWindowVisible", 1, is_window_visible),
    ("IsWindowEnabled", 1, ret1),
    ("IsChild", 2, is_child),
    ("IsZoomed", 1, ret0),
    ("GetWindow", 2, get_window),
    ("GetTopWindow", 1, ret0),
    ("GetLastActivePopup", 1, first_arg),
    ("GetFocus", 0, get_focus),
    ("GetActiveWindow", 0, get_active_window),
    ("GetForegroundWindow", 0, get_active_window),
    ("GetCapture", 0, ret0),
    ("SetCapture", 1, ret0),
    ("ReleaseCapture", 0, ret1),
    ("ClipCursor", 1, ret1),
    ("GetClassNameA", 3, get_class_name),
    ("GetWindowTextA", 3, get_window_text),
    ("GetWindowTextLengthA", 1, get_window_text_length),
    ("GetDlgCtrlID", 1, get_dlg_ctrl_id),
    ("GetCursorPos", 1, get_cursor_pos),
    ("GetMessagePos", 0, get_message_pos),
    ("GetMessageTime", 0, get_message_time),
    ("GetWindowThreadProcessId", 2, get_window_thread_process_id),
    ("InSendMessage", 0, ret0),
    ("WaitMessage", 0, wait_message),
    ("MessageBeep", 1, ret1),
    ("IsDialogMessageA", 2, ret0),
    ("TranslateAcceleratorA", 3, ret0),
    ("LoadAcceleratorsA", 2, load_resource_handle),
    ("wvsprintfA", 3, wvsprintf),
    ("CharNextA", 1, char_next),
    ("CharUpperA", 1, char_upper),
    ("CharUpperBuffA", 2, char_upper_buff),
    (
        "MsgWaitForMultipleObjects",
        5,
        msg_wait_for_multiple_objects,
    ),
    ("PostThreadMessageA", 4, post_thread_message),
    ("SendMessageCallbackA", 6, send_message_callback),
    ("GetClipCursor", 1, get_clip_cursor),
    ("MessageBoxW", 4, message_box_w),
    // wide-character text: only the C runtime's error paths use them
    ("SetWindowTextW", 2, ret1),
    ("SetDlgItemTextW", 3, ret1),
    ("FillRect", 3, ret1),
    ("GetWindowDC", 1, get_dc),
    ("CopyRect", 2, copy_rect),
    ("SetRectEmpty", 1, set_rect_empty),
    ("IsRectEmpty", 1, is_rect_empty),
    ("EqualRect", 2, equal_rect),
    ("OffsetRect", 3, offset_rect),
    ("InflateRect", 3, inflate_rect),
    ("IntersectRect", 3, intersect_rect),
    ("UnionRect", 3, union_rect),
    ("PtInRect", 3, pt_in_rect),
    ("RegisterClassA", 1, register_class),
    ("UnregisterClassA", 2, ret1),
    ("CreateWindowExA", 12, create_window_ex),
    ("DestroyWindow", 1, destroy_window),
    ("ShowWindow", 2, show_window),
    ("ShowOwnedPopups", 2, ret1),
    ("WinHelpA", 4, ret1),
    ("UpdateWindow", 1, update_window),
    ("GetDoubleClickTime", 0, get_double_click_time),
    ("CloseWindow", 1, close_window),
    ("RedrawWindow", 4, redraw_window),
    ("SetWindowPos", 7, set_window_pos),
    ("GetWindowRect", 2, get_window_rect),
    ("GetWindowPlacement", 2, get_window_placement),
    ("SetWindowPlacement", 2, set_window_placement),
    ("GetClientRect", 2, get_client_rect),
    ("GetWindowLongA", 2, get_window_long),
    ("SetWindowLongA", 3, set_window_long),
    ("SetWindowTextA", 2, set_window_text),
    ("AdjustWindowRect", 3, adjust_window_rect),
    ("AdjustWindowRectEx", 4, adjust_window_rect),
    ("ClientToScreen", 2, client_to_screen),
    ("ScreenToClient", 2, client_to_screen),
    // class values (icon, cursor, brush): none asked for matters
    ("GetClassLongA", 2, ret0),
    ("SetActiveWindow", 1, first_arg),
    ("SetForegroundWindow", 1, ret1),
    ("SetFocus", 1, set_focus),
    ("EnableWindow", 2, enable_window),
    ("IsIconic", 1, ret0),
    ("OpenIcon", 1, |_| 1), // never minimized (IsIconic)
    ("FindWindowA", 2, find_window),
    ("DefWindowProcA", 4, def_window_proc),
    ("PeekMessageA", 5, peek_message),
    ("GetMessageA", 4, get_message),
    ("TranslateMessage", 1, translate_message),
    ("DispatchMessageA", 1, dispatch_message),
    ("PostMessageA", 4, post_message),
    ("SendMessageA", 4, send_message),
    ("SendNotifyMessageA", 4, send_message),
    ("PostQuitMessage", 1, post_quit_message),
    ("SetTimer", 4, set_timer),
    ("KillTimer", 2, kill_timer),
    ("ValidateRect", 2, validate_rect),
    ("InvalidateRect", 3, invalidate_rect),
    ("GetDC", 1, get_dc),
    ("ReleaseDC", 2, ret1),
    ("BeginPaint", 2, begin_paint),
    ("EndPaint", 2, ret1),
    ("InvertRect", 2, invert_rect),
    ("SetRect", 5, set_rect),
    ("LoadIconA", 2, load_resource_handle),
    ("LoadCursorA", 2, load_resource_handle),
    ("SetCursor", 1, super::cursor::set_cursor),
    ("CreateIconIndirect", 1, super::cursor::create_icon_indirect),
    ("DestroyIcon", 1, super::cursor::destroy_icon),
    ("ShowCursor", 1, show_cursor),
    ("SetCursorPos", 2, ret1),
    ("GetAsyncKeyState", 1, get_async_key_state),
    ("GetKeyState", 1, get_key_state),
    ("keybd_event", 4, keybd_event),
    ("GetKeyNameTextA", 3, get_key_name_text),
    ("MapVirtualKeyA", 2, map_virtual_key),
    ("ToAscii", 5, to_ascii),
    ("GetKeyboardState", 1, get_keyboard_state),
    // the key states are the window's: the game's own settings change nothing
    ("SetKeyboardState", 1, ret1),
    ("GetKeyboardLayoutNameA", 1, get_keyboard_layout_name),
    ("GetUpdateRect", 3, get_update_rect),
    // the update region is always empty (NULLREGION): our windows are drawn by us
    ("GetUpdateRgn", 3, |_| 1),
    ("InvalidateRgn", 3, invalidate_rect),
    ("ValidateRgn", 2, validate_rect),
    ("CharToOemA", 2, char_to_oem),
    ("CreateAcceleratorTableA", 2, load_resource_handle),
    ("DestroyAcceleratorTable", 1, ret1),
    ("EnumWindows", 2, enum_windows),
    ("EnumChildWindows", 3, enum_child_windows),
    // the system's colours stay as they are (the game sets them for its window and back)
    ("SetSysColors", 3, ret1),
    ("LoadCursorFromFileA", 1, load_resource_handle),
    // class values (icon, cursor, brush): nothing changes, the old value was 0
    ("SetClassLongA", 3, ret0),
    ("CreateDialogParamA", 5, create_dialog_param),
    ("BringWindowToTop", 1, ret1),
    // no clipboard: OpenClipboard fails
    ("OpenClipboard", 1, ret0),
    ("CloseClipboard", 0, ret1),
    ("GetClipboardData", 1, ret0),
    ("SystemParametersInfoA", 4, system_parameters_info),
    ("GetSystemMetrics", 1, get_system_metrics),
    ("SetWindowsHookExA", 4, set_hook),
    ("UnhookWindowsHookEx", 1, unhook),
    ("CallNextHookEx", 4, ret0),
    ("wsprintfA", -1, wsprintf),
];

#[cfg(test)]
mod tests {
    use super::{
        Msg, VecDeque, WM_CHAR, WM_KEYDOWN, WM_KEYUP, WM_MOUSEMOVE, WM_SYSKEYDOWN, WM_SYSKEYUP,
        fold_repeat, is_keyboard_hook_message, key_turn, push_move,
    };

    #[test]
    fn keyboard_hooks_do_not_receive_character_messages() {
        for msg in [WM_KEYDOWN, WM_KEYUP, WM_SYSKEYDOWN, WM_SYSKEYUP] {
            assert!(is_keyboard_hook_message(msg));
        }
        assert!(!is_keyboard_hook_message(WM_CHAR));
        assert!(!is_keyboard_hook_message(0x103)); // WM_DEADCHAR
    }

    fn msg(msg: u32, wp: u32, lp: u32) -> Msg {
        Msg {
            hwnd: 1,
            msg,
            wp,
            lp,
        }
    }

    /// The messages of `queue` as logic frames take them, frame by frame.
    fn frames(queue: &[Msg]) -> Vec<Vec<u32>> {
        let (mut rest, mut out) = (queue, Vec::new());
        while !rest.is_empty() {
            let mut changed = Vec::new();
            let n = rest
                .iter()
                .take_while(|m| key_turn(m, &mut changed))
                .count();
            assert!(n > 0, "{rest:?}");
            out.push(rest[..n].iter().map(|m| m.msg).collect());
            rest = &rest[n..];
        }
        out
    }

    #[test]
    fn keys_of_a_frame_are_taken_at_once() {
        // walking on (S repeats) and jumping: no key waits behind another
        let q = [
            msg(WM_KEYDOWN, 0x53, 1 << 30 | 1),
            msg(WM_CHAR, 0x73, 1),
            msg(WM_KEYUP, 0x53, 3 << 30 | 1),
            msg(WM_MOUSEMOVE, 0, 0),
            msg(WM_KEYDOWN, 0x20, 1),
            msg(WM_CHAR, 0x20, 1),
        ];
        assert_eq!(frames(&q).len(), 1);
    }

    #[test]
    fn a_short_tap_is_seen_by_a_frame() {
        // two taps of Space that came at once: each change a frame of its own
        let down = msg(WM_KEYDOWN, 0x20, 1);
        let up = msg(WM_KEYUP, 0x20, 3 << 30 | 1);
        let char = msg(WM_CHAR, 0x20, 1);
        assert_eq!(
            frames(&[down, char, up, down, char, up]),
            [
                vec![WM_KEYDOWN, WM_CHAR],
                vec![WM_KEYUP],
                vec![WM_KEYDOWN, WM_CHAR],
                vec![WM_KEYUP],
            ]
        );
    }

    #[test]
    fn held_key_repeats_fold_into_the_pending_keydown() {
        let mut q = VecDeque::new();
        q.push_back(msg(WM_KEYDOWN, 0x41, 0x001e_0001));
        q.push_back(msg(WM_CHAR, 0x61, 1));
        q.push_back(msg(WM_MOUSEMOVE, 0, 0));
        for _ in 0..50 {
            assert!(fold_repeat(&mut q, WM_KEYDOWN, 0x41));
        }
        assert_eq!(q.len(), 3);
        assert_eq!(q[0].lp, 0x001e_0001 + 50);
        // another key's repeat has no pending keydown of its own
        assert!(!fold_repeat(&mut q, WM_KEYDOWN, 0x53));
        // after the release a new press is queued, not folded
        q.push_back(msg(WM_KEYUP, 0x41, 0xc01e_0001));
        assert!(!fold_repeat(&mut q, WM_KEYDOWN, 0x41));
    }

    #[test]
    fn a_mouse_message_asks_for_the_cursor_first() {
        // WM_MOUSEMOVE and WM_LBUTTONDOWN over the client area; no key, no timer
        assert_eq!(super::set_cursor_lparam(0x200), Some(0x0200_0001));
        assert_eq!(super::set_cursor_lparam(0x201), Some(0x0201_0001));
        assert_eq!(super::set_cursor_lparam(0x100), None);
        assert_eq!(super::set_cursor_lparam(0x113), None);
    }

    #[test]
    fn a_disabled_owner_window_is_not_the_main_window() {
        // Granny: a disabled popup first (0x88000000), then the game's window
        assert!(!super::becomes_main(0, 0, 0x8800_0000));
        assert!(super::becomes_main(0, 0, 0x8000_0000));
        assert!(!super::becomes_main(0x10004, 0, 0x8000_0000));
        assert!(!super::becomes_main(0, 0x10004, 0x4000_0000));
    }

    #[test]
    fn mouse_moves_keep_one_pending() {
        let mut q = VecDeque::new();
        push_move(&mut q, msg(WM_MOUSEMOVE, 0, 1));
        push_move(&mut q, msg(WM_MOUSEMOVE, 0, 2));
        assert_eq!(q.len(), 1);
        assert_eq!(q[0].lp, 2);
        q.push_back(msg(0x201, 1, 2));
        push_move(&mut q, msg(WM_MOUSEMOVE, 1, 3));
        assert_eq!(q.len(), 3);
    }
}
