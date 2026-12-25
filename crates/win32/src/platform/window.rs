//! The game window (winit) and what is shown in it (OpenGL, `gl.rs`). Everything here lives
//! on the game's main thread: the game creates its window, pumps its messages and presents its
//! frames there.

use super::gl::Gl;
use super::log;
use std::cell::RefCell;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::thread::ThreadId;
use std::time::Duration;
use winit::application::ApplicationHandler;
use winit::dpi::{LogicalSize, PhysicalPosition};
use winit::event::{ElementState, MouseButton, WindowEvent};
use winit::event_loop::{ActiveEventLoop, EventLoop};
use winit::keyboard::{KeyCode, PhysicalKey};
use winit::platform::pump_events::EventLoopExtPumpEvents;
use winit::window::{CursorGrabMode, Window, WindowId};

/// Input for the game, in game terms: Windows virtual-key codes and frame pixels.
#[derive(Clone, Copy, Debug)]
pub enum Input {
    Key {
        vk: u8,
        scan: u8,
        down: bool,
        repeat: bool,
    },
    Char(u8),
    Move(i32, i32),
    /// 0 left, 1 right, 2 middle, 3 back/X1, 4 forward/X2
    Button(u8, bool),
    /// mouse wheel: lines, positive away from the user
    Wheel(i32),
    Close,
    Focus(bool),
    /// scripted only: a dword written to guest memory (address, value)
    Poke(u32, u32),
    /// scripted only: a debug cheat (`cheats::CHEATS`)
    Cheat(usize),
    /// scripted only: a control of the scripted pad (`dinput::CONTROLS`) and its value
    Pad(usize, f32),
    /// scripted only: the game's next start (`input_clock::sync`); later items wait for it
    Sync,
}

struct App {
    want: Option<String>,
    window: Option<Window>,
    gl: Option<Gl>,
    input: VecDeque<Input>,
    /// a frame shown before the window exists
    early: Option<(Vec<u32>, u32, u32)>,
    /// the overlay changed since the last screenshot
    overlay_changed: bool,
    /// an overlay is shown (a menu, a dialog): the panel (`set_panel`) waits under it
    overlay_up: bool,
    /// the picture shown came too soon after the last screenshot: shot when it stays
    unshot: bool,
    cursor: PhysicalPosition<f64>,
    /// an Alt key is held (Alt+Enter toggles fullscreen)
    alt: bool,
    shift: bool,
    focused: bool,
    /// the cursor as last set on the window: hidden and kept inside it
    cursor_caught: bool,
    /// the cursor as last set on the window: hidden
    cursor_hidden: bool,
    /// the cursor the game chose (SetCursor), and the size it was given to the window at
    /// (0: not yet)
    game_cursor: GameCursor,
    game_cursor_scale: u32,
    /// a gamepad chooses in the menu (its frame shows the item; the cursor is hidden)
    pad_focus: bool,
    /// where the next picture goes (a mark of --record, F11)
    mark_shot: Option<String>,
    /// the port's settings menu while it is open (`options`)
    options: Option<super::options::Menu>,
}

struct Host {
    event_loop: EventLoop<()>,
    app: App,
}

thread_local! {
    static HOST: RefCell<Option<Host>> = const { RefCell::new(None) };
}

/// The thread that owns the window (the game's main thread), and a frame another thread
/// presented, shown at the main thread's next pump.
static MAIN: OnceLock<ThreadId> = OnceLock::new();
static PENDING: Mutex<Option<(Vec<u32>, u32, u32)>> = Mutex::new(None);

/// A video frame to show (0RGB pixels, w x h) or None, shown at the main thread's next pump.
type VideoFrame = Option<(Vec<u32>, u32, u32)>;
static VIDEO: Mutex<Option<VideoFrame>> = Mutex::new(None);

/// An overlay set by another thread than the window's (`set_overlay`), shown at the next pump.
#[allow(clippy::type_complexity)]
static OVERLAY: Mutex<Option<Option<(Vec<u32>, u32, u32)>>> = Mutex::new(None);

/// A game's tool window drawn as a panel (`comctl`; ARGB, `dialog::OV_W` x `OV_H`): it shows
/// while no overlay (a menu, a dialog) is up. `PANEL_NEW`: changed, shown at the next pump.
static PANEL: Mutex<Option<Vec<u32>>> = Mutex::new(None);
static PANEL_NEW: AtomicBool = AtomicBool::new(false);

/// Show `px` (ARGB, `dialog::OV_W` x `OV_H`) over the game's frames wherever no overlay is, from
/// the next pump on; `None` takes it away.
pub fn set_panel(px: Option<Vec<u32>>) {
    *PANEL.lock().unwrap() = px;
    PANEL_NEW.store(true, Ordering::Relaxed);
}

/// The game hides the cursor (ShowCursor); applied at the next pump.
static CURSOR_HIDDEN: AtomicBool = AtomicBool::new(false);

/// Hide the cursor and keep it inside the window while the window has the focus (missions: the
/// mouse's buttons can be bound, and a cursor outside the window would lose them), or show it
/// again. Any thread.
pub fn hide_cursor(hidden: bool) {
    CURSOR_HIDDEN.store(hidden, Ordering::Relaxed);
}

/// A cursor of the game's own: RGBA bytes, rows from the top, and its hot spot.
pub struct CursorImage {
    pub rgba: Vec<u8>,
    pub w: u32,
    pub h: u32,
    pub hot: (u32, u32),
}

/// What SetCursor chose.
pub enum GameCursor {
    /// the system's arrow
    Arrow,
    /// no cursor over the window
    None,
    Image(CursorImage),
}

/// The cursor the game set since the last pump.
static GAME_CURSOR: Mutex<Option<GameCursor>> = Mutex::new(None);

/// Show this cursor over the window from the next pump on (any thread).
pub fn set_cursor(cursor: GameCursor) {
    *GAME_CURSOR.lock().unwrap() = Some(cursor);
}

/// `image` with every pixel `k` times as wide and high, as a cursor for winit. None when it is
/// empty, too large, or not `w * h` pixels.
fn cursor_source(image: &CursorImage, k: u32) -> Option<winit::window::CustomCursorSource> {
    let (w, h) = (image.w as usize, image.h as usize);
    let k = k.max(1) as usize;
    if w == 0 || h == 0 || image.rgba.len() != w * h * 4 {
        return None;
    }
    let mut out = Vec::with_capacity(w * h * 4 * k * k);
    for y in 0..h * k {
        let row = &image.rgba[(y / k) * w * 4..][..w * 4];
        for px in row.chunks_exact(4) {
            for _ in 0..k {
                out.extend_from_slice(px);
            }
        }
    }
    let size = |v: usize| u16::try_from(v * k).ok();
    let hot = |v: u32, n: usize| size((v as usize).min(n - 1));
    winit::window::CustomCursor::from_rgba(out, size(w)?, size(h)?, hot(image.hot.0, w)?, hot(image.hot.1, h)?)
        .ok()
}

/// The game draws its own cursor where the mouse is (a menu): the hidden cursor is not caught.
/// winit keeps a caught hidden cursor in the window's centre on Windows: only the raw motion
/// would arrive, never where the mouse is.
static CURSOR_DRAWN: AtomicBool = AtomicBool::new(false);

/// Whether the game now draws its own cursor at the mouse's place (menus) rather than taking
/// the mouse's motion (missions). Any thread; applied at the next pump.
pub fn cursor_drawn(drawn: bool) {
    CURSOR_DRAWN.store(drawn, Ordering::Relaxed);
}

pub fn on_main() -> bool {
    thread_local! {
        // asked at every Glide call: thread::current() each time cost
        static IS: bool = *MAIN.get_or_init(|| std::thread::current().id()) == std::thread::current().id();
    }
    IS.with(|m| *m)
}

/// The host for a question only. None when it is in use further up this thread's stack (a
/// menu's text asking for the display while the menu is drawn), and when there is none: the
/// launcher shows the same texts in its own window, and a second event loop panics.
fn try_with_host<R>(f: impl FnOnce(&mut Host) -> R) -> Option<R> {
    HOST.with(|h| h.try_borrow_mut().ok()?.as_mut().map(f))
}

fn with_host<R>(f: impl FnOnce(&mut Host) -> R) -> R {
    HOST.with(|h| {
        let mut h = h.borrow_mut();
        let host = h.get_or_insert_with(|| {
            #[allow(unused_mut)]
            let mut b = EventLoop::builder();
            #[cfg(windows)]
            winit::platform::windows::EventLoopBuilderExtWindows::with_any_thread(&mut b, true);
            #[cfg(all(unix, not(target_os = "android"), not(target_vendor = "apple")))]
            winit::platform::x11::EventLoopBuilderExtX11::with_any_thread(&mut b, true);
            Host {
                event_loop: b.build().expect("cannot open the window system"),
                app: App {
                    want: None,
                    window: None,
                    gl: None,
                    input: VecDeque::new(),
                    early: None,
                    overlay_changed: false,
                    overlay_up: false,
                    unshot: false,
                    cursor: PhysicalPosition::new(0.0, 0.0),
                    alt: false,
                    shift: false,
                    focused: true,
                    cursor_caught: false,
                    cursor_hidden: false,
                    game_cursor: GameCursor::Arrow,
                    game_cursor_scale: 0,
                    pad_focus: false,
                    mark_shot: None,
                    options: None,
                },
            }
        });
        f(host)
    })
}

/// Open the window (shown at the next pump).
pub fn open(title: &str) {
    if !on_main() {
        return;
    }
    with_host(|h| {
        if h.app.window.is_none() {
            h.app.want = Some(title.to_string());
        }
    });
    pump(Duration::ZERO);
}

/// Handle the window system's events, waiting up to `wait` for one.
pub fn pump(wait: Duration) {
    if !on_main() {
        return;
    }
    // the window's display for the other threads (`refresh_hz`, `display_name`)
    let _ = display();
    with_host(|h| {
        if let Some((px, w, hh)) = PENDING.lock().unwrap().take() {
            h.app.frame(&px, w, hh);
        }
        if let Some(v) = VIDEO.lock().unwrap().take() {
            if let Some(gl) = &mut h.app.gl {
                gl.video(v.as_ref().map(|(px, w, hh)| (&px[..], *w, *hh)));
                h.app.draw();
            }
        }
        if let Some(o) = OVERLAY.lock().unwrap().take() {
            h.app.show_overlay(o.as_ref().map(|(px, w, hh)| (&px[..], *w, *hh)));
        }
        if PANEL_NEW.swap(false, Ordering::Relaxed) && !h.app.overlay_up {
            h.app.show_overlay(None);
        }
        let _ = h.event_loop.pump_app_events(Some(wait), &mut h.app);
        // a title screen held for seconds after a burst of pictures: shot now
        if h.app.unshot && shot_due(false) {
            h.app.draw();
        }
        if let Some(gl) = &h.app.gl {
            keep_spare(gl);
        }
        h.app.catch_cursor();
        scripted(&mut h.app.input);
        // the game's menu bar (its pause) and the settings menu: the game stands still while
        // one is open, its clock too
        h.app.open_bar();
        h.app.options_input();
        // player 1's Start (the pause): its state and the state the game got as a key; a menu
        // takes it from the pad that works it
        static START: Mutex<(bool, bool)> = Mutex::new((false, false));
        if h.app.options.is_some() {
            let clock = super::kernel32::guest_us();
            super::force_feedback::hold(true);
            super::dinput::poll();
            let mut held = super::dinput::menu_state(OPTIONS_BUTTONS).0.buttons();
            while h.app.options.is_some() {
                h.app.catch_cursor();
                let _ = h
                    .event_loop
                    .pump_app_events(Some(Duration::from_millis(16)), &mut h.app);
                scripted(&mut h.app.input);
                h.app.options_input();
                held = h.app.options_pad(held);
            }
            // the pad's presses were the menu's, Start's too: held now (it closed the menu), it
            // is no key for the game (only its going up is); let go of while the menu was open,
            // the key the game got goes up now. Else the next Start would be no new press.
            super::dinput::forget_presses();
            super::force_feedback::hold(false);
            let held = super::dinput::current_pad(0).start();
            let mut start = START.lock().unwrap();
            start.0 = held;
            start.1 |= held;
            drop(start);
            super::kernel32::set_guest_us(clock);
        }
        if let Some(down) = super::dinput::poll() {
            START.lock().unwrap().0 = down;
        }
        pad_keys(&mut h.app.input);
        let step = super::menupad::step(&mut h.app.input);
        // Start is the Escape key (pause), or what the game says (Enter in its menus); let go
        // as the key it went down as
        let mut start = START.lock().unwrap();
        let down = if step.menu { step.start } else { start.0 };
        if down != start.1 {
            start.1 = down;
            use crate::game::PadStart;
            static START_KEY: Mutex<Option<KeyCode>> = Mutex::new(None);
            let mut k = START_KEY.lock().unwrap();
            if down {
                *k = match crate::game::game().pad_start() {
                    PadStart::Escape => Some(KeyCode::Escape),
                    PadStart::Enter => Some(KeyCode::Enter),
                    PadStart::Nothing => None,
                };
            }
            if let Some((vk, scan)) = k.and_then(vk_of) {
                h.app.input.push_back(Input::Key {
                    vk,
                    scan,
                    down,
                    repeat: false,
                });
            }
        }
        drop(start);
        h.app.pad_focus = step.focus;
        if let Some(o) = step.overlay {
            let (w, hh) = (super::dialog::OV_W as u32, super::dialog::OV_H as u32);
            h.app.show_overlay(o.as_ref().map(|px| (&px[..], w, hh)));
        }
        h.app.catch_cursor();
    });
}

/// A menu's command (the game's menu bar): wParam the command's id.
const WM_COMMAND: u32 = 0x111;

/// More buttons that take the pad's turn in the settings menu (X unbinds, LB/RB the page;
/// `options_pad`), besides `dinput`'s menu buttons.
const OPTIONS_BUTTONS: u32 = (1 << 4) | (1 << 6) | (1 << 7);

/// Every button of a pad: each takes its turn while a binding waits for one.
const ALL_BUTTONS: u32 = 0x7fff;

/// The first pad's buttons as keys while the game asks for them (`Game::pad_keys`: its menus
/// that know the keyboard); the left stick counts as the D-pad. A key goes down with its button
/// and up with it, or when the game stops asking.
fn pad_keys(input: &mut VecDeque<Input>) {
    static HELD: Mutex<Vec<KeyCode>> = Mutex::new(Vec::new());
    let map = crate::game::game().pad_keys();
    let mut held = HELD.lock().unwrap();
    if map.is_empty() && held.is_empty() {
        return;
    }
    let p = super::dinput::current_pad(0);
    let mut b = p.buttons();
    // our D-pad buttons (`dinput::CONTROLS`): Up 11, Down 12, Left 13, Right 14
    for (on, bit) in [
        (p.stick[1] < -0.5, 11),
        (p.stick[1] > 0.5, 12),
        // (a wheel's steering is no D-pad)
        (!p.wheel && p.stick[0] < -0.5, 13),
        (!p.wheel && p.stick[0] > 0.5, 14),
    ] {
        b |= (on as u32) << bit;
    }
    let mut want: Vec<KeyCode> = Vec::new();
    for &(bit, name) in map {
        match key_by_name(name) {
            Some(k) if b >> bit & 1 != 0 && !want.contains(&k) => want.push(k),
            None => log!("warn: Game::pad_keys: no key {name}"),
            _ => {}
        }
    }
    let mut push = |key: KeyCode, down: bool| {
        if let Some((vk, scan)) = vk_of(key) {
            input.push_back(Input::Key {
                vk,
                scan,
                down,
                repeat: false,
            });
        }
    };
    for &k in held.iter().filter(|k| !want.contains(k)) {
        push(k, false);
    }
    for &k in want.iter().filter(|k| !held.contains(k)) {
        push(k, true);
    }
    *held = want;
}

/// --input="9000:click@484,303 12000:Enter 15000:Up*3000": input at fixed times (ms
/// after start) for tests. `click@x,y` / `rclick@x,y` / `mclick` / `x1click` / `x2click` (frame
/// pixels, after a move there; held 100 ms or `*ms`), `move@x,y`, `wheel@n` (lines), a key held
/// 100 ms or `*ms` (Enter, Escape, Space, Tab, Up, Down, Left, Right, Ctrl, Alt, Shift,
/// Backspace, Delete, A-Z, 0-9, Numpad0-9, F1-F12, or winit's name: Minus, ShiftRight...),
/// `close` (the window's close button), `blur` / `focus` (the window loses or gets the focus),
/// `poke@511fc0=1` (a dword written to guest memory, hex address and value), a cheat by name
/// (`win`, see `cheats::CHEATS`), `text@Name` (typed characters, `_` a space), `char@0d` (one,
/// hex), `pad@A*500` (a control of the scripted pad held, `dinput::CONTROLS`), `pad@LX=-1*1000`
/// (its stick at a value, -1...1, y up). `--input=@file.txt` reads the items from a file (as
/// `--record` writes them, `record.rs`); `#` starts a comment to the end of the line.
fn scripted(input: &mut VecDeque<Input>) {
    static SCRIPT: Mutex<Option<VecDeque<(u64, Input)>>> = Mutex::new(None);
    let mut s = SCRIPT.lock().unwrap();
    let script = s.get_or_insert_with(|| parse_script(script_text()));
    // the items after a start (`sync`) wait for the game to reach it
    static PASSED: Mutex<usize> = Mutex::new(0);
    loop {
        let now = super::input_clock::ms();
        match script.front() {
            Some((_, Input::Sync)) => {
                let mut p = PASSED.lock().unwrap();
                if super::input_clock::syncs() <= *p {
                    break;
                }
                *p += 1;
                script.pop_front();
                continue;
            }
            Some(e) if e.0 <= now => {}
            _ => break,
        }
        match script.pop_front().unwrap().1 {
            Input::Poke(a, v) => super::mem().wr32(a, v),
            Input::Cheat(k) => super::cheats::request(k),
            Input::Pad(k, v) => super::dinput::script(k, v),
            Input::Move(x, y) => {
                // DirectInput's mouse moves by as much
                static LAST: Mutex<Option<(i32, i32)>> = Mutex::new(None);
                let (lx, ly) = LAST.lock().unwrap().replace((x, y)).unwrap_or((320, 240));
                super::dinput::motion(x - lx, y - ly);
                input.push_back(Input::Move(x, y));
            }
            i => input.push_back(i),
        }
    }
}

/// The script's `n`-th `sync` item (0 the first), if it has one: its time and its value
/// (`sync@hex`, the game's state there; 0 without).
pub fn script_sync(n: usize) -> Option<(u64, u32)> {
    static SYNCS: std::sync::OnceLock<Vec<(u64, u32)>> = std::sync::OnceLock::new();
    SYNCS
        .get_or_init(|| {
            script_text()
                .split_whitespace()
                .filter_map(|item| {
                    let (t, what) = item.split_once(':')?;
                    let v = match what.strip_prefix("sync") {
                        Some("") => 0,
                        Some(h) => u32::from_str_radix(h.strip_prefix('@')?, 16).ok()?,
                        None => return None,
                    };
                    Some((t.parse().ok()?, v))
                })
                .collect()
        })
        .get(n)
        .copied()
}

/// The scripted input's items (--input, or the file it names with `@`), comments removed.
/// The file `--input=@file` names, if it names one.
pub fn script_file() -> Option<String> {
    recomp::config::env("INPUT")?
        .strip_prefix('@')
        .map(str::to_string)
}

pub fn script_text() -> &'static str {
    static TEXT: OnceLock<String> = OnceLock::new();
    TEXT.get_or_init(|| {
        let Ok(v) = recomp::config::env("INPUT").ok_or(()) else {
            return String::new();
        };
        let text = match v.strip_prefix('@') {
            Some(path) => std::fs::read_to_string(path).unwrap_or_else(|e| {
                log!("INPUT: cannot read {path}: {e}");
                String::new()
            }),
            None => v,
        };
        text.lines()
            .map(|l| l.split('#').next().unwrap_or(""))
            .collect::<Vec<_>>()
            .join("\n")
    })
}

fn parse_script(text: &str) -> VecDeque<(u64, Input)> {
    let mut ev = Vec::new();
    for item in text.split_whitespace() {
        let Some((t, what)) = item.split_once(':') else {
            continue;
        };
        let Ok(t) = t.parse::<u64>() else { continue };
        let at = |s: &str| -> Option<(i32, i32)> {
            let (x, y) = s.split_once(',')?;
            Some((x.parse().ok()?, y.parse().ok()?))
        };
        if let Some(text) = what.strip_prefix("text@") {
            // typed characters (WM_CHAR), 50 ms apart; `_` is a space
            for (n, ch) in text.chars().filter(|&c| (c as u32) < 256).enumerate() {
                ev.push((
                    t + 50 * n as u64,
                    Input::Char(if ch == '_' { b' ' } else { ch as u8 }),
                ));
            }
        } else if let Some(ch) = what
            .strip_prefix("char@")
            .and_then(|h| u8::from_str_radix(h, 16).ok())
        {
            ev.push((t, Input::Char(ch)));
        } else if let Some(n) = what.strip_prefix("wheel@").and_then(|n| n.parse().ok()) {
            ev.push((t, Input::Wheel(n)));
        } else if let Some(p) = what.strip_prefix("pad@") {
            let (name, hold) = p
                .split_once('*')
                .map_or((p, 100), |(n, h)| (n, h.parse().unwrap_or(100)));
            let (name, v) = name
                .split_once('=')
                .map_or((name, 1.0), |(n, v)| (n, v.parse().unwrap_or(0.0)));
            let Some(k) = super::dinput::CONTROLS.iter().position(|&c| c == name) else {
                eprintln!(
                    "INPUT: unknown pad control {name} ({})",
                    super::dinput::CONTROLS.join(", ")
                );
                continue;
            };
            ev.push((t, Input::Pad(k, v)));
            ev.push((t + hold, Input::Pad(k, 0.0)));
        } else if let Some(p) = what.strip_prefix("poke@") {
            let hex = |s: &str| u32::from_str_radix(s, 16).ok();
            if let Some((a, v)) = p
                .split_once('=')
                .and_then(|(a, v)| Some((hex(a)?, hex(v)?)))
            {
                ev.push((t, Input::Poke(a, v)));
            }
        } else if let Some((b, xy)) = what.split_once('@') {
            let (xy, hold) = xy
                .split_once('*')
                .map_or((xy, 100), |(p, h)| (p, h.parse().unwrap_or(100)));
            let Some((x, y)) = at(xy) else { continue };
            ev.push((t, Input::Move(x, y)));
            let b = match b {
                "click" => 0,
                "rclick" => 1,
                "mclick" => 2,
                "x1click" => 3,
                "x2click" => 4,
                _ => continue,
            };
            ev.push((t + 30, Input::Button(b, true)));
            ev.push((t + 30 + hold, Input::Button(b, false)));
        } else if what == "close" {
            ev.push((t, Input::Close));
        } else if what == "sync" || what.starts_with("sync@") {
            ev.push((t, Input::Sync));
        } else if what == "blur" || what == "focus" {
            ev.push((t, Input::Focus(what == "focus")));
        } else if let Some(k) = super::cheats::find(what) {
            ev.push((t, Input::Cheat(k)));
        } else {
            let (name, hold) = what
                .split_once('*')
                .map_or((what, 100), |(n, h)| (n, h.parse().unwrap_or(100)));
            let Some((vk, scan)) = key_by_name(name).and_then(vk_of) else {
                eprintln!(
                    "INPUT: unknown key {name} (cheats: {})",
                    super::cheats::names()
                );
                continue;
            };
            ev.push((
                t,
                Input::Key {
                    vk,
                    scan,
                    down: true,
                    repeat: false,
                },
            ));
            ev.push((
                t + hold,
                Input::Key {
                    vk,
                    scan,
                    down: false,
                    repeat: false,
                },
            ));
        }
    }
    ev.sort_by_key(|e| e.0);
    ev.into()
}

const FN: [KeyCode; 12] = [
    KeyCode::F1,
    KeyCode::F2,
    KeyCode::F3,
    KeyCode::F4,
    KeyCode::F5,
    KeyCode::F6,
    KeyCode::F7,
    KeyCode::F8,
    KeyCode::F9,
    KeyCode::F10,
    KeyCode::F11,
    KeyCode::F12,
];

/// The virtual key of `Game::options_key` (the settings menu), when the game has a menu.
fn options_vk() -> Option<u8> {
    static KEY: std::sync::OnceLock<Option<u8>> = std::sync::OnceLock::new();
    *KEY.get_or_init(|| {
        if crate::game::game().options().is_empty() {
            return None;
        }
        let name = crate::game::game().options_key();
        let key = key_by_name(name).and_then(vk_of).map(|k| k.0);
        if key.is_none() && !name.is_empty() {
            log!("options_key: unknown key {name}");
        }
        key
    })
}

/// The key of `Game::fps_key`.
fn fps_key() -> Option<KeyCode> {
    static KEY: std::sync::OnceLock<Option<KeyCode>> = std::sync::OnceLock::new();
    *KEY.get_or_init(|| {
        let name = crate::game::game().fps_key();
        let key = key_by_name(name);
        if key.is_none() && !name.is_empty() {
            log!("fps_key: unknown key {name}");
        }
        key
    })
}

fn key_by_name(n: &str) -> Option<KeyCode> {
    use KeyCode::*;
    const LETTERS: [KeyCode; 26] = [
        KeyA, KeyB, KeyC, KeyD, KeyE, KeyF, KeyG, KeyH, KeyI, KeyJ, KeyK, KeyL, KeyM, KeyN, KeyO,
        KeyP, KeyQ, KeyR, KeyS, KeyT, KeyU, KeyV, KeyW, KeyX, KeyY, KeyZ,
    ];
    const DIGITS: [KeyCode; 10] = [
        Digit0, Digit1, Digit2, Digit3, Digit4, Digit5, Digit6, Digit7, Digit8, Digit9,
    ];
    const PAD: [KeyCode; 10] = [
        Numpad0, Numpad1, Numpad2, Numpad3, Numpad4, Numpad5, Numpad6, Numpad7, Numpad8, Numpad9,
    ];
    let b = n.as_bytes();
    if b.len() == 1 && b[0].is_ascii_alphabetic() {
        return Some(LETTERS[(b[0].to_ascii_uppercase() - b'A') as usize]);
    }
    if b.len() == 1 && b[0].is_ascii_digit() {
        return Some(DIGITS[(b[0] - b'0') as usize]);
    }
    if let Some(d) = n
        .strip_prefix("Numpad")
        .and_then(|d| d.parse::<usize>().ok())
    {
        return PAD.get(d).copied();
    }
    if let Some(d) = n.strip_prefix('F').and_then(|d| d.parse::<usize>().ok()) {
        return FN.get(d.wrapping_sub(1)).copied();
    }
    match n {
        "Return" => return Some(Enter),
        "Esc" => return Some(Escape),
        _ => {}
    }
    SHORT
        .iter()
        .find(|s| s.0 == n)
        .map(|s| s.1)
        .or_else(|| OTHER.into_iter().find(|k| format!("{k:?}") == n))
}

/// Keys with a short name in --input besides letters, digits, Numpad<n> and F<n>.
const SHORT: [(&str, KeyCode); 13] = [
    ("Enter", KeyCode::Enter),
    ("Escape", KeyCode::Escape),
    ("Space", KeyCode::Space),
    ("Tab", KeyCode::Tab),
    ("Up", KeyCode::ArrowUp),
    ("Down", KeyCode::ArrowDown),
    ("Left", KeyCode::ArrowLeft),
    ("Right", KeyCode::ArrowRight),
    ("Ctrl", KeyCode::ControlLeft),
    ("Alt", KeyCode::AltLeft),
    ("Shift", KeyCode::ShiftLeft),
    ("Backspace", KeyCode::Backspace),
    ("Delete", KeyCode::Delete),
];

/// The other keys the game gets (`vk_of`), by winit's name.
const OTHER: [KeyCode; 26] = {
    use KeyCode::*;
    [
        NumpadEnter,
        ShiftRight,
        ControlRight,
        AltRight,
        Insert,
        Home,
        End,
        PageUp,
        PageDown,
        NumpadAdd,
        NumpadSubtract,
        NumpadMultiply,
        NumpadDivide,
        NumpadDecimal,
        Minus,
        Equal,
        Comma,
        Period,
        Slash,
        Semicolon,
        Quote,
        BracketLeft,
        BracketRight,
        Backslash,
        Backquote,
        Pause,
    ]
};

/// The --input name of the key with this virtual-key and scan code (`record.rs`).
pub fn key_name(vk: u8, scan: u8) -> Option<String> {
    let mut names: Vec<String> = SHORT.iter().map(|s| s.0.to_string()).collect();
    names.extend(
        (b'A'..=b'Z')
            .chain(b'0'..=b'9')
            .map(|c| (c as char).to_string()),
    );
    names.extend((0..10).map(|d| format!("Numpad{d}")));
    names.extend((1..=12).map(|d| format!("F{d}")));
    names.extend(OTHER.iter().map(|k| format!("{k:?}")));
    names
        .into_iter()
        .find(|n| key_by_name(n).and_then(vk_of) == Some((vk, scan)))
}

/// The next input event, if any (call `pump` first).
pub fn next_input() -> Option<Input> {
    if !on_main() {
        return None;
    }
    with_host(|h| h.app.input.pop_front())
}

/// Show a frame of 0RGB pixels, scaled to the window with its aspect kept.
pub fn present(pixels: &[u32], w: u32, h: u32) {
    if !on_main() {
        *PENDING.lock().unwrap() = Some((pixels.to_vec(), w, h));
        return;
    }
    with_host(|host| host.app.frame(pixels, w, h));
}

/// Run `f` with an OpenGL context: the window's on its thread, else a context of this thread's
/// sharing the window's objects (`gl_here`). None before the window exists.
pub fn with_gl<R>(f: impl FnOnce(&glow::Context) -> R) -> Option<R> {
    if on_main() {
        return with_host(|h| h.app.gl.as_ref().map(|g| f(&g.gl)));
    }
    SHARED.with_borrow(|sh| sh.as_ref().map(|s| f(&s.gl)))
}

thread_local! {
    /// this thread's context sharing the window's (not the window's thread)
    static SHARED: RefCell<Option<super::gl::Shared>> = const { RefCell::new(None) };
}

/// Contexts sharing the window's, made by the window's thread ahead (it may be busy with the
/// game when another thread first draws), and whether one is wanted.
static SPARE: Mutex<Vec<super::gl::SharedParts>> = Mutex::new(Vec::new());
static SPARE_CV: std::sync::Condvar = std::sync::Condvar::new();
static WINDOW_UP: AtomicBool = AtomicBool::new(false);

/// Whether this thread can draw: the window's thread once the window exists; another thread
/// once it has its own shared context (taken from `SPARE`, waiting for the window's thread to
/// make one if none is left). Call it before taking a lock the window's thread may want.
pub fn gl_here() -> bool {
    if on_main() {
        return with_host(|h| h.app.gl.is_some());
    }
    if SHARED.with_borrow(|s| s.is_some()) {
        return true;
    }
    if !WINDOW_UP.load(Ordering::Relaxed) {
        return false;
    }
    let mut spare = SPARE.lock().unwrap();
    loop {
        if CLOSING.load(Ordering::SeqCst) {
            return false;
        }
        if let Some(p) = spare.pop() {
            drop(spare);
            SHARED.set(Some(p.make_current()));
            return true;
        }
        // made at the window thread's next pump
        spare = SPARE_CV
            .wait_timeout(spare, Duration::from_millis(50))
            .unwrap()
            .0;
    }
}

/// Does this thread have its GL context already (the window's thread, or one sharing it)?
pub fn gl_ready_here() -> bool {
    on_main() || SHARED.with_borrow(|s| s.is_some())
}

/// The window's thread: one context sharing its own kept ready for another thread.
fn keep_spare(gl: &Gl) {
    let mut spare = SPARE.lock().unwrap();
    if spare.is_empty() && !CLOSING.load(Ordering::SeqCst) {
        spare.push(gl.share());
        SPARE_CV.notify_all();
    }
}

/// The program is ending (`close_gl`): no new GL contexts, no more pictures.
static CLOSING: AtomicBool = AtomicBool::new(false);

/// Before the process ends (Windows): every OpenGL context deleted by its own thread once the
/// GPU is done with it. TerminateProcess left them all to Windows (measured on NVIDIA: 9 GPU
/// contexts and 6 hardware queues open), and its clean-up of a queue still in use was a blue
/// screen (POD's issue #14: 0x119 with 0x3000, dxgkrnl's DestroyDxgProcess, dxgmms2's
/// VidSchTerminateHwQueue; hardware-accelerated GPU scheduling). The game's other threads end
/// here too. Waits a second at most for each step: a thread stuck in a driver keeps its own.
pub fn close_gl() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    if !cfg!(windows) || !WINDOW_UP.load(Ordering::Relaxed) {
        return;
    }
    ONCE.call_once(|| {
        {
            // under the lock: the present thread looks at it before it waits
            let _p = PRESENTER.lock().unwrap_or_else(|e| e.into_inner());
            CLOSING.store(true, Ordering::SeqCst);
            PRESENT_CV.notify_all();
        }
        super::without_turn(|| {
            super::end_other_threads();
            close_here();
            // the window belongs to another thread, ended above: it closes its own
            let until = std::time::Instant::now() + Duration::from_secs(1);
            while WINDOW_UP.load(Ordering::Relaxed) && std::time::Instant::now() < until {
                std::thread::sleep(Duration::from_millis(1));
            }
        });
    });
}

/// The calling thread draws no more (it was ended, or the program ends): its GL context is
/// deleted; the window's too when the program ends, after those sharing it.
pub fn close_here() {
    if let Some(s) = SHARED.take() {
        s.close();
    }
    if !CLOSING.load(Ordering::SeqCst) || !on_main() {
        return;
    }
    SPARE.lock().unwrap_or_else(|e| e.into_inner()).clear();
    let left = super::gl::wait_shared_closed(Duration::from_secs(1));
    if left > 0 {
        // the window's surface is still theirs
        log!("warn: {left} GL contexts still in use at the end");
    } else if let Some(gl) = try_with_host(|h| h.app.gl.take()).flatten() {
        gl.close();
    }
    WINDOW_UP.store(false, Ordering::Relaxed);
}

/// The window's size as its thread drew last (for other threads).
static SIZE: Mutex<(u32, u32)> = Mutex::new((0, 0));

/// Show a texture something rendered (first row at the bottom), w x h, with a gamma: a copy
/// of it is handed to the present thread (`present_later`), unless `--present=0` (then
/// the window's thread shows it; another thread's pictures always go to the present thread).
pub fn show_texture(tex: glow::Texture, w: u32, h: u32, gamma: f32) {
    super::stats::picture();
    if !on_main() {
        let size = *SIZE.lock().unwrap();
        let Some(look) = super::gl::look_with((tex, w, h, false, gamma), size)
            .filter(|_| size.0 > 0 && size.1 > 0)
        else {
            return;
        };
        let staged = SHARED.with_borrow(|sh| {
            let s = sh.as_ref()?;
            super::gl::stage(&s.gl, s.copy_fbo, tex, w, h)
        });
        let Some((copy, fence, slot)) = staged else {
            return;
        };
        // the window's thread shows it too when it draws next (a resize, the overlay)
        *OTHER_SHOWN.lock().unwrap() = Some((copy, w, h, false, gamma));
        let mut look = look;
        look.shown = (copy, w, h, false, gamma);
        present_later(Job {
            look,
            fence,
            slot,
            shot: shot_due(false),
        });
        return;
    }
    with_host(|host| {
        let app = &mut host.app;
        let (Some(win), Some(gl)) = (&app.window, &mut app.gl) else {
            return;
        };
        let size = win.inner_size();
        *OTHER_SHOWN.lock().unwrap() = None;
        if !present_thread() || app.mark_shot.is_some() || size.width == 0 || size.height == 0 {
            gl.shown = (tex, w, h, false, gamma);
            app.draw();
            return;
        }
        let Some((copy, fence, slot)) = super::gl::stage(&gl.gl, gl.copy_fbo, tex, w, h) else {
            return;
        };
        gl.shown = (copy, w, h, false, gamma);
        let shot = shot_due(app.overlay_changed);
        app.overlay_changed &= !shot;
        let job = Job {
            look: gl.look(size.width, size.height),
            fence,
            slot,
            shot,
        };
        present_later(job);
    });
}

/// A picture another thread showed since the window's thread drew (it shows that one when it
/// draws next).
static OTHER_SHOWN: Mutex<Option<(glow::Texture, u32, u32, bool, f32)>> = Mutex::new(None);

/// Whether pictures rendered by Glide are shown by the present thread (`--present=0`:
/// by the game's thread, as before).
fn present_thread() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| recomp::config::env("PRESENT").is_none_or(|v| v != "0"))
}

/// A picture for the present thread: what to draw, the fence of its copy and the copy's slot,
/// whether a screenshot is due.
struct Job {
    look: super::gl::Look,
    fence: super::gl::Fence,
    slot: usize,
    shot: bool,
}

/// How often the window's thread drew into the window itself (`App::draw`).
static WINDOW_DRAWN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// The present thread's next picture, and whether it is drawing one.
static PRESENTER: Mutex<(Option<Job>, bool)> = Mutex::new((None, false));
static PRESENT_CV: std::sync::Condvar = std::sync::Condvar::new();
static PRESENT_THREAD: std::sync::Once = std::sync::Once::new();

/// Hand a picture to the present thread (made with the window, `start_present`), after the
/// one before is shown. The game thread swapping itself waited 0.4 to 0.7 ms in the driver at
/// each swap (Nuclear Strike: ~15% of its time at 200 fps, also with all effects off); now it
/// only copies the picture on the GPU and goes on.
fn present_later(job: Job) {
    let mut p = PRESENTER.lock().unwrap();
    while p.0.is_some() || p.1 {
        p = PRESENT_CV.wait(p).unwrap();
    }
    if CLOSING.load(Ordering::SeqCst) {
        return;
    }
    p.0 = Some(job);
    PRESENT_CV.notify_all();
}

/// The present thread, with a context sharing the window's.
fn start_present(gl: &Gl) {
    PRESENT_THREAD.call_once(|| {
        let parts = gl.share();
        std::thread::Builder::new()
            .name("present".into())
            .spawn(move || present_loop(parts))
            .expect("present thread");
    });
}

/// Wait until the present thread has shown the picture handed to it (before the window's
/// thread draws into the window itself or resizes it).
pub fn present_wait() {
    let mut p = PRESENTER.lock().unwrap();
    while p.0.is_some() || p.1 {
        p = PRESENT_CV.wait(p).unwrap();
    }
}

fn present_loop(parts: super::gl::SharedParts) {
    #[cfg(windows)]
    unsafe {
        use windows_sys::Win32::System::Threading::{
            GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_HIGHEST,
        };
        SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST);
    }
    let mut sh = parts.make_current();
    // a picture shown without a screenshot (too soon after the last one): when it stays
    // (a title screen held for seconds after a burst of presents), it is shot later
    // (its look, and the window's own drawings then: one since, e.g. a dialog over the paused
    // game, is newer and was shot by the window's thread)
    let mut unshot: Option<(super::gl::Look, u64)> = None;
    loop {
        let job = {
            let mut p = PRESENTER.lock().unwrap();
            if p.0.is_none() {
                if let Some((look, drawn)) = unshot.take() {
                    p = PRESENT_CV
                        .wait_timeout(p, SHOT_EVERY.max(shot_every()))
                        .unwrap()
                        .0;
                    if p.0.is_none() {
                        drop(p);
                        if WINDOW_DRAWN.load(Ordering::Relaxed) != drawn {
                            continue;
                        }
                        if shot_due(false) {
                            if let Some((px, pw, ph)) = sh.shoot(&look) {
                                write_shot(&px, pw, ph);
                            }
                        } else {
                            unshot = Some((look, drawn));
                        }
                        continue;
                    }
                }
            }
            while p.0.is_none() {
                if CLOSING.load(Ordering::SeqCst) {
                    drop(p);
                    sh.close();
                    return;
                }
                p = PRESENT_CV.wait(p).unwrap();
            }
            p.1 = true;
            p.0.take().unwrap()
        };
        if let Some((px, pw, ph)) = sh.present(&job.look, job.fence, job.slot, job.shot) {
            write_shot(&px, pw, ph);
        }
        unshot = (!job.shot && shot_path().is_some())
            .then(|| (job.look, WINDOW_DRAWN.load(Ordering::Relaxed)));
        PRESENTER.lock().unwrap().1 = false;
        PRESENT_CV.notify_all();
    }
}

/// --shot=file.png: the picture shown is written there (as the window shows it), at most
/// every half second, and at every change of the overlay (for checks without looking). A
/// `{t}` in the name is replaced by the time since start in ms (as in --input), a `{n}` by the
/// screenshot's number, so every picture is kept.
fn shot_path() -> Option<&'static String> {
    static PATH: OnceLock<Option<String>> = OnceLock::new();
    PATH.get_or_init(|| recomp::config::env("SHOT").ok_or(()).ok())
        .as_ref()
}

static LAST_SHOT: Mutex<Option<std::time::Instant>> = Mutex::new(None);

/// The least time between two screenshots.
const SHOT_EVERY: Duration = Duration::from_millis(500);

/// `--shot-every=ms`: the least time between two screenshots (0: every picture shown, to look
/// at motion picture by picture); half a second without it.
fn shot_every() -> Duration {
    static EVERY: OnceLock<Duration> = OnceLock::new();
    *EVERY.get_or_init(|| {
        recomp::config::env("SHOT_EVERY")
            .and_then(|v| v.parse().ok())
            .map_or(SHOT_EVERY, Duration::from_millis)
    })
}

/// `--shot-from=ms`: no screenshots before this time since the start (with `--shot-every`
/// for a short stretch of pictures).
fn shot_started() -> bool {
    static FROM: OnceLock<u128> = OnceLock::new();
    let from = *FROM.get_or_init(|| {
        recomp::config::env("SHOT_FROM")
            .and_then(|v| v.parse().ok())
            .unwrap_or(0)
    });
    super::kernel32::start_time().elapsed().as_millis() >= from
}

fn shot_due(force: bool) -> bool {
    shot_path().is_some()
        && shot_started()
        && (force
            || LAST_SHOT
                .lock()
                .unwrap()
                .is_none_or(|t| t.elapsed() >= shot_every()))
}

fn write_shot(px: &[u32], w: u32, h: u32) {
    *LAST_SHOT.lock().unwrap() = Some(std::time::Instant::now());
    if let Some(path) = shot_path() {
        static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let t = super::kernel32::start_time().elapsed().as_millis();
        let name = path
            .replace("{t}", &format!("{t:06}"))
            .replace("{n}", &format!("{n:05}"));
        let _ = std::fs::write(name, png(px, w, h));
    }
}

/// An uncompressed PNG of 0RGB pixels.
fn png(pixels: &[u32], w: u32, h: u32) -> Vec<u8> {
    fn crc(data: &[u8]) -> u32 {
        let mut c = !0u32;
        for &b in data {
            c ^= b as u32;
            for _ in 0..8 {
                c = if c & 1 != 0 {
                    0xedb8_8320 ^ (c >> 1)
                } else {
                    c >> 1
                };
            }
        }
        !c
    }
    fn chunk(out: &mut Vec<u8>, kind: &[u8], data: &[u8]) {
        out.extend((data.len() as u32).to_be_bytes());
        let start = out.len();
        out.extend(kind);
        out.extend(data);
        let c = crc(&out[start..]);
        out.extend(c.to_be_bytes());
    }
    let mut raw = Vec::with_capacity(((w * 3 + 1) * h) as usize);
    for row in pixels.chunks(w as usize).take(h as usize) {
        raw.push(0);
        for p in row {
            raw.extend([(p >> 16) as u8, (p >> 8) as u8, *p as u8]);
        }
    }
    // zlib stream of stored deflate blocks
    let mut z = vec![0x78, 0x01];
    let blocks: Vec<&[u8]> = raw.chunks(0xffff).collect();
    for (k, b) in blocks.iter().enumerate() {
        z.push((k + 1 == blocks.len()) as u8);
        z.extend((b.len() as u16).to_le_bytes());
        z.extend((!(b.len() as u16)).to_le_bytes());
        z.extend(*b);
    }
    let (mut a, mut b) = (1u32, 0u32);
    for &x in &raw {
        a = (a + x as u32) % 65521;
        b = (b + a) % 65521;
    }
    z.extend((b << 16 | a).to_be_bytes());
    let mut out = vec![0x89, b'P', b'N', b'G', 13, 10, 0x1a, 10];
    let mut ihdr = Vec::new();
    ihdr.extend(w.to_be_bytes());
    ihdr.extend(h.to_be_bytes());
    ihdr.extend([8, 2, 0, 0, 0]);
    chunk(&mut out, b"IHDR", &ihdr);
    chunk(&mut out, b"IDAT", &z);
    chunk(&mut out, b"IEND", &[]);
    out
}

/// Draw `pixels` (ARGB, w x h) over the game's frames, stretched to the frame's area; `None`
/// removes it.
pub fn set_overlay(overlay: Option<(Vec<u32>, u32, u32)>) {
    if !on_main() {
        // a dialog another thread of the game opened (Granny's load and save): at the next pump
        *OVERLAY.lock().unwrap() = Some(overlay);
        return;
    }
    *OVERLAY.lock().unwrap() = None;
    with_host(|h| {
        h.app
            .show_overlay(overlay.as_ref().map(|(px, w, hh)| (&px[..], *w, *hh)))
    });
}

/// Show a video frame (0RGB, w x h) over the game's frames, as large as fits the window and
/// centred; `None` removes it. Any thread; shown at the next pump.
pub fn set_video(frame: VideoFrame) {
    *VIDEO.lock().unwrap() = Some(frame);
}

/// The game's own screen size while it draws through a 3D API at the window's resolution
/// (Glide): input positions are in its pixels, not the picture's.
static SCREEN: Mutex<Option<(u32, u32)>> = Mutex::new(None);

/// Set while a Glide screen is open (`None` when closed).
pub fn set_screen(size: Option<(u32, u32)>) {
    *SCREEN.lock().unwrap() = size;
}

/// Size of the last frame shown, or the game's screen (`set_screen`): input positions are in
/// its pixels.
pub fn frame_size() -> (u32, u32) {
    if let Some(s) = *SCREEN.lock().unwrap() {
        return s;
    }
    if !on_main() {
        return (640, 480);
    }
    with_host(|h| {
        h.app
            .gl
            .as_ref()
            .map_or((640, 480), |g| (g.shown.1, g.shown.2))
    })
}

/// The window's drawable size in pixels (1280x960 before it exists).
pub fn window_size() -> (u32, u32) {
    if !on_main() {
        let s = *SIZE.lock().unwrap();
        return if s.0 > 0 && s.1 > 0 { s } else { (1280, 960) };
    }
    with_host(|h| {
        h.app
            .window
            .as_ref()
            .map(|w| w.inner_size())
            .filter(|s| s.width > 0 && s.height > 0)
            .map_or((1280, 960), |s| (s.width, s.height))
    })
}

/// The display the window is on: its size and the sizes of its video modes (largest first,
/// at least 640x480).
pub fn display_modes() -> ((u32, u32), Vec<(u32, u32)>) {
    let none = ((1280, 960), Vec::new());
    if !on_main() {
        return none;
    }
    with_host(|h| {
        let Some(m) = h.app.window.as_ref().and_then(|w| w.current_monitor()) else {
            return none;
        };
        let desktop = (m.size().width, m.size().height);
        let mut modes: Vec<(u32, u32)> = m
            .video_modes()
            .map(|v| (v.size().width, v.size().height))
            .filter(|&(w, h)| w >= 640 && h >= 480)
            .collect();
        modes.sort_unstable_by(|a, b| b.cmp(a));
        modes.dedup();
        (desktop, modes)
    })
}

/// The refresh rate the desktop's compositor keeps (Hz): the main display's, for the log. Never
/// to pace by (LESSONS, Vsync; `vblank::grid` has the refreshes of the window's display).
#[cfg(windows)]
pub fn compositor_hz() -> Option<f64> {
    use windows_sys::Win32::Graphics::Dwm::{DWM_TIMING_INFO, DwmGetCompositionTimingInfo};
    use windows_sys::Win32::System::Performance::QueryPerformanceFrequency;
    let mut info: DWM_TIMING_INFO = unsafe { std::mem::zeroed() };
    info.cbSize = std::mem::size_of::<DWM_TIMING_INFO>() as u32;
    let mut freq = 0i64;
    let ok = unsafe {
        DwmGetCompositionTimingInfo(std::ptr::null_mut(), &mut info) == 0
            && QueryPerformanceFrequency(&mut freq) != 0
    };
    (ok && info.qpcRefreshPeriod > 0).then(|| freq as f64 / info.qpcRefreshPeriod as f64)
}

#[cfg(not(windows))]
pub fn compositor_hz() -> Option<f64> {
    None
}

/// The refresh rate of the display the window is on (Hz), looked up again every 2 s (it
/// changes when the window moves to another display). None when unknown, or when not yet
/// looked up on the window's thread (other threads get the last value; `pump` looks it up).
pub fn refresh_hz() -> Option<f64> {
    display().hz
}

/// Is the window fullscreen on its display? As `refresh_hz` from any thread, up to 2 s old.
pub fn fills_display() -> bool {
    display().full
}

/// The name of the display the window is on (Windows: `\\\\.\\DISPLAY1`), known as `refresh_hz` is.
pub fn display_name() -> Option<String> {
    display().name
}

/// What is known of the window and its display (`display`).
#[derive(Clone, Default, PartialEq)]
struct Display {
    /// the display's refresh rate (`refresh_hz`)
    hz: Option<f64>,
    name: Option<String>,
    /// it is the main display
    main: bool,
    /// the window is fullscreen on it
    full: bool,
}

/// The window's display, looked up again every 2 s (`refresh_hz`).
fn display() -> Display {
    static LAST: Mutex<Option<(std::time::Instant, Display)>> = Mutex::new(None);
    let mut last = LAST.lock().unwrap();
    if let Some((at, seen)) = &*last {
        if at.elapsed() < Duration::from_secs(2) || !on_main() {
            return seen.clone();
        }
    } else if !on_main() {
        return Display::default();
    }
    let looked = try_with_host(|h| {
        let Some(w) = h.app.window.as_ref() else {
            return (None, None, false, false);
        };
        let m = w.current_monitor();
        let main = m.is_some() && m == w.primary_monitor();
        let full = w.fullscreen().is_some();
        let hz = m.as_ref().and_then(|m| m.refresh_rate_millihertz());
        (hz, m.and_then(|m| m.name()), main, full)
    });
    // the host busy (asked from inside a menu) or not there (the launcher): the last value
    let Some((hz, name, main, full)) = looked else {
        return last
            .as_ref()
            .map_or(Display::default(), |(_, seen)| seen.clone());
    };
    let hz = hz
        .filter(|&mhz| mhz >= 20_000)
        .map(|mhz| mhz as f64 / 1000.0);
    if last
        .as_ref()
        .is_none_or(|(_, old)| old.hz != hz || old.main != main)
    {
        log!(
            "display: refresh rate {}{}",
            hz.map_or("unknown".into(), |hz| format!("{hz:.3} Hz")),
            if main { "" } else { ", not the main display" }
        );
    }
    let seen = Display {
        hz,
        name,
        main,
        full,
    };
    *last = Some((std::time::Instant::now(), seen.clone()));
    seen
}

/// Is the window fullscreen?
pub fn is_fullscreen() -> bool {
    on_main()
        && with_host(|h| {
            h.app
                .window
                .as_ref()
                .is_some_and(|w| w.fullscreen().is_some())
        })
}

/// Borderless fullscreen on the window's display, or a window again.
pub fn set_fullscreen(on: bool) {
    // fullscreen takes the focus: never in the background (test runs)
    if !on_main() || crate::splash::background() {
        return;
    }
    with_host(|h| {
        if let Some(w) = &h.app.window {
            if w.fullscreen().is_some() != on {
                w.set_fullscreen(on.then_some(winit::window::Fullscreen::Borderless(None)));
            }
        }
    });
}

/// Give the window this inner size (unless it is fullscreen).
pub fn set_window_size(w: u32, h: u32) {
    if !on_main() {
        return;
    }
    with_host(|host| {
        if let Some(win) = host
            .app
            .window
            .as_ref()
            .filter(|w| w.fullscreen().is_none())
        {
            let _ = win.request_inner_size(winit::dpi::PhysicalSize::new(w, h));
        }
    });
}

/// The 4:3 part in the middle of a frame of w x h, where dialogs are shown: x offset and width.
pub fn overlay_span(w: u32, h: u32) -> (u32, u32) {
    let ow = w.min(h * 4 / 3);
    ((w - ow) / 2, ow)
}

/// Where a frame of w x h lands in a window of ww x wh: offset and scale.
pub fn fit(w: u32, h: u32, ww: u32, wh: u32) -> (f64, f64, f64) {
    let whole = super::display::scaling() == super::display::Scaling::Whole;
    fit_as(w, h, ww, wh, whole)
}

/// `fit`, with whole factors only (`display::Scaling::Whole`) or any.
fn fit_as(w: u32, h: u32, ww: u32, wh: u32, whole: bool) -> (f64, f64, f64) {
    let mut s = (ww as f64 / w as f64).min(wh as f64 / h as f64);
    let whole = whole && s > 1.0;
    if whole {
        s = s.floor();
    }
    let (x, y) = (
        (ww as f64 - w as f64 * s) / 2.0,
        (wh as f64 - h as f64 * s) / 2.0,
    );
    // whole factors need whole offsets too, or every pixel lies across two of the window's
    if whole { (x.floor(), y.floor(), s) } else { (x, y, s) }
}

impl App {
    /// The settings menu's input from the queue: its key opens and closes it; while it is
    /// open the rest goes to it, but keys and buttons going up (and the window's close and
    /// focus) are left for the game.
    fn options_input(&mut self) {
        let Some(key) = options_vk() else {
            return;
        };
        if self.options.is_none()
            && !self
                .input
                .iter()
                .any(|i| matches!(i, Input::Key { vk, .. } if *vk == key))
        {
            return;
        }
        let was = self.options.is_some();
        // drawn again only when something reached it: the present thread may be drawing the
        // game's pictures under it all the time
        let mut changed = false;
        let mut rest = VecDeque::new();
        let mut actions = Vec::new();
        while let Some(i) = self.input.pop_front() {
            if let Input::Key {
                vk, down, repeat, ..
            } = i
            {
                if vk == key {
                    if down && !repeat {
                        self.toggle_options();
                        changed = true;
                    }
                    continue;
                }
            }
            let Some(m) = &mut self.options else {
                rest.push_back(i);
                continue;
            };
            let i = match i {
                Input::Close => {
                    self.options = None;
                    rest.push_back(i);
                    continue;
                }
                Input::Key { down: false, .. } | Input::Button(_, false) | Input::Focus(_) => {
                    rest.push_back(i);
                    continue;
                }
                // the game's screen is the overlay's 4:3
                Input::Move(x, y) => {
                    let (sw, sh) = SCREEN.lock().unwrap().unwrap_or((640, 480));
                    Input::Move(
                        x * super::dialog::OV_W / sw.max(1) as i32,
                        y * super::dialog::OV_H / sh.max(1) as i32,
                    )
                }
                i => i,
            };
            changed = true;
            if m.input(&i, &mut actions).is_err() {
                let m = self.options.take();
                self.left(m);
            }
        }
        self.input = rest;
        for a in actions {
            self.options_action(a);
        }
        match &self.options {
            Some(m) if changed => {
                let px = m.render(crate::game::game().options_key());
                self.set_overlay(Some(px));
            }
            Some(_) => {}
            None if was => self.set_overlay(None),
            None => {}
        }
    }

    /// The pads while the settings menu is open: each button pressed (since `held`) goes to it;
    /// Start closes it (a row waiting takes it: control 15). Returns the buttons held now.
    fn options_pad(&mut self, held: u32) -> u32 {
        use super::options::PadMenu;
        let start = super::dinput::poll() == Some(true);
        // a row waiting takes any button, the menu only its own
        let capturing = self.options.as_ref().is_some_and(|m| m.capturing());
        let buttons = if capturing { ALL_BUTTONS } else { OPTIONS_BUTTONS };
        let now = super::dinput::menu_state(buttons).0.buttons();
        let Some(m) = &mut self.options else {
            return now;
        };
        let mut actions = Vec::new();
        // a control just learned: its press (a wheel's button) is not the menu's
        let learned = m.learn();
        let mut open = !start || capturing;
        if start && capturing && !learned {
            let _ = m.pad(15, PadMenu::None, &mut actions);
        }
        let pressed = if learned { 0 } else { now & !held };
        for b in (0..15).filter(|&b| pressed >> b & 1 != 0) {
            // our button numbers (`dinput::CONTROLS`)
            let what = match b {
                11 => PadMenu::Up,
                12 => PadMenu::Down,
                13 => PadMenu::Left,
                14 => PadMenu::Right,
                3 => PadMenu::Enter,
                2 => PadMenu::Back,
                4 => PadMenu::Unbind,
                6 => PadMenu::PageUp,
                7 => PadMenu::PageDown,
                _ => PadMenu::None,
            };
            if open && m.pad(b, what, &mut actions).is_err() {
                open = false;
            }
        }
        if !open {
            let m = self.options.take();
            self.left(m);
        }
        for a in actions {
            self.options_action(a);
        }
        if now != held || !open || learned || start {
            match &self.options {
                Some(m) => {
                    let px = m.render(crate::game::game().options_key());
                    self.set_overlay(Some(px));
                }
                None => self.set_overlay(None),
            }
        }
        now
    }

    fn toggle_options(&mut self) {
        match self.options.take() {
            // over the game's menu bar: the settings, the bar again after them
            Some(m) if m.is_bar() => super::menu::show_bar_again(),
            Some(_) => return,
            None => {}
        }
        let display = self
            .window
            .as_ref()
            .and_then(|w| w.current_monitor())
            .map_or((u32::MAX, u32::MAX), |m| (m.size().width, m.size().height));
        let full = self
            .window
            .as_ref()
            .is_some_and(|w| w.fullscreen().is_some());
        self.options = Some(super::options::Menu::new(
            crate::game::game().options(),
            display,
            full,
        ));
    }

    /// The game's menu bar, once it sets one (`Game::menu_bar`), unless a menu or dialog is up.
    fn open_bar(&mut self) {
        use super::options::{Menu, Page, Row};
        let crate::game::MenuBar::Shown { hidden, .. } = crate::game::game().menu_bar() else {
            return;
        };
        if self.options.is_some() || super::dialog::any_open() {
            return;
        }
        let Some((hwnd, menus)) = super::menu::new_bar() else {
            return;
        };
        let pages: Vec<Page> = menus
            .into_iter()
            .map(|m| Page {
                title: m.title,
                rows: m
                    .items
                    .into_iter()
                    .filter(|(_, id)| !hidden.contains(id))
                    .map(|(text, id)| {
                        Row::command(text, move || super::user32::post(hwnd, WM_COMMAND, id, 0))
                    })
                    .collect(),
            })
            .collect();
        if pages.is_empty() {
            return;
        }
        let m = Menu::bar(pages);
        let px = m.render(crate::game::game().options_key());
        self.options = Some(m);
        self.set_overlay(Some(px));
    }

    /// A menu closed: the game's menu bar left without a command chooses its way back
    /// (`MenuBar::Shown`), or shows again.
    fn left(&mut self, m: Option<super::options::Menu>) {
        use crate::game::MenuBar;
        if !m.is_some_and(|m| m.is_bar() && !m.chosen()) {
            return;
        }
        match crate::game::game().menu_bar() {
            MenuBar::Shown { back: Some(id), .. } => {
                if let Some(hwnd) = super::menu::bar_window() {
                    super::user32::post(hwnd, WM_COMMAND, id, 0);
                }
            }
            _ => super::menu::show_bar_again(),
        }
    }

    fn options_action(&mut self, a: super::options::Action) {
        use super::options::Action;
        let Some(win) = &self.window else { return };
        match a {
            Action::Fullscreen(on) => {
                win.set_fullscreen(on.then_some(winit::window::Fullscreen::Borderless(None)));
                super::display::remember_fullscreen(on);
            }
            Action::Window(size) => {
                super::display::remember_chosen(size);
                if let Some((w, h)) = size.filter(|_| win.fullscreen().is_none()) {
                    let _ = win.request_inner_size(winit::dpi::PhysicalSize::new(w, h));
                }
            }
        }
    }

    /// The overlay (ARGB, `dialog::OV_W` x `OV_H`), drawn at once.
    fn set_overlay(&mut self, px: Option<Vec<u32>>) {
        let (w, h) = (super::dialog::OV_W as u32, super::dialog::OV_H as u32);
        self.show_overlay(px.as_ref().map(|p| (&p[..], w, h)));
    }

    /// The picture over the game's frames (ARGB, w x h), drawn at once: the overlay, or while
    /// there is none the panel of a game's tool window (`set_panel`).
    fn show_overlay(&mut self, overlay: Option<(&[u32], u32, u32)>) {
        self.overlay_up = overlay.is_some();
        let Some(gl) = &mut self.gl else { return };
        let (w, h) = (super::dialog::OV_W as u32, super::dialog::OV_H as u32);
        let panel = PANEL.lock().unwrap();
        gl.overlay(overlay.or(panel.as_ref().map(|p| (&p[..], w, h))));
        drop(panel);
        self.overlay_changed = true;
        self.draw();
    }

    fn frame(&mut self, px: &[u32], w: u32, h: u32) {
        match &mut self.gl {
            Some(gl) => {
                super::stats::picture();
                gl.frame(px, w, h);
                self.draw();
            }
            None => self.early = Some((px.to_vec(), w, h)),
        }
    }

    fn draw(&mut self) {
        let (Some(win), Some(gl)) = (&self.window, &mut self.gl) else {
            return;
        };
        let size = win.inner_size();
        *SIZE.lock().unwrap() = (size.width, size.height);
        if size.width == 0 || size.height == 0 {
            return;
        }
        if let Some(shown) = *OTHER_SHOWN.lock().unwrap() {
            gl.shown = shown;
        }
        let want_shot = shot_due(self.overlay_changed);
        self.unshot = !want_shot && shot_path().is_some();
        let mark = self.mark_shot.take();
        WINDOW_DRAWN.fetch_add(1, Ordering::Relaxed);
        if let Some((px, w, h)) = gl.draw(size.width, size.height, want_shot || mark.is_some()) {
            if want_shot {
                write_shot(&px, w, h);
                self.overlay_changed = false;
            }
            if let Some(path) = mark {
                let _ = std::fs::write(path, png(&px, w, h));
            }
        }
    }

    /// Input from the window system for the game (recorded with --record).
    fn push(&mut self, i: Input) {
        // a scripted run (--input) takes only its own items: the user's mouse over the
        // window must not move the game's cursor
        if !script_text().is_empty() && !matches!(i, Input::Close) {
            return;
        }
        super::record::input(&i);
        self.input.push_back(i);
    }

    fn create(&mut self, el: &ActiveEventLoop) {
        let Some(title) = self.want.take() else {
            return;
        };
        // --window=1920x1080: the window's starting size in pixels (tests); else the
        // resolution chosen in Preferences, else 1280x960
        let size = recomp::config::env("WINDOW")
            .ok_or(())
            .ok()
            .and_then(|v| {
                v.split_once('x')
                    .and_then(|(w, h)| Some((w.parse::<u32>().ok()?, h.parse::<u32>().ok()?)))
            })
            .or_else(super::display::chosen);
        // --background (tests): on a monitor other than the main one, not activated
        let background = crate::splash::background();
        let away = background.then(|| other_monitor(el)).flatten();
        let attrs = Window::default_attributes().with_title(title);
        // fullscreen takes the focus: in the background a window of the monitor's size instead
        let full = super::display::fullscreen();
        let size = match &away {
            Some(m) if full && size.is_none() => Some((m.size().width, m.size().height)),
            _ => size,
        };
        let attrs = attrs.with_fullscreen(
            (full && !background).then_some(winit::window::Fullscreen::Borderless(away.clone())),
        );
        let attrs = match size {
            Some((w, h)) => attrs.with_inner_size(winit::dpi::PhysicalSize::new(w, h)),
            None => attrs.with_inner_size(LogicalSize::new(1280.0, 960.0)),
        };
        let attrs = match &away {
            Some(m) => {
                let (p, s) = (m.position(), m.size());
                let (w, h) = size.unwrap_or((1280, 960));
                let x = p.x + (s.width as i32 - w as i32).max(0) / 2;
                let y = p.y + (s.height as i32 - h as i32).max(0) / 2;
                attrs.with_position(PhysicalPosition::new(x, y))
            }
            None => attrs,
        };
        let attrs = attrs.with_active(!background);
        let (win, gl) = Gl::new(el, attrs);
        // to the front, while our start window still has the foreground (Windows lets only the
        // foreground's process bring a window forward)
        if !background {
            win.focus_window();
        }
        self.window = Some(win);
        crate::splash::close();
        start_present(&gl);
        keep_spare(&gl);
        WINDOW_UP.store(true, Ordering::Relaxed);
        self.gl = Some(gl);
        if let Some((px, w, h)) = self.early.take() {
            self.frame(&px, w, h);
        }
    }

    /// Hide the cursor and confine it to the window while the game hides it and the window has
    /// the focus (Windows and X11 confine it; Wayland and macOS only lock it in place).
    fn catch_cursor(&mut self) {
        let Some(win) = &self.window else { return };
        // a scripted run (--input, tests) leaves the user's mouse free
        // the settings menu takes the mouse, and so does a dialog of ours: the game draws no
        // pointer of its own while one is open (it waits for the dialog)
        let hidden = self.focused
            && CURSOR_HIDDEN.load(Ordering::Relaxed)
            && self.options.is_none()
            && !super::dialog::any_open();
        let catch = hidden && !CURSOR_DRAWN.load(Ordering::Relaxed) && script_text().is_empty();
        // hidden while a gamepad chooses in the menu too (`menupad`)
        let hide = hidden || self.focused && self.pad_focus;
        if hide != self.cursor_hidden {
            self.cursor_hidden = hide;
            win.set_cursor_visible(!hide);
        }
        if catch == self.cursor_caught {
            return;
        }
        self.cursor_caught = catch;
        let grab = if catch {
            win.set_cursor_grab(CursorGrabMode::Confined)
                .or_else(|_| win.set_cursor_grab(CursorGrabMode::Locked))
        } else {
            win.set_cursor_grab(CursorGrabMode::None)
        };
        if let Err(e) = grab {
            log!("warn: cursor grab: {e}");
        }
    }

    /// Give the window the cursor the game chose, as large as the picture makes a pixel of the
    /// game's screen (whole steps: a cursor's pixels stay sharp).
    fn show_game_cursor(&mut self, el: &ActiveEventLoop) {
        let Some(win) = &self.window else { return };
        let new = GAME_CURSOR.lock().unwrap().take();
        let size = win.inner_size();
        let (w, h) = self
            .gl
            .as_ref()
            .map_or((640, 480), |g| (g.shown.1, g.shown.2));
        let (_, _, s) = fit(w, h, size.width.max(1), size.height.max(1));
        let screen_h = SCREEN.lock().unwrap().map_or(h, |(_, sh)| sh);
        let scale = ((s * h as f64 / screen_h.max(1) as f64).round() as u32).clamp(1, 16);
        if new.is_none() && scale == self.game_cursor_scale {
            return;
        }
        if let Some(c) = new {
            self.game_cursor = c;
        }
        self.game_cursor_scale = scale;
        let clear = CursorImage {
            rgba: vec![0; 4],
            w: 1,
            h: 1,
            hot: (0, 0),
        };
        let source = match &self.game_cursor {
            GameCursor::Arrow => None,
            GameCursor::None => cursor_source(&clear, 1),
            GameCursor::Image(i) => cursor_source(i, scale),
        };
        match source {
            Some(s) => win.set_cursor(el.create_custom_cursor(s)),
            None => win.set_cursor(winit::window::CursorIcon::Default),
        }
    }

    /// The cursor in frame pixels.
    fn frame_pos(&self) -> (i32, i32) {
        let Some(win) = &self.window else {
            return (0, 0);
        };
        let size = win.inner_size();
        let (w, h) = self
            .gl
            .as_ref()
            .map_or((640, 480), |g| (g.shown.1, g.shown.2));
        let (ox, oy, s) = fit(w, h, size.width.max(1), size.height.max(1));
        let x = (self.cursor.x - ox) / s;
        let y = (self.cursor.y - oy) / s;
        // a picture rendered at the window's resolution: the game's screen is in its middle,
        // as tall as the picture; a wider picture (widescreen) reaches beyond its columns
        let (sw, sh) = SCREEN.lock().unwrap().unwrap_or((w, h));
        let k = sh as f64 / h as f64;
        let side = (w as f64 * k - sw as f64) / 2.0;
        let x = (x * k - side).clamp(-side.max(0.0), sw as f64 + side.max(0.0) - 1.0);
        let y = (y * k).clamp(0.0, sh as f64 - 1.0);
        (x as i32, y as i32)
    }
}

impl ApplicationHandler for App {
    fn resumed(&mut self, el: &ActiveEventLoop) {
        self.create(el);
    }

    fn about_to_wait(&mut self, el: &ActiveEventLoop) {
        self.create(el);
        self.show_game_cursor(el);
    }

    fn device_event(
        &mut self,
        _: &ActiveEventLoop,
        _: winit::event::DeviceId,
        e: winit::event::DeviceEvent,
    ) {
        // DirectInput's mouse is relative: the raw motion, while the window has the focus (a
        // scripted run moves it by its own items)
        if let winit::event::DeviceEvent::MouseMotion { delta } = e {
            if self.focused && script_text().is_empty() && self.options.is_none() {
                super::dinput::motion(delta.0.round() as i32, delta.1.round() as i32);
            }
        }
    }

    fn window_event(&mut self, _: &ActiveEventLoop, _: WindowId, e: WindowEvent) {
        match e {
            WindowEvent::CloseRequested => self.push(Input::Close),
            WindowEvent::Focused(f) => {
                self.focused = f;
                // Windows drops a confinement when the focus goes: set it anew when it comes back
                self.cursor_caught = false;
                self.cursor_hidden = false;
                if let Some(w) = self.window.as_ref().filter(|_| !f) {
                    w.set_cursor_visible(true);
                    let _ = w.set_cursor_grab(CursorGrabMode::None);
                }
                self.push(Input::Focus(f));
            }
            WindowEvent::Resized(size) => {
                *SIZE.lock().unwrap() = (size.width, size.height);
                if let Some(gl) = &self.gl {
                    gl.resize(size.width, size.height);
                }
                self.draw();
            }
            WindowEvent::RedrawRequested => self.draw(),
            WindowEvent::CursorMoved { position, .. } => {
                // only a real move (Windows repeats WM_MOUSEMOVE when the cursor is hidden...)
                if position != self.cursor {
                    super::menupad::mouse_moved();
                }
                self.cursor = position;
                let (x, y) = self.frame_pos();
                self.push(Input::Move(x, y));
            }
            WindowEvent::MouseWheel { delta, .. } => {
                let lines = match delta {
                    winit::event::MouseScrollDelta::LineDelta(_, y) => y.round() as i32,
                    winit::event::MouseScrollDelta::PixelDelta(p) => (p.y / 40.0).round() as i32,
                };
                if lines != 0 {
                    self.push(Input::Wheel(lines));
                }
            }
            WindowEvent::MouseInput { state, button, .. } => {
                let b = match button {
                    MouseButton::Left => 0,
                    MouseButton::Right => 1,
                    MouseButton::Middle => 2,
                    MouseButton::Back | MouseButton::Other(4) => 3,
                    MouseButton::Forward | MouseButton::Other(5) => 4,
                    _ => return,
                };
                self.push(Input::Button(b, state == ElementState::Pressed));
            }
            WindowEvent::ModifiersChanged(m) => {
                self.alt = m.state().alt_key();
                self.shift = m.state().shift_key();
            }
            WindowEvent::KeyboardInput { event, .. } => {
                let down = event.state == ElementState::Pressed;
                if self.alt
                    && matches!(
                        event.physical_key,
                        PhysicalKey::Code(KeyCode::Enter | KeyCode::NumpadEnter)
                    )
                {
                    // Alt+Enter: borderless fullscreen on the window's display, or back
                    if down && !event.repeat && !crate::splash::background() {
                        if let Some(w) = &self.window {
                            let full = w.fullscreen().is_some();
                            w.set_fullscreen(
                                (!full).then_some(winit::window::Fullscreen::Borderless(None)),
                            );
                            super::display::remember_fullscreen(!full);
                        }
                    }
                    return;
                }
                if let PhysicalKey::Code(code) = event.physical_key {
                    // Shift+F<n>: a debug cheat with --cheats (the game does not see the key)
                    let f = FN.iter().position(|&k| k == code).map(|i| i as u8 + 1);
                    if let Some(k) = f.filter(|_| self.shift).and_then(super::cheats::by_key) {
                        if down && !event.repeat {
                            super::cheats::request(k);
                        }
                        return;
                    }
                    // the frame rate display on or off (`Game::fps_key`; the game does not see it)
                    if Some(code) == fps_key() {
                        if down && !event.repeat {
                            super::stats::toggle();
                            self.draw();
                        }
                        return;
                    }
                    // F11 while recording: a mark with a picture (the game does not see the key)
                    if code == KeyCode::F11 && super::record::on() {
                        if down && !event.repeat {
                            self.mark_shot = super::record::mark();
                            self.draw();
                        }
                        return;
                    }
                    if let Some((vk, scan)) = vk_of(code) {
                        self.push(Input::Key {
                            vk,
                            scan,
                            down,
                            repeat: event.repeat,
                        });
                    }
                }
                if down {
                    if let Some(t) = &event.text {
                        for ch in t.chars().filter(|&c| (c as u32) < 256) {
                            self.push(Input::Char(ch as u8));
                        }
                    }
                }
            }
            _ => {}
        }
    }
}

/// Windows virtual-key code and set-1 scan code for a key.
fn vk_of(k: KeyCode) -> Option<(u8, u8)> {
    use KeyCode::*;
    let letters = [
        KeyA, KeyB, KeyC, KeyD, KeyE, KeyF, KeyG, KeyH, KeyI, KeyJ, KeyK, KeyL, KeyM, KeyN, KeyO,
        KeyP, KeyQ, KeyR, KeyS, KeyT, KeyU, KeyV, KeyW, KeyX, KeyY, KeyZ,
    ];
    const LETTER_SCAN: [u8; 26] = [
        0x1e, 0x30, 0x2e, 0x20, 0x12, 0x21, 0x22, 0x23, 0x17, 0x24, 0x25, 0x26, 0x32, 0x31, 0x18,
        0x19, 0x10, 0x13, 0x1f, 0x14, 0x16, 0x2f, 0x11, 0x2d, 0x15, 0x2c,
    ];
    if let Some(i) = letters.iter().position(|&l| l == k) {
        return Some((b'A' + i as u8, LETTER_SCAN[i]));
    }
    let digits = [
        Digit0, Digit1, Digit2, Digit3, Digit4, Digit5, Digit6, Digit7, Digit8, Digit9,
    ];
    if let Some(i) = digits.iter().position(|&d| d == k) {
        return Some((b'0' + i as u8, if i == 0 { 0x0b } else { 1 + i as u8 }));
    }
    let pad = [
        Numpad0, Numpad1, Numpad2, Numpad3, Numpad4, Numpad5, Numpad6, Numpad7, Numpad8, Numpad9,
    ];
    const PAD_SCAN: [u8; 10] = [0x52, 0x4f, 0x50, 0x51, 0x4b, 0x4c, 0x4d, 0x47, 0x48, 0x49];
    if let Some(i) = pad.iter().position(|&d| d == k) {
        return Some((0x60 + i as u8, PAD_SCAN[i]));
    }
    let f = [F1, F2, F3, F4, F5, F6, F7, F8, F9, F10, F11, F12];
    if let Some(i) = f.iter().position(|&d| d == k) {
        return Some((
            0x70 + i as u8,
            if i < 10 {
                0x3b + i as u8
            } else {
                0x57 + (i as u8 - 10)
            },
        ));
    }
    Some(match k {
        Escape => (0x1b, 0x01),
        Enter => (0x0d, 0x1c),
        NumpadEnter => (0x0d, 0x1c),
        Space => (0x20, 0x39),
        Tab => (0x09, 0x0f),
        Backspace => (0x08, 0x0e),
        ShiftLeft => (0x10, 0x2a),
        ShiftRight => (0x10, 0x36),
        ControlLeft | ControlRight => (0x11, 0x1d),
        AltLeft | AltRight => (0x12, 0x38),
        ArrowLeft => (0x25, 0x4b),
        ArrowUp => (0x26, 0x48),
        ArrowRight => (0x27, 0x4d),
        ArrowDown => (0x28, 0x50),
        Insert => (0x2d, 0x52),
        Delete => (0x2e, 0x53),
        Home => (0x24, 0x47),
        End => (0x23, 0x4f),
        PageUp => (0x21, 0x49),
        PageDown => (0x22, 0x51),
        NumpadAdd => (0x6b, 0x4e),
        NumpadSubtract => (0x6d, 0x4a),
        NumpadMultiply => (0x6a, 0x37),
        NumpadDivide => (0x6f, 0x35),
        NumpadDecimal => (0x6e, 0x53),
        Minus => (0xbd, 0x0c),
        Equal => (0xbb, 0x0d),
        Comma => (0xbc, 0x33),
        Period => (0xbe, 0x34),
        Slash => (0xbf, 0x35),
        Semicolon => (0xba, 0x27),
        Quote => (0xde, 0x28),
        BracketLeft => (0xdb, 0x1a),
        BracketRight => (0xdd, 0x1b),
        Backslash => (0xdc, 0x2b),
        Backquote => (0xc0, 0x29),
        Pause => (0x13, 0x45),
        _ => return None,
    })
}

/// A monitor other than the main one (--background), none with only one.
fn other_monitor(el: &ActiveEventLoop) -> Option<winit::monitor::MonitorHandle> {
    let main = el.primary_monitor();
    el.available_monitors().find(|m| Some(m) != main.as_ref())
}

#[cfg(test)]
mod tests {
    use super::fit_as;

    #[test]
    fn a_frame_fits_the_window_by_any_factor_or_a_whole_one() {
        // 1080 rows are 2.25 times 480: the picture fills the height, centred
        assert_eq!(fit_as(640, 480, 1920, 1080, false), (240.0, 0.0, 2.25));
        // whole factors: twice, with whole offsets
        assert_eq!(fit_as(640, 480, 1920, 1080, true), (320.0, 60.0, 2.0));
        assert_eq!(fit_as(640, 480, 1921, 1081, true), (320.0, 60.0, 2.0));
        // a window smaller than the frame has no whole factor: as without
        assert_eq!(fit_as(640, 480, 320, 240, true), (0.0, 0.0, 0.5));
        assert_eq!(fit_as(640, 480, 1280, 960, true), fit_as(640, 480, 1280, 960, false));
    }
}
