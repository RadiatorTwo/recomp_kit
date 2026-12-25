//! The port's own settings menu (`Game::options_key`, F10): pages of rows the game gives
//! (`Game::options`), drawn into the window's overlay over the game in the style of the
//! dialogs (`dialog::draw`). While it is open the game stands still: `window::pump` waits in
//! it and the guest's clock is put back to where it was when it opened. The game gets none of
//! the input but keys and buttons going up. Changes are used at once and saved.
//!
//! Keys: Up / Down choose a row, Left / Right change it, Enter / Space the next choice,
//! Page Up / Page Down (or Tab) the page, Escape or the menu's key close it. The mouse: a click
//! on a page's tab turns to it; on a value's left half back, else on. A binding row (`bind`)
//! waits after Enter or a click for the key (or pad control, `pad`) to bind; Escape gives up,
//! Delete or Backspace unbinds. A wheel's control is bound by moving it (`Bound::Device`,
//! `Row::learn`). A page longer than the panel scrolls, in smaller text.
//!
//! The same menu shows the game's menu bar (`Menu::bar`, `Game::menu_bar`): its menus are the
//! pages (Left / Right too), a command row (`Row::command`) does its command and closes it.

use super::dialog::draw::glyph;
use super::dialog::{OV_H, OV_W};
use super::setting::Choice;
use super::wheel::{self, DeviceControl};
use super::window::Input;
use super::{display, glide, stats, wheel_force};

/// One page of the menu (a tab).
pub struct Page {
    pub title: &'static str,
    pub rows: Vec<Row>,
}

/// One row: its name, a note shown while it is chosen, and what it changes.
///
/// The launcher shows the rows too, outside the game (`saved_choices`, `choose_saved`): a row's
/// functions then only have the registry (no window, no guest memory, no pads). A row that
/// needs the running game is `run_only`.
pub struct Row {
    pub name: &'static str,
    pub note: &'static str,
    pub kind: Kind,
    /// only in the game's own menu, not in the launcher
    pub run_only: bool,
    /// only in the launcher, not in the game's menu (the game has its own place for it and
    /// would save its own value over ours)
    pub launcher_only: bool,
}

pub enum Kind {
    /// the choices' texts and the one in effect; use the one at an index (and save it)
    Choice(Box<dyn Fn() -> (Vec<String>, usize)>, Box<dyn Fn(usize)>),
    /// the window: borderless fullscreen or not (done by the window)
    Fullscreen,
    /// the window's size and the resolution drawn at (done by the window)
    WindowSize,
    /// a binding: its text, bind what was pressed, unbind
    Bind(Box<dyn Fn() -> String>, Box<dyn Fn(Bound)>, Box<dyn Fn()>),
    /// an axis learned by moving it (`wheel::learned_axis`): its text, take it, unbind
    Learn(
        Box<dyn Fn() -> String>,
        Box<dyn Fn(DeviceControl)>,
        Box<dyn Fn()>,
    ),
    /// a command: Enter or a click does it and closes the menu (the game's menu bar, `bar`)
    Command(Box<dyn Fn()>),
}

/// What a binding row gets: a key (its DirectInput code), a pad's button (our number,
/// `dinput::CONTROLS`; 15 Start) or a device's control (a wheel's, its pedals, one gilrs does
/// not know: `wheel::learned_binding`).
#[derive(Clone, PartialEq, Debug)]
pub enum Bound {
    Key(u8),
    Pad(u32),
    Device(DeviceControl),
}

impl Row {
    pub fn choice(
        name: &'static str,
        note: &'static str,
        get: impl Fn() -> (Vec<String>, usize) + 'static,
        set: impl Fn(usize) + 'static,
    ) -> Row {
        Row {
            name,
            note,
            kind: Kind::Choice(Box::new(get), Box::new(set)),
            run_only: false,
            launcher_only: false,
        }
    }

    /// A binding: `text` shows it, `bind` adds what was pressed, `clear` removes all.
    pub fn bind(
        name: &'static str,
        note: &'static str,
        text: impl Fn() -> String + 'static,
        bind: impl Fn(Bound) + 'static,
        clear: impl Fn() + 'static,
    ) -> Row {
        Row {
            name,
            note,
            kind: Kind::Bind(Box::new(text), Box::new(bind), Box::new(clear)),
            run_only: false,
            launcher_only: false,
        }
    }

    /// An axis learned by moving it: `text` shows it, `learned` takes it, `clear` removes it.
    pub fn learn(
        name: &'static str,
        note: &'static str,
        text: impl Fn() -> String + 'static,
        learned: impl Fn(DeviceControl) + 'static,
        clear: impl Fn() + 'static,
    ) -> Row {
        Row {
            name,
            note,
            kind: Kind::Learn(Box::new(text), Box::new(learned), Box::new(clear)),
            run_only: false,
            launcher_only: false,
        }
    }

    /// A setting in percent, 0 as "Off".
    pub fn percent(name: &'static str, note: &'static str, s: &'static Choice) -> Row {
        Row::choice(
            name,
            note,
            move || {
                let text = |&v: &u32| match v {
                    0 => "Off".into(),
                    v => format!("{v}%"),
                };
                let cur = s.choices.iter().position(|&v| v == s.get()).unwrap_or(0);
                (s.choices.iter().map(text).collect(), cur)
            },
            move |k| s.set(s.choices[k]),
        )
    }

    /// A command: Enter or a click does `run`, and the menu closes.
    pub fn command(name: &'static str, run: impl Fn() + 'static) -> Row {
        Row {
            name,
            note: "",
            kind: Kind::Command(Box::new(run)),
            run_only: true,
            launcher_only: false,
        }
    }

    /// Off / On.
    pub fn on_off(
        name: &'static str,
        note: &'static str,
        get: impl Fn() -> bool + 'static,
        set: impl Fn(bool) + 'static,
    ) -> Row {
        Row::choice(
            name,
            note,
            move || (vec![word("Off").into(), word("On").into()], get() as usize),
            move |k| set(k == 1),
        )
    }

    /// Only in the game's own menu (it needs the running game).
    pub fn run_only(mut self) -> Row {
        self.run_only = true;
        self
    }

    /// Only in the launcher (the running game keeps the setting itself).
    pub fn launcher_only(mut self) -> Row {
        self.launcher_only = true;
        self
    }

    /// Outside the game (the launcher): the choices and the one saved, from the registry. None
    /// for a binding (bound in the game, where keys and pads are read).
    pub fn saved_choices(&self, display: (u32, u32)) -> Option<(Vec<String>, usize)> {
        match &self.kind {
            Kind::Choice(get, _) => Some(get()),
            Kind::Fullscreen => Some((
                vec![word("Off").into(), word("On").into()],
                display::fullscreen() as usize,
            )),
            Kind::WindowSize => Some(size_choices(display)),
            Kind::Bind(..) | Kind::Learn(..) | Kind::Command(_) => None,
        }
    }

    /// Outside the game: choice `k` saved (the game takes it at its start).
    pub fn choose_saved(&self, k: usize, display: (u32, u32)) {
        match &self.kind {
            Kind::Choice(_, set) => set(k),
            Kind::Fullscreen => display::remember_fullscreen(k == 1),
            Kind::WindowSize => {
                if let Some(&size) = window_sizes(display).get(k) {
                    display::remember_chosen(size);
                }
            }
            Kind::Bind(..) | Kind::Learn(..) | Kind::Command(_) => {}
        }
    }
}

/// A word of the menu in the game's language (`Game::text`): the pages' titles, the rows'
/// names and notes, the kit's own choices ("Off", "On", "Auto") and the help lines.
pub fn word(english: &'static str) -> &'static str {
    crate::game::text(english)
}

/// How a 2D game's screen is enlarged to the window (`display::scaling`).
pub fn scaling() -> Row {
    Row::choice(
        "Scaling",
        "Sharp: hard pixels at any size. Whole: whole factors only. Smooth: blurred",
        || {
            let names = ["Sharp", "Whole", "Smooth"].map(|n| word(n).to_string());
            let cur = display::SCALINGS.iter().position(|&s| s == display::scaling());
            (names.to_vec(), cur.unwrap_or(0))
        },
        |k| display::set_scaling(display::SCALINGS[k]),
    )
}

/// The framework's own rows, for a game's display page.
pub fn fullscreen() -> Row {
    Row {
        name: "Fullscreen",
        note: "Borderless over the whole display (Alt+Enter too)",
        kind: Kind::Fullscreen,
        run_only: false,
        launcher_only: false,
    }
}

pub fn window_size() -> Row {
    Row {
        name: "Resolution",
        note: "The window's size and what is drawn at; Auto: the window's",
        kind: Kind::WindowSize,
        run_only: false,
        launcher_only: false,
    }
}

pub fn anti_aliasing() -> Row {
    Row::choice(
        "Anti-aliasing",
        "Smooth edges (multisampling)",
        || {
            let c = glide::MSAA_CHOICES;
            let text = |n: u32| {
                if n == 0 {
                    "Off".into()
                } else {
                    format!("{n}x")
                }
            };
            let cur = c.iter().position(|&n| n == glide::msaa()).unwrap_or(0);
            (c.iter().map(|&n| text(n)).collect(), cur)
        },
        |k| glide::set_msaa(glide::MSAA_CHOICES[k]),
    )
}

pub fn textures() -> Row {
    Row::choice(
        "Textures",
        "How textures are smoothed (Original: as the game draws them)",
        || {
            let c = glide::FILTER_CHOICES;
            let text = |n: u32| match n {
                0 => "Original".to_string(),
                1 => "Trilinear".into(),
                n => format!("Anisotropic {n}x"),
            };
            let cur = c.iter().position(|&n| n == glide::filtering()).unwrap_or(0);
            (c.iter().map(|&n| text(n)).collect(), cur)
        },
        |k| glide::set_filtering(glide::FILTER_CHOICES[k]),
    )
}

/// Widescreen for a Direct3D game (`d3d::WIDESCREEN`, the game calls `d3d::wide_view` while
/// it draws a 3D view): more to the left and right, nothing stretched, menus and the HUD in
/// the 4:3 middle.
pub fn widescreen() -> Row {
    Row::on_off(
        "Widescreen",
        "In a wide window, see more to the left and right",
        || super::d3d::WIDESCREEN.get(),
        |on| super::d3d::WIDESCREEN.set(on),
    )
}

/// Vsync (`frame_limit`; the port paces with `frame_limit::pace`).
pub fn vsync() -> Row {
    Row::on_off(
        "VSync",
        "Pictures change at the display's refresh (no tearing)",
        super::frame_limit::vsync,
        super::frame_limit::set_vsync,
    )
}

/// The most pictures a second (`frame_limit`; the port paces with `frame_limit::pace`).
pub fn max_fps() -> Row {
    Row::choice(
        "Max FPS",
        "The most pictures a second. Display: as many as the display shows (Unlimited with VSync too)",
        || {
            let c = super::frame_limit::CHOICES;
            let text = |n: u32| match n {
                0 => "Unlimited".to_string(),
                super::frame_limit::DISPLAY => match super::window::refresh_hz() {
                    Some(hz) => format!("Display ({} Hz)", hz.round()),
                    None => "Display".to_string(),
                },
                n => n.to_string(),
            };
            let cur = super::frame_limit::max_fps();
            let k = c.iter().position(|&n| n == cur).unwrap_or(0);
            (c.iter().map(|&n| text(n)).collect(), k)
        },
        |k| super::frame_limit::set_max_fps(super::frame_limit::CHOICES[k]),
    )
}

/// The sticks' dead zone (`dinput::pad_dead_zone`).
pub fn pad_dead_zone() -> Row {
    use super::dinput::{DEAD_ZONES, pad_dead_zone, set_pad_dead_zone};
    Row::choice(
        "Dead zone",
        "Stick travel ignored around the middle. 0 for hall-effect sticks",
        || {
            let cur = DEAD_ZONES.iter().position(|&v| v == pad_dead_zone());
            let text = DEAD_ZONES.iter().map(|v| format!("{v}%")).collect();
            (text, cur.unwrap_or(0))
        },
        |k| set_pad_dead_zone(DEAD_ZONES[k]),
    )
}

pub fn frame_rate_display() -> Row {
    Row::on_off(
        "Frame rate display",
        "Pictures a second in the corner (its key too)",
        stats::on,
        |on| {
            if on != stats::on() {
                stats::toggle();
            }
        },
    )
}

/// The glow around bright things (`bloom.rs`; the game calls `glide::bloom`).
pub fn bloom() -> Row {
    Row::choice(
        "Bloom",
        "A soft glow around fire, explosions and shots",
        || {
            let names = super::bloom::LEVEL_NAMES.iter().map(|n| n.to_string());
            (names.collect(), super::bloom::level())
        },
        super::bloom::set_level,
    )
}

/// Player p's pad (0 or 1): Auto (player 1 the first pad, player 2 the second, or the one the
/// other player left), None, or one of the pads connected (for this run).
pub fn player_pad(player: usize) -> Row {
    use super::dinput;
    let shown = move |(names, chosen): (Vec<(String, usize)>, [Option<usize>; 2])| {
        let k = match chosen[player] {
            None => 0,
            Some(dinput::DISABLED) => 1,
            Some(id) => names.iter().position(|e| e.1 == id).map_or(0, |k| k + 2),
        };
        let mut list = vec!["Auto".to_string(), "None".to_string()];
        list.extend(names.into_iter().map(|e| e.0));
        (list, k)
    };
    Row::choice(
        ["Player 1 Pad", "Player 2 Pad"][player.min(1)],
        "The gamepad this player uses",
        move || shown(dinput::pad_choices()),
        move |k| {
            let device = match k {
                0 => None,
                1 => Some(dinput::DISABLED),
                k => dinput::pad_choices().0.get(k - 2).map(|e| e.1),
            };
            dinput::set_player_pad(player, device);
        },
    )
    // the pads connected now, chosen for this run
    .run_only()
}

/// Player p's pad vibrates (0 or 1; the game says when, `dinput::rumble`).
pub fn vibration(player: usize) -> Row {
    let player = player.min(1);
    Row::on_off(
        ["Player 1 Vibration", "Player 2 Vibration"][player],
        "The gamepad's motors",
        move || super::dinput::VIBRATION[player].get(),
        move |on| {
            super::dinput::VIBRATION[player].set(on);
            if !on {
                super::dinput::rumble(player, 0, 0);
            }
        },
    )
}

/// The game's own force feedback: how much of its steady shaking is felt
/// (`force_feedback::ROAD_RUMBLE`).
pub fn road_rumble() -> Row {
    Row::percent(
        "Road rumble",
        "The small motor's steady shaking while driving (bumps always)",
        &super::force_feedback::ROAD_RUMBLE,
    )
}

/// A wheel's steering, learned by turning it (`wheel::steering`).
pub fn wheel_steering() -> Row {
    Row::learn(
        "Wheel steering",
        "Enter, then turn the wheel. X or Delete clears",
        || wheel::steering().map_or("-".into(), |a| a.device),
        |mut a| {
            // a wheel's middle, wherever it was turned when learning began
            a.rest = 0.0;
            wheel::set_steering(Some(a));
        },
        || wheel::set_steering(None),
    )
}

/// How much of the wheel's lock steers fully (`wheel::TURN`).
pub fn wheel_turn() -> Row {
    Row::percent(
        "Wheel turn",
        "How much of the wheel's turn steers fully",
        &wheel::TURN,
    )
}

/// A wheel's forces (`wheel_force`): the spring to its middle.
pub fn wheel_centring() -> Row {
    Row::percent(
        "Wheel centring",
        "How strongly the wheel is pulled back to its middle",
        &wheel_force::CENTRING,
    )
}

/// A wheel's forces (`wheel_force`): what shakes a pad shakes it.
pub fn wheel_effects() -> Row {
    Row::percent(
        "Wheel effects",
        "How strongly crashes and the road shake the wheel",
        &wheel_force::EFFECTS,
    )
}

/// Steam Input's second view of a PlayStation pad left out (`dinput::STEAM_INPUT`).
pub fn steam_input() -> Row {
    Row::on_off(
        "Steam Input Fix",
        "A PlayStation pad seen twice through Steam: only Steam's",
        || super::dinput::STEAM_INPUT.get(),
        |on| super::dinput::STEAM_INPUT.set(on),
    )
}

/// The first two pads change places (`dinput::SWAP_PADS`).
pub fn swap_pads() -> Row {
    Row::on_off(
        "Swap Pads",
        "Player 1 takes the second gamepad, player 2 the first",
        || super::dinput::SWAP_PADS.get(),
        |on| super::dinput::SWAP_PADS.set(on),
    )
}

/// The pictures of pad controls in binding rows (`pad_names`): Auto (by player 1's pad), Xbox,
/// PlayStation. Only with the game's pictures (`Game::pad_glyphs`).
pub fn button_pictures() -> Row {
    Row::choice(
        "Button Pictures",
        "How pad controls are shown in bindings",
        || {
            let names = ["Auto", "Xbox", "PlayStation"].map(String::from);
            (names.to_vec(), glyph_style() as usize)
        },
        |k| set_glyph_style(k as u32),
    )
}

// ---- pad control pictures --------------------------------------------------------------------

/// The first character marking a pad control in a binding's text (`pad_names`): one more per
/// `dinput::CONTROLS` index (Unicode's private use area).
const PAD_MARK: u32 = 0xe000;

/// Our pad controls (`dinput::CONTROLS` indices in `mask`) as a binding row's text, one picture
/// each when the game has them (`Game::pad_glyphs`), else their names; "-" for none.
pub fn pad_names(mask: u32) -> String {
    let names: Vec<String> = (0..CELLS.len() as u32)
        .filter(|&b| mask >> b & 1 != 0)
        .filter_map(|b| char::from_u32(PAD_MARK + b).map(String::from))
        .collect();
    if names.is_empty() {
        "-".into()
    } else {
        names.join(" ")
    }
}

/// A character of a binding's text: a pad control (its `dinput::CONTROLS` index).
fn pad_control(ch: char) -> Option<usize> {
    let k = (ch as u32).checked_sub(PAD_MARK)? as usize;
    (k < CELLS.len()).then_some(k)
}

/// The atlas cell of each of a pad's own `dinput::CONTROLS` (`Game::pad_glyphs`; the device
/// controls after them have no picture).
const CELLS: [usize; 20] = [
    7, 6, 1, 0, 2, 3, 4, 5, 16, 15, 14, 8, 9, 10, 11, 17, 12, 12, 13, 13,
];
/// The atlas: 4 x 5 cells of 128 x 128 pixels.
const CELL: usize = 128;
const ATLAS: (usize, usize) = (4 * CELL, 5 * CELL);

/// The choice of pictures (`button_pictures`), REG_DWORD `ControllerGlyphs`: 0 Auto, 1 Xbox, 2
/// PlayStation (`u32::MAX` until read).
static STYLE: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(u32::MAX);

fn glyph_style() -> u32 {
    use std::sync::atomic::Ordering;
    let v = STYLE.load(Ordering::Relaxed);
    if v != u32::MAX {
        return v;
    }
    let v = super::advapi32::value("", "ControllerGlyphs")
        .and_then(|(_, d)| Some(u32::from_le_bytes(d.get(..4)?.try_into().ok()?)))
        .filter(|&v| v <= 2)
        .unwrap_or(0);
    STYLE.store(v, Ordering::Relaxed);
    v
}

fn set_glyph_style(v: u32) {
    let v = v.min(2);
    STYLE.store(v, std::sync::atomic::Ordering::Relaxed);
    super::advapi32::set_value("", "ControllerGlyphs", 4, &v.to_le_bytes());
}

/// The atlas to draw from now (RGBA), None without the game's pictures.
fn atlas() -> Option<&'static [u8]> {
    use std::sync::OnceLock;
    static ATLASES: OnceLock<[Option<Vec<u8>>; 2]> = OnceLock::new();
    let atlases = ATLASES.get_or_init(|| {
        let Some(png) = crate::game::game().pad_glyphs() else {
            return [None, None];
        };
        png.map(|bytes| {
            let a = decode(bytes);
            if a.is_none() {
                super::log!(
                    "warn: Game::pad_glyphs: not a {}x{} RGBA PNG",
                    ATLAS.0,
                    ATLAS.1
                );
            }
            a
        })
    });
    let playstation = match glyph_style() {
        1 => false,
        2 => true,
        _ => super::dinput::player_is_sony(0),
    };
    atlases[playstation as usize].as_deref()
}

fn decode(bytes: &[u8]) -> Option<Vec<u8>> {
    let mut reader = png::Decoder::new(std::io::Cursor::new(bytes))
        .read_info()
        .ok()?;
    let mut px = vec![0; reader.output_buffer_size()?];
    let info = reader.next_frame(&mut px).ok()?;
    if (info.width as usize, info.height as usize) != ATLAS
        || info.color_type != png::ColorType::Rgba
    {
        return None;
    }
    px.truncate(info.buffer_size());
    Some(px)
}

/// A pad control's picture's side at a text scale (overlay pixels).
fn glyph_size(scale: i32) -> i32 {
    10 * scale
}

/// Window sizes offered (those that fit the display): 4:3, then 16:9 (widescreen).
const SIZES: [(u32, u32); 11] = [
    (960, 720),
    (1280, 960),
    (1440, 1080),
    (1600, 1200),
    (1920, 1440),
    (1280, 720),
    (1600, 900),
    (1920, 1080),
    (2560, 1440),
    (3440, 1440),
    (3840, 2160),
];

/// The window sizes offered on a display of `display`'s size: None (Auto: the window's), those
/// that fit, and the one chosen when it is none of them.
pub fn window_sizes(display: (u32, u32)) -> Vec<Option<(u32, u32)>> {
    let mut v = vec![None];
    v.extend(
        SIZES
            .iter()
            .filter(|&&(w, h)| w <= display.0 && h <= display.1)
            .map(|&z| Some(z)),
    );
    let cur = display::chosen();
    if !v.contains(&cur) {
        v.push(cur);
    }
    v
}

/// The window sizes' texts and the one chosen.
fn size_choices(display: (u32, u32)) -> (Vec<String>, usize) {
    let v = window_sizes(display);
    let cur = display::chosen();
    let k = v.iter().position(|&z| z == cur).unwrap_or(0);
    let text = |z: &Option<(u32, u32)>| z.map_or(word("Auto").into(), |(w, h)| format!("{w}x{h}"));
    (v.iter().map(text).collect(), k)
}

/// What the window does for a change.
pub enum Action {
    Fullscreen(bool),
    /// the window's size (None: as it is, drawn at its size)
    Window(Option<(u32, u32)>),
}

pub struct Menu {
    pages: Vec<Page>,
    page: usize,
    sel: usize,
    /// the row under the mouse
    hot: Option<usize>,
    /// the mouse in overlay pixels
    mouse: (i32, i32),
    /// the display's size (larger window sizes are not offered)
    display: (u32, u32),
    /// the window is fullscreen
    fullscreen: bool,
    /// the first row shown (a long page scrolls)
    top: usize,
    /// the binding row waiting for a key or pad control
    capture: Option<usize>,
    /// the game's menu bar (`bar`), not the settings
    bar: bool,
    /// a command was chosen
    chosen: bool,
}

impl Menu {
    pub fn new(pages: Vec<Page>, display: (u32, u32), fullscreen: bool) -> Menu {
        let pages = pages
            .into_iter()
            .map(|mut p| {
                p.rows.retain(|r| !r.launcher_only);
                p
            })
            .filter(|p| !p.rows.is_empty())
            .collect();
        Menu {
            pages,
            page: 0,
            sel: 0,
            hot: None,
            mouse: (-1, -1),
            display,
            fullscreen,
            top: 0,
            capture: None,
            bar: false,
            chosen: false,
        }
    }

    /// The game's menu bar as a menu (`menu::new_bar`): its menus as pages of commands, the
    /// last row Back.
    pub fn bar(pages: Vec<Page>) -> Menu {
        Menu {
            bar: true,
            ..Menu::new(pages, (u32::MAX, u32::MAX), false)
        }
    }

    /// The game's menu bar (`bar`).
    pub fn is_bar(&self) -> bool {
        self.bar
    }

    /// A command was chosen (the menu closed for it).
    pub fn chosen(&self) -> bool {
        self.chosen
    }

    /// The rows of the page shown, and a Close row after them (its index: `rows.len()`).
    fn rows(&self) -> &[Row] {
        &self.pages[self.page].rows
    }

    fn count(&self) -> usize {
        self.rows().len() + 1
    }

    fn sizes(&self) -> Vec<Option<(u32, u32)>> {
        window_sizes(self.display)
    }

    /// A row's choices and the one in effect.
    fn choices(&self, r: &Row) -> (Vec<String>, usize) {
        match &r.kind {
            Kind::Choice(get, _) => get(),
            Kind::Fullscreen => (
                vec![word("Off").into(), word("On").into()],
                self.fullscreen as usize,
            ),
            Kind::WindowSize => size_choices(self.display),
            Kind::Bind(..) | Kind::Learn(..) | Kind::Command(_) => (Vec::new(), 0),
        }
    }

    /// Move row `k`'s choice by `d` (wrapping) and use it.
    fn change(&mut self, k: usize, d: i32) -> Option<Action> {
        let r = self.rows().get(k)?;
        let (c, i) = self.choices(r);
        if c.is_empty() {
            return None;
        }
        let i = (i as i32 + d).rem_euclid(c.len() as i32) as usize;
        match &r.kind {
            Kind::Choice(_, set) => {
                set(i);
                None
            }
            Kind::Fullscreen => {
                self.fullscreen = i == 1;
                Some(Action::Fullscreen(self.fullscreen))
            }
            Kind::WindowSize => Some(Action::Window(self.sizes()[i])),
            Kind::Bind(..) | Kind::Learn(..) | Kind::Command(_) => None,
        }
    }

    /// Enter or a click on row `k`: Close closes, a binding waits for a key, the others go on.
    fn enter(&mut self, k: usize, d: i32, out: &mut Vec<Action>) -> Result<(), ()> {
        self.sel = k;
        match self.rows().get(k).map(|r| &r.kind) {
            None => return Err(()),
            Some(Kind::Bind(..) | Kind::Learn(..)) => {
                self.capture = Some(k);
                wheel::learn_start();
            }
            Some(Kind::Command(run)) => {
                run();
                self.chosen = true;
                return Err(());
            }
            Some(_) => out.extend(self.change(k, d)),
        }
        Ok(())
    }

    fn unbind(&mut self) {
        if let Some(Kind::Bind(_, _, clear) | Kind::Learn(_, _, clear)) =
            self.rows().get(self.sel).map(|r| &r.kind)
        {
            clear();
        }
    }

    /// Choose row `k` and scroll it into view.
    fn select(&mut self, k: usize) {
        self.sel = k;
        let shown = self.shown();
        if k < self.top {
            self.top = k;
        } else if k >= self.top + shown {
            self.top = k + 1 - shown;
        }
    }

    /// A row waits for a key, a pad's button or a control to move.
    pub fn capturing(&self) -> bool {
        self.capture.is_some()
    }

    /// The row waiting is an axis' to learn.
    fn learning(&self) -> bool {
        let row = self.capture.and_then(|k| self.rows().get(k));
        matches!(row.map(|r| &r.kind), Some(Kind::Learn(..)))
    }

    /// No row waits any more; the one that did.
    fn stop_capture(&mut self) -> Option<usize> {
        wheel::learn_stop();
        self.capture.take()
    }

    /// While a row waits (at each pump, before the pad's presses): the control moved, if any, is
    /// taken (`wheel`). Returns whether it was (the menu is drawn again; the presses now are not
    /// the menu's).
    pub fn learn(&mut self) -> bool {
        let row = self.capture.and_then(|k| self.rows().get(k));
        let taken = match row.map(|r| &r.kind) {
            Some(Kind::Learn(_, learned, _)) => wheel::learned_axis().map(learned),
            Some(Kind::Bind(_, bind, _)) => {
                wheel::learned_binding().map(|a| bind(Bound::Device(a)))
            }
            _ => None,
        };
        if taken.is_some() {
            self.stop_capture();
        }
        taken.is_some()
    }

    /// A pad control pressed while open: bound when a binding waits for one, else the D-pad
    /// (`Up` `Down` `Left` `Right`), `A` (Enter), `B` (back), `X` (unbind) work the menu.
    pub fn pad(&mut self, control: u32, menu: PadMenu, out: &mut Vec<Action>) -> Result<(), ()> {
        if self.learning() {
            // learned by moving it: its pedals may press the triggers (0, 1), another button
            // gives up
            if control > 1 {
                self.stop_capture();
            }
            return Ok(());
        }
        if let Some(k) = self.stop_capture() {
            if let Some(Kind::Bind(_, bind, _)) = self.rows().get(k).map(|r| &r.kind) {
                bind(Bound::Pad(control));
            }
            return Ok(());
        }
        let key = |vk| Input::Key {
            vk,
            scan: 0,
            down: true,
            repeat: false,
        };
        match menu {
            PadMenu::Up => self.input(&key(0x26), out),
            PadMenu::Down => self.input(&key(0x28), out),
            PadMenu::Left => self.input(&key(0x25), out),
            PadMenu::Right => self.input(&key(0x27), out),
            PadMenu::Enter => self.input(&key(0x0d), out),
            PadMenu::Back => Err(()),
            PadMenu::Unbind => {
                self.unbind();
                Ok(())
            }
            PadMenu::PageUp => self.input(&key(0x21), out),
            PadMenu::PageDown => self.input(&key(0x22), out),
            PadMenu::None => Ok(()),
        }
    }

    fn turn(&mut self, d: i32) {
        self.page = (self.page as i32 + d).rem_euclid(self.pages.len() as i32) as usize;
        self.sel = 0;
        self.top = 0;
        self.hot = None;
        self.stop_capture();
    }

    /// Input while open (`Move` in overlay pixels); `Err(())` closes the menu. The actions are
    /// the window's to do.
    pub fn input(&mut self, i: &Input, out: &mut Vec<Action>) -> Result<(), ()> {
        let n = self.count();
        // an axis to learn: a key or a click gives up
        if self.learning() {
            if matches!(i, Input::Key { down: true, .. } | Input::Button(_, true)) {
                self.stop_capture();
            }
            return Ok(());
        }
        // a binding waiting: the key goes to it, Escape or a click gives up
        if let Some(k) = self.capture {
            match *i {
                Input::Key {
                    vk,
                    scan,
                    down: true,
                    ..
                } => {
                    self.stop_capture();
                    if vk != 0x1b {
                        if let Some(Kind::Bind(_, bind, _)) = self.rows().get(k).map(|r| &r.kind) {
                            bind(Bound::Key(super::dinput::dik(vk, scan)));
                        }
                    }
                }
                Input::Button(_, true) => {
                    self.stop_capture();
                }
                _ => {}
            }
            return Ok(());
        }
        match *i {
            Input::Key { vk, down: true, .. } => match vk {
                0x1b => return Err(()),
                0x26 => self.select((self.sel + n - 1) % n),
                0x28 => self.select((self.sel + 1) % n),
                // the menu bar: left and right go from menu to menu
                0x25 if self.bar => self.turn(-1),
                0x27 if self.bar => self.turn(1),
                0x25 => out.extend(self.change(self.sel, -1)),
                0x27 => out.extend(self.change(self.sel, 1)),
                0x21 => self.turn(-1),
                0x22 | 0x09 => self.turn(1),
                0x0d | 0x20 => return self.enter(self.sel, 1, out),
                0x2e | 0x08 => self.unbind(),
                _ => {}
            },
            Input::Move(x, y) => {
                self.mouse = (x, y);
                self.hot = self.row_at(x, y).map(|(k, _)| k);
            }
            Input::Button(0, true) => {
                let (x, y) = self.mouse;
                if let Some(p) = self.tab_at(x, y) {
                    self.turn(p as i32 - self.page as i32);
                } else if let Some((k, left)) = self.row_at(x, y) {
                    return self.enter(k, if left { -1 } else { 1 }, out);
                }
            }
            // the wheel scrolls a long page, else changes the row's value
            Input::Wheel(w) if self.shown() < n => {
                let most = n - self.shown();
                self.top = (self.top as i32 - w.signum()).clamp(0, most as i32) as usize;
            }
            Input::Wheel(w) => out.extend(self.change(self.sel, w.signum())),
            _ => {}
        }
        Ok(())
    }

    /// The menu as ARGB pixels, `OV_W` x `OV_H`.
    pub fn render(&self, key: &str) -> Vec<u32> {
        let mut cv = Canvas {
            px: vec![pal().dim; (OV_W * OV_H) as usize],
        };
        let p = self.panel();
        cv.fill(p, pal().panel);
        cv.frame(p, pal().edge_hi);
        cv.frame(inset(p, 1), pal().edge);
        for (k, page) in self.pages.iter().enumerate() {
            let t = self.tab(k);
            let on = k == self.page;
            cv.fill(t, if on { pal().face_hot } else { pal().caption });
            if on {
                cv.frame(t, pal().edge_hi);
            }
            cv.label(t, word(page.title), if on { pal().text } else { pal().text_off }, 1, 2);
        }
        let rows = self.rows();
        let scale = self.scale();
        for k in 0..self.count() {
            let Some(rr) = self.row_rect(k) else {
                continue;
            };
            let sel = k == self.sel;
            if sel || self.hot == Some(k) {
                cv.fill(rr, if sel { pal().face_hot } else { pal().face });
            }
            if sel {
                cv.frame(rr, pal().edge_hi);
            }
            let Some(r) = rows.get(k) else {
                let end = word(if self.bar { "Back" } else { "Close" });
                cv.label(rr, end, pal().text, 1, scale);
                continue;
            };
            if let Kind::Command(_) = &r.kind {
                cv.label(rr, word(r.name), pal().text, 1, scale);
                continue;
            }
            cv.label([rr[0] + 12, rr[1], rr[2], rr[3]], word(r.name), pal().text, 0, scale);
            let v = value_rect(rr);
            if let Kind::Bind(text, ..) | Kind::Learn(text, ..) = &r.kind {
                if self.capture == Some(k) {
                    let wait = match &r.kind {
                        Kind::Learn(..) => word("Move it..."),
                        _ => word("Press..."),
                    };
                    cv.label(v, wait, pal().mark, 1, scale);
                } else {
                    cv.label(v, &text(), pal().text, 1, scale);
                }
                continue;
            }
            let (c, i) = self.choices(r);
            cv.label(v, "<", pal().mark, 0, scale);
            cv.label(v, ">", pal().mark, 2, scale);
            if let Some(t) = c.get(i) {
                cv.label(v, t, pal().text, 1, scale);
            }
        }
        // more rows above or below
        if self.top > 0 {
            cv.label(self.list_edge(false), "^", pal().mark, 1, 1);
        }
        if self.top + self.shown() < self.count() {
            cv.label(self.list_edge(true), "v", pal().mark, 1, 1);
        }
        let note = match rows.get(self.sel) {
            Some(Row {
                kind: Kind::Bind(..),
                note,
                ..
            }) if note.is_empty() => "Enter: bind a key   Delete: none",
            Some(r) => r.note,
            None => "",
        };
        cv.label([p[0], p[3] - 46, p[2], p[3] - 30], word(note), pal().text_off, 1, 1);
        let help = if self.bar {
            word("Arrows: choose   PgUp/PgDn: menu   Enter: take   Esc: back").to_string()
        } else {
            let before = word("Arrows: choose and change   PgUp/PgDn: page");
            format!("{before}   {key} {}", word("or Esc: close"))
        };
        cv.label([p[0], p[3] - 26, p[2], p[3] - 8], &help, pal().text_off, 1, 1);
        cv.px
    }

    // Layout (overlay pixels).

    fn panel(&self) -> [i32; 4] {
        let most = self
            .pages
            .iter()
            .map(|p| p.rows.len() + 1)
            .max()
            .unwrap_or(1) as i32;
        let h = (TOP + most * ROW_H + BOTTOM).min(MAX_H);
        let (x, y) = ((OV_W - PANEL_W) / 2, (OV_H - h) / 2);
        [x, y, x + PANEL_W, y + h]
    }

    /// The page's rows fit at full size.
    fn roomy(&self) -> bool {
        let p = self.panel();
        TOP + self.count() as i32 * ROW_H + BOTTOM <= p[3] - p[1]
    }

    fn row_h(&self) -> i32 {
        if self.roomy() { ROW_H } else { ROW_H_SMALL }
    }

    fn scale(&self) -> i32 {
        if self.roomy() { 2 } else { 1 }
    }

    /// How many rows the panel shows.
    fn shown(&self) -> usize {
        let p = self.panel();
        (((p[3] - p[1] - TOP - BOTTOM) / self.row_h()).max(1) as usize).min(self.count())
    }

    /// Where the marks for more rows go: above the first row shown or below the last.
    fn list_edge(&self, below: bool) -> [i32; 4] {
        let p = self.panel();
        let y = if below {
            p[1] + TOP + self.shown() as i32 * self.row_h()
        } else {
            p[1] + TOP - 9
        };
        [p[0], y, p[2], y + 8]
    }

    fn tab(&self, k: usize) -> [i32; 4] {
        let p = self.panel();
        let n = self.pages.len() as i32;
        let w = (p[2] - p[0] - 4) / n;
        let x = p[0] + 2 + k as i32 * w;
        [x, p[1] + 2, x + w, p[1] + 24]
    }

    /// Row `k`'s rectangle, None when it is scrolled out of view.
    fn row_rect(&self, k: usize) -> Option<[i32; 4]> {
        let at = k.checked_sub(self.top).filter(|&a| a < self.shown())?;
        let p = self.panel();
        let h = self.row_h();
        let y = p[1] + TOP + at as i32 * h;
        Some([p[0] + 10, y, p[2] - 10, y + h - 2])
    }

    fn tab_at(&self, x: i32, y: i32) -> Option<usize> {
        (0..self.pages.len()).find(|&k| inside(self.tab(k), x, y))
    }

    /// The row at (x, y), and whether it is on the left half of its value.
    fn row_at(&self, x: i32, y: i32) -> Option<(usize, bool)> {
        (0..self.count()).find_map(|k| {
            let r = self.row_rect(k)?;
            let v = value_rect(r);
            inside(r, x, y).then_some((k, x < (v[0] + v[2]) / 2))
        })
    }
}

const PANEL_W: i32 = 560;
const ROW_H: i32 = 32;
const ROW_H_SMALL: i32 = 18;
/// the rows' start below the panel's top (under the tabs), the room under them (notes)
const TOP: i32 = 38;
const BOTTOM: i32 = 60;
/// the tallest panel
const MAX_H: i32 = 460;

/// What a pad control does in the menu (the game's port says which control is which).
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum PadMenu {
    Up,
    Down,
    Left,
    Right,
    Enter,
    Back,
    Unbind,
    PageUp,
    PageDown,
    None,
}

fn value_rect(r: [i32; 4]) -> [i32; 4] {
    [r[0] + 270, r[1], r[2] - 10, r[3]]
}

fn inside(r: [i32; 4], x: i32, y: i32) -> bool {
    x >= r[0] && x < r[2] && y >= r[1] && y < r[3]
}

fn inset(r: [i32; 4], d: i32) -> [i32; 4] {
    [r[0] + d, r[1] + d, r[2] - d, r[3] - d]
}


/// The game's colours (`Game::palette`).
fn pal() -> crate::game::Palette {
    crate::game::game().palette()
}

struct Canvas {
    px: Vec<u32>,
}

impl Canvas {
    fn put(&mut self, x: i32, y: i32, c: u32) {
        if x >= 0 && x < OV_W && y >= 0 && y < OV_H {
            let p = &mut self.px[(y * OV_W + x) as usize];
            *p = over(*p, c);
        }
    }

    fn fill(&mut self, r: [i32; 4], c: u32) {
        for y in r[1]..r[3] {
            for x in r[0]..r[2] {
                self.put(x, y, c);
            }
        }
    }

    fn frame(&mut self, r: [i32; 4], c: u32) {
        self.fill([r[0], r[1], r[2], r[1] + 1], c);
        self.fill([r[0], r[3] - 1, r[2], r[3]], c);
        self.fill([r[0], r[1] + 1, r[0] + 1, r[3] - 1], c);
        self.fill([r[2] - 1, r[1] + 1, r[2], r[3] - 1], c);
    }

    /// A pad control's picture (atlas `cell`) with its top left at (x, y), `size` pixels.
    fn picture(&mut self, atlas: &[u8], cell: usize, x: i32, y: i32, size: i32) {
        let (cx, cy) = (cell % 4 * CELL, cell / 4 * CELL);
        for py in 0..size {
            for px in 0..size {
                // the mean of the atlas pixels this pixel covers
                let span = |p: i32| {
                    (
                        p as usize * CELL / size as usize,
                        ((p + 1) as usize * CELL / size as usize)
                            .max(p as usize * CELL / size as usize + 1),
                    )
                };
                let ((x0, x1), (y0, y1)) = (span(px), span(py));
                let mut sum = [0u32; 4];
                for sy in y0..y1 {
                    for sx in x0..x1 {
                        let o = ((cy + sy) * ATLAS.0 + cx + sx) * 4;
                        let a = atlas[o + 3] as u32;
                        for i in 0..3 {
                            sum[i] += atlas[o + i] as u32 * a;
                        }
                        sum[3] += a;
                    }
                }
                let n = ((x1 - x0) * (y1 - y0)) as u32;
                if sum[3] == 0 {
                    continue;
                }
                let rgb = |i: usize| sum[i] / sum[3];
                let c = (sum[3] / n) << 24 | rgb(0) << 16 | rgb(1) << 8 | rgb(2);
                self.put(x + px, y + py, c);
            }
        }
    }

    /// Text at `scale` with its top left at (x, y).
    fn text(&mut self, mut x: i32, y: i32, s: &str, c: u32, scale: i32) {
        for ch in s.chars() {
            if let Some(k) = pad_control(ch) {
                match atlas() {
                    Some(a) => {
                        let size = glyph_size(scale);
                        self.picture(a, CELLS[k], x, y + 4 * scale - size / 2, size);
                        x += size + scale;
                    }
                    None => {
                        let name = super::dinput::CONTROLS[k];
                        self.text(x, y, name, c, scale);
                        x += (text_width(name) + 1) * scale;
                    }
                }
                continue;
            }
            let Some((g, l, w)) = glyph(ch) else {
                x += 3 * scale;
                continue;
            };
            for (row, bits) in g.iter().enumerate() {
                for col in l..l + w {
                    if bits >> col & 1 != 0 {
                        let (px, py) = (x + (col - l) * scale, y + row as i32 * scale);
                        self.fill([px, py, px + scale, py + scale], c);
                    }
                }
            }
            x += (w + 1) * scale;
        }
    }

    /// Text in a rectangle: `align` 0 left, 1 centred, 2 right; vertically centred.
    fn label(&mut self, r: [i32; 4], s: &str, c: u32, align: u8, scale: i32) {
        let w = text_width(s) * scale;
        let x = match align {
            1 => (r[0] + r[2] - w) / 2,
            2 => r[2] - w,
            _ => r[0],
        };
        let y = (r[1] + r[3] - 8 * scale) / 2 + scale;
        // the shadow under letters (pad controls' pictures have none)
        let shadow = pal().shadow;
        if shadow != 0 && s.chars().all(|ch| pad_control(ch).is_none()) {
            self.text(x + scale.max(1), y + scale.max(1), s, shadow, scale);
        }
        self.text(x, y, s, c, scale);
    }
}

/// `c` (ARGB) over `p` (ARGB).
fn over(p: u32, c: u32) -> u32 {
    let a = c >> 24;
    if a == 255 || p >> 24 == 0 {
        return c;
    }
    let mix = |sh: u32| (((c >> sh) & 0xff) * a + ((p >> sh) & 0xff) * (255 - a)) / 255 << sh;
    (a.max(p >> 24) << 24) | mix(16) | mix(8) | mix(0)
}

/// Text's width at scale 1 (a pad control's picture at scale 2's size halved).
fn text_width(s: &str) -> i32 {
    let w: i32 = s
        .chars()
        .map(|ch| match pad_control(ch) {
            Some(_) if atlas().is_some() => glyph_size(1) + 1,
            Some(k) => text_width(super::dinput::CONTROLS[k]) + 1,
            None => glyph(ch).map_or(3, |g| g.2 + 1),
        })
        .sum();
    (w - 1).max(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pad_controls_in_text() {
        assert_eq!(pad_names(0), "-");
        let t = pad_names(1 << 3 | 1 << 0);
        let controls: Vec<_> = t.chars().filter_map(pad_control).collect();
        assert_eq!(controls, [0, 3]);
        assert_eq!(pad_control('A'), None);
        // every control of a pad, none of a device
        assert_eq!(super::super::dinput::CONTROLS[CELLS.len()], "D0");
    }

    /// A binding takes the next pad button (Start too) or key; an axis to learn waits for a
    /// control moved: the triggers (a wheel's pedals may press them) leave it waiting, another
    /// button or a key gives up.
    #[test]
    fn bindings_and_learning_wait() {
        use std::cell::RefCell;
        use std::rc::Rc;
        let got: Rc<RefCell<Vec<Bound>>> = Rc::default();
        let cleared = Rc::new(RefCell::new(0));
        let (g, c) = (got.clone(), cleared.clone());
        let rows = vec![
            Row::bind("Fire", "", || "-".into(), move |b| g.borrow_mut().push(b), || {}),
            Row::learn("Steering", "", || "-".into(), |_| {}, move || *c.borrow_mut() += 1),
        ];
        let page = Page {
            title: "Controls",
            rows,
        };
        let mut m = Menu::new(vec![page], (1920, 1080), false);
        let mut out = Vec::new();
        let key = |vk| Input::Key {
            vk,
            scan: 0,
            down: true,
            repeat: false,
        };
        // the binding: Enter, then Start
        m.input(&key(0x0d), &mut out).unwrap();
        assert!(m.capturing() && !m.learning());
        m.pad(15, PadMenu::None, &mut out).unwrap();
        assert!(!m.capturing());
        // again: a key
        m.input(&key(0x0d), &mut out).unwrap();
        m.input(&key(0x41), &mut out).unwrap();
        assert_eq!(*got.borrow(), [Bound::Pad(15), Bound::Key(0)]);
        // the axis: the triggers wait, A gives up; a key too; X clears
        m.input(&key(0x28), &mut out).unwrap();
        m.input(&key(0x0d), &mut out).unwrap();
        assert!(m.learning());
        m.pad(0, PadMenu::None, &mut out).unwrap();
        m.pad(1, PadMenu::None, &mut out).unwrap();
        assert!(m.learning());
        assert!(!m.learn(), "nothing moved");
        m.pad(3, PadMenu::Enter, &mut out).unwrap();
        assert!(!m.capturing());
        m.input(&key(0x0d), &mut out).unwrap();
        m.input(&key(0x41), &mut out).unwrap();
        assert!(!m.capturing());
        m.pad(4, PadMenu::Unbind, &mut out).unwrap();
        assert_eq!(*cleared.borrow(), 1);
        assert_eq!(got.borrow().len(), 2);
    }
}
