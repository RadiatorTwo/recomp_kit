//! COMCTL32's controls that a game builds a window of its own from: an image list, a list view
//! (icons with their names) and a toolbar. Granny's inventory is such a window (class "GVClass":
//! a SysListView32 of the things carried, a toolbar above it).
//!
//! The window the controls are in shows as a panel over the game's picture
//! (`window::set_panel`), where the game put it, in the colours of our overlays
//! (`Game::palette`). What the mouse does on the panel goes to the game as the controls'
//! notifications (NM_CLICK and NM_RCLICK of the list, WM_COMMAND of a toolbar button,
//! TTN_NEEDTEXT for a button's name) and never to the main window under it.
//!
//! Places are the screen's: ScreenToClient changes nothing here, so LVM_HITTEST gets the
//! cursor's place as it is. The screen is taken to be the overlay's size (640x480); a game with
//! another screen needs the places scaled here first.

use super::dialog::draw::{Canvas, inset, text_width};
use super::dialog::{OV_H, OV_W};
use super::user32::{self, Info, Msg};
use super::{Import, arg, cstr, cursor, gdi32, mem, put_cstr, window};
use recomp::rt::Cpu;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard};

const WM_CLOSE: u32 = 0x10;
const WM_NOTIFY: u32 = 0x4e;
const WM_COMMAND: u32 = 0x111;
const WM_MOUSEMOVE: u32 = 0x200;
const WM_USER: u32 = 0x400;
const NM_CLICK: u32 = -2i32 as u32;
const NM_RCLICK: u32 = -5i32 as u32;
const TTN_NEEDTEXT: u32 = -520i32 as u32;
/// Our own message to a toolbar: ask the game for the name of the button with command `wp`.
/// Posted, because asking calls the game: that needs the window's thread and its CPU.
const TIP: u32 = 0xbff1;

/// The caption's height, a toolbar's, a list cell's size, the scroll strip's width.
const CAPTION: i32 = 12;
const CELL_W: i32 = 54;
const CELL_H: i32 = 46;
const STRIP: i32 = 7;

struct Item {
    text: String,
    /// its picture's number in the list's image list
    image: i32,
    /// LVITEM's lParam
    param: u32,
}

#[derive(Default)]
struct List {
    /// the image list (LVM_SETIMAGELIST)
    images: u32,
    items: Vec<Item>,
    /// the first row shown
    top: i32,
}

struct Button {
    image: i32,
    /// its command
    id: u32,
    enabled: bool,
    /// a separator: a gap, no button
    gap: bool,
}

#[derive(Default)]
struct Bar {
    /// the pictures: a bitmap (0: one of the system's, not drawn) and the picture's number in it
    images: Vec<(u32, u32)>,
    /// a picture's size
    cell: (i32, i32),
    buttons: Vec<Button>,
    /// the name the game gave for the button with this command (`TIP`)
    tip: Option<(u32, String)>,
}

enum Kind {
    List(List),
    Bar(Bar),
}

struct Control {
    parent: u32,
    id: u32,
    kind: Kind,
}

/// What of a panel a place is on.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Spot {
    Close,
    /// a toolbar button, by its number
    Button(usize),
    /// a list item, by its number
    Item(usize),
    /// the list where no item is
    List,
    /// the scroll strip's upper and lower half
    Up,
    Down,
    Other,
}

/// A tool window as it is drawn: where its parts are.
#[derive(Default)]
struct Panel {
    hwnd: u32,
    rect: [i32; 4],
    title: String,
    close: [i32; 4],
    bar: u32,
    buttons: Vec<([i32; 4], usize)>,
    list: u32,
    area: [i32; 4],
    cells: Vec<([i32; 4], usize)>,
    /// the scroll strip, if the list has more rows than it shows: its place, the rows, the
    /// rows shown
    strip: Option<([i32; 4], i32, i32)>,
}

struct State {
    /// the image lists: their pictures
    lists: BTreeMap<u32, Vec<cursor::Icon>>,
    next_list: u32,
    controls: BTreeMap<u32, Control>,
    panels: Vec<Panel>,
    /// where the mouse is: the panel and its part
    hot: Option<(u32, Spot)>,
    /// mouse buttons that went down on a panel: their release is the panel's too
    held: [bool; 5],
    /// the NMHDR of a control's notification in guest memory, by control and code
    headers: BTreeMap<(u32, u32), u32>,
    /// the panels as drawn last: the game fills its list anew every frame, the same picture
    /// is not shown again
    drawn: Option<Vec<u32>>,
}

static STATE: Mutex<State> = Mutex::new(State {
    lists: BTreeMap::new(),
    next_list: 0x1d00_0000,
    controls: BTreeMap::new(),
    panels: Vec::new(),
    hot: None,
    held: [false; 5],
    headers: BTreeMap::new(),
    drawn: None,
});

/// There is a control or a panel: only then a message or the mouse can be ours.
static ANY: AtomicBool = AtomicBool::new(false);
/// Something a panel shows changed: drawn again at the next `refresh`.
static DIRTY: AtomicBool = AtomicBool::new(false);

fn state() -> MutexGuard<'static, State> {
    STATE.lock().unwrap_or_else(|e| e.into_inner())
}

/// Something a panel shows may have changed (a window moved, shown, gone; the screen's colours).
pub fn touch() {
    if ANY.load(Ordering::Relaxed) {
        DIRTY.store(true, Ordering::Relaxed);
    }
}

fn inside(r: [i32; 4], x: i32, y: i32) -> bool {
    x >= r[0] && x < r[2] && y >= r[1] && y < r[3]
}

/// CreateWindowExA made a window of `class`: a list view is ours.
pub fn created(hwnd: u32, class: &str, parent: u32, id: u32) {
    if !class.eq_ignore_ascii_case("SysListView32") {
        return;
    }
    let kind = Kind::List(List::default());
    state().controls.insert(hwnd, Control { parent, id, kind });
    ANY.store(true, Ordering::Relaxed);
    touch();
}

/// A window is gone: the control it was, and the controls in it (returned: they go with it).
pub fn destroyed(hwnd: u32) -> Vec<u32> {
    if !ANY.load(Ordering::Relaxed) {
        return Vec::new();
    }
    let mut s = state();
    let State {
        controls, headers, ..
    } = &mut *s;
    let inner: Vec<u32> = controls
        .iter()
        .filter(|(_, c)| c.parent == hwnd)
        .map(|(&h, _)| h)
        .collect();
    controls.retain(|&h, c| h != hwnd && c.parent != hwnd);
    headers.retain(|k, &mut a| {
        let keep = controls.contains_key(&k.0);
        if !keep {
            super::free(a);
        }
        keep
    });
    drop(s);
    touch();
    inner
}

// ---- the panel's parts ---------------------------------------------------------------------

/// The buttons of a toolbar from (x, y) on, each `w` x `h`: their places and numbers (a
/// separator is a gap).
fn button_rects(x: i32, y: i32, (w, h): (i32, i32), buttons: &[Button]) -> Vec<([i32; 4], usize)> {
    let mut x = x;
    let mut out = Vec::new();
    for (k, b) in buttons.iter().enumerate() {
        if b.gap {
            x += 6;
            continue;
        }
        out.push(([x, y, x + w, y + h], k));
        x += w + 1;
    }
    out
}

/// The cells of `count` list items in `area`, row after row from row `top` on (whole rows
/// only): the place and number of each item shown, the first row shown (`top` brought into
/// range), and the scroll strip with the rows there are and the rows shown, if not all show.
#[allow(clippy::type_complexity)]
fn cell_rects(
    area: [i32; 4],
    count: usize,
    top: i32,
) -> (Vec<([i32; 4], usize)>, i32, Option<([i32; 4], i32, i32)>) {
    let shown = ((area[3] - area[1]) / CELL_H).max(1);
    let rows_of = |w: i32| {
        let cols = (w / CELL_W).max(1);
        (cols, (count as i32 + cols - 1) / cols)
    };
    let full = area[2] - area[0];
    let (mut cols, mut rows) = rows_of(full);
    let mut w = full;
    let mut strip = None;
    if rows > shown {
        w = full - STRIP;
        (cols, rows) = rows_of(w);
        strip = Some(([area[2] - STRIP, area[1], area[2], area[3]], rows, shown));
    }
    let top = top.clamp(0, (rows - shown).max(0));
    let cw = w / cols;
    let cells = (0..count)
        .filter_map(|k| {
            let (col, row) = (k as i32 % cols, k as i32 / cols - top);
            (0..shown).contains(&row).then(|| {
                let (x, y) = (area[0] + col * cw, area[1] + row * CELL_H);
                ([x, y, x + cw, y + CELL_H], k)
            })
        })
        .collect();
    (cells, top, strip)
}

/// Where the parts of the tool window `hwnd` are, with its controls.
fn lay_out(hwnd: u32, info: &Info, controls: &mut BTreeMap<u32, Control>) -> Panel {
    let inner = inset(info.rect, 2);
    let mut p = Panel {
        hwnd,
        rect: info.rect,
        title: info.title.clone(),
        close: [inner[2] - CAPTION, inner[1], inner[2], inner[1] + CAPTION],
        ..Panel::default()
    };
    let mut y = inner[1] + CAPTION + 1;
    for (&h, c) in controls.iter_mut().filter(|(_, c)| c.parent == hwnd) {
        match &mut c.kind {
            Kind::Bar(b) if p.bar == 0 => {
                p.bar = h;
                if b.buttons.iter().any(|b| !b.gap) {
                    let size = (b.cell.0 + 4, b.cell.1 + 4);
                    p.buttons = button_rects(inner[0] + 2, y + 1, size, &b.buttons);
                    y += size.1 + 3;
                }
            }
            _ => {}
        }
    }
    for (&h, c) in controls.iter_mut().filter(|(_, c)| c.parent == hwnd) {
        match &mut c.kind {
            Kind::List(l) if p.list == 0 => {
                p.list = h;
                p.area = [inner[0], y, inner[2], inner[3]];
                (p.cells, l.top, p.strip) = cell_rects(p.area, l.items.len(), l.top);
            }
            _ => {}
        }
    }
    p
}

impl Panel {
    fn spot(&self, x: i32, y: i32) -> Spot {
        if inside(self.close, x, y) {
            return Spot::Close;
        }
        if let Some(b) = self.buttons.iter().find(|b| inside(b.0, x, y)) {
            return Spot::Button(b.1);
        }
        if let Some((r, ..)) = self.strip
            && inside(r, x, y)
        {
            return if y < (r[1] + r[3]) / 2 { Spot::Up } else { Spot::Down };
        }
        if let Some(c) = self.cells.iter().find(|c| inside(c.0, x, y)) {
            return Spot::Item(c.1);
        }
        if self.list != 0 && inside(self.area, x, y) {
            return Spot::List;
        }
        Spot::Other
    }
}

/// The windows the controls are in, laid out and drawn again if something changed
/// (`touch`). Called where the window's messages are made, without user32's lock held.
pub fn refresh() {
    if !DIRTY.swap(false, Ordering::Relaxed) {
        return;
    }
    // the windows' places first and without our lock: user32 calls us with its own held
    let parents: BTreeSet<u32> = state().controls.values().map(|c| c.parent).collect();
    let infos: Vec<(u32, Info)> = parents
        .into_iter()
        .filter_map(|h| Some((h, user32::info(h)?)))
        .filter(|(_, i)| i.shown)
        .collect();
    let mut s = state();
    let st = &mut *s;
    st.panels = infos
        .iter()
        .map(|(h, i)| lay_out(*h, i, &mut st.controls))
        .collect();
    if st.hot.is_some_and(|(h, _)| st.panels.iter().all(|p| p.hwnd != h)) {
        st.hot = None;
    }
    ANY.store(
        !st.controls.is_empty() || !st.panels.is_empty(),
        Ordering::Relaxed,
    );
    let px = draw(st);
    if px == st.drawn {
        return;
    }
    st.drawn = px.clone();
    drop(s);
    window::set_panel(px);
}

// ---- drawing ---------------------------------------------------------------------------------

/// A picture of RGBA bytes, `w` wide, with its top left at (x, y).
fn picture(cv: &mut Canvas, x: i32, y: i32, w: i32, rgba: &[u8]) {
    for (k, p) in rgba.chunks_exact(4).enumerate() {
        if p[3] != 0 {
            let c = 0xff00_0000 | (p[0] as u32) << 16 | (p[1] as u32) << 8 | p[2] as u32;
            cv.put(x + k as i32 % w, y + k as i32 / w, c);
        }
    }
}

/// Picture `k` of a toolbar's bitmap (pictures of `cell` side by side) as RGBA bytes, in the
/// screen's colours `palette`. The system's light grey is the button's face: clear.
fn bar_picture(bitmap: u32, k: u32, cell: (i32, i32), palette: &[u32]) -> Option<Vec<u8>> {
    let (d, px) = gdi32::ddb(bitmap)?;
    let stride = ((d.w * d.bpp).div_ceil(16) * 2) as usize;
    let mut out = Vec::with_capacity((cell.0 * cell.1 * 4) as usize);
    for y in 0..cell.1 as u32 {
        for x in 0..cell.0 as u32 {
            let sx = k * cell.0 as u32 + x;
            let row = px.get(y as usize * stride..).unwrap_or(&[]);
            let at = |n: usize| row.get(sx as usize * n..sx as usize * n + n);
            let rgb = if sx >= d.w || y >= d.h {
                None
            } else {
                match d.bpp {
                    1 => row
                        .get(sx as usize / 8)
                        .map(|b| if b & (0x80 >> (sx % 8)) != 0 { 0xff_ffff } else { 0 }),
                    8 => at(1).map(|p| palette.get(p[0] as usize).copied().unwrap_or(0)),
                    16 => at(2).map(|p| {
                        let v = u16::from_le_bytes([p[0], p[1]]) as u32;
                        let c = |s: u32| (v >> s & 31) * 255 / 31;
                        c(10) << 16 | c(5) << 8 | c(0)
                    }),
                    24 | 32 => at(d.bpp as usize / 8)
                        .map(|p| (p[2] as u32) << 16 | (p[1] as u32) << 8 | p[0] as u32),
                    _ => None,
                }
            };
            match rgb.filter(|&c| c & 0xff_ffff != 0xc0_c0c0) {
                Some(c) => out.extend([(c >> 16) as u8, (c >> 8) as u8, c as u8, 255]),
                None => out.extend([0, 0, 0, 0]),
            }
        }
    }
    Some(out)
}

/// A name in a small box under `r` (above it at the screen's lower edge).
fn tip(cv: &mut Canvas, r: [i32; 4], text: &str) {
    let pal = crate::game::game().palette();
    let w = text_width(text) + 8;
    let x = ((r[0] + r[2] - w) / 2).clamp(0, (OV_W - w).max(0));
    let y = if r[3] + 13 <= OV_H { r[3] + 1 } else { r[1] - 13 };
    let b = [x, y, x + w, y + 12];
    cv.fill(b, pal.face | 0xff00_0000);
    cv.frame(b, pal.edge_hi);
    cv.label(b, text, pal.text, 1);
}

/// The panels as an overlay's pixels (none: nothing to show).
fn draw(s: &State) -> Option<Vec<u32>> {
    if s.panels.is_empty() {
        return None;
    }
    let pal = crate::game::game().palette();
    let colors = super::ddraw::screen_palette();
    let mut cv = Canvas::new();
    for p in &s.panels {
        let hot = s.hot.filter(|h| h.0 == p.hwnd).map(|h| h.1);
        cv.fill(p.rect, pal.panel | 0xff00_0000);
        cv.frame(p.rect, pal.edge_hi);
        cv.frame(inset(p.rect, 1), pal.edge);
        let inner = inset(p.rect, 2);
        let bar = [inner[0], inner[1], inner[2], inner[1] + CAPTION];
        cv.fill(bar, pal.caption);
        cv.label([bar[0] + 4, bar[1], p.close[0], bar[3]], &p.title, pal.text, 0);
        if hot == Some(Spot::Close) {
            cv.fill(p.close, pal.face_hot);
        }
        cv.label(p.close, "x", pal.text, 1);
        let mut name: Option<([i32; 4], String)> = None;
        if let Some(Control { kind: Kind::Bar(b), .. }) = s.controls.get(&p.bar) {
            for &(r, k) in &p.buttons {
                let (button, over) = (&b.buttons[k], hot == Some(Spot::Button(k)));
                cv.fill(r, if over { pal.face_hot } else { pal.face });
                cv.frame(r, pal.edge);
                let image = usize::try_from(button.image).ok().and_then(|i| b.images.get(i));
                if let Some(px) = image.and_then(|&(bm, n)| bar_picture(bm, n, b.cell, &colors)) {
                    picture(&mut cv, r[0] + 2, r[1] + 2, b.cell.0, &px);
                }
                if over && let Some((_, text)) = b.tip.as_ref().filter(|t| t.0 == button.id) {
                    name = Some((r, text.clone()));
                }
            }
        }
        if let Some(Control { kind: Kind::List(l), .. }) = s.controls.get(&p.list) {
            cv.fill(p.area, pal.well);
            let images = s.lists.get(&l.images);
            for &(r, k) in &p.cells {
                let (item, over) = (&l.items[k], hot == Some(Spot::Item(k)));
                if over {
                    cv.fill(inset(r, 1), pal.select);
                }
                let icon = usize::try_from(item.image)
                    .ok()
                    .and_then(|i| images.and_then(|v| v.get(i)));
                if let Some(i) = icon {
                    let (w, h) = (i.w as i32, i.h as i32);
                    let (x, y) = ((r[0] + r[2] - w) / 2, r[1] + 2 + (32 - h).max(0) / 2);
                    picture(&mut cv, x, y, w, &i.rgba(&colors));
                }
                let below = [r[0] + 1, r[3] - 11, r[2] - 1, r[3] - 1];
                let wide = text_width(&item.text) > below[2] - below[0];
                cv.label(below, &item.text, pal.text, if wide { 0 } else { 1 });
                if over && wide {
                    name = Some((r, item.text.clone()));
                }
            }
            if let Some((r, rows, shown)) = p.strip {
                cv.fill(r, pal.face);
                let h = r[3] - r[1];
                let thumb = [
                    r[0] + 1,
                    r[1] + h * l.top / rows,
                    r[2] - 1,
                    r[1] + h * (l.top + shown) / rows,
                ];
                let over = matches!(hot, Some(Spot::Up | Spot::Down));
                cv.fill(thumb, if over { pal.edge_hi } else { pal.edge });
            }
        }
        if let Some((r, text)) = name {
            tip(&mut cv, r, &text);
        }
    }
    Some(cv.px)
}

// ---- the mouse -------------------------------------------------------------------------------

/// What the mouse did (a button: 0 left, 1 right, 2 middle...; the wheel's lines, positive
/// away from the user).
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Mouse {
    Move,
    Down(u8),
    Up(u8),
    Wheel(i32),
}

/// The mouse at (x, y) of the screen: on a panel, the messages this makes for the game
/// (`None`: not on one, the main window's). Called with user32's lock held: nothing of
/// user32's is asked here.
pub fn mouse(x: i32, y: i32, what: Mouse) -> Option<Vec<Msg>> {
    // under a dialog (the game's save dialog, opened from a toolbar button) a panel is not shown
    if !ANY.load(Ordering::Relaxed) || super::dialog::any_open() {
        return None;
    }
    let mut s = state();
    let s = &mut *s;
    // a button that went down on a panel comes up there, wherever the mouse is by then
    if let Mouse::Up(b) = what
        && std::mem::take(&mut s.held[b as usize % 5])
    {
        return Some(Vec::new());
    }
    let at = s.panels.iter().rev().find(|p| inside(p.rect, x, y));
    let found = at.map(|p| (p.hwnd, p.spot(x, y)));
    let mut out = Vec::new();
    if found != s.hot {
        s.hot = found;
        touch();
        // a button's name: asked once it is under the mouse
        if let (Some(p), Some((_, Spot::Button(k)))) = (at, found)
            && let Some(Control { kind: Kind::Bar(b), .. }) = s.controls.get(&p.bar)
            && b.tip.as_ref().is_none_or(|t| t.0 != b.buttons[k].id)
        {
            out.push(Msg { hwnd: p.bar, msg: TIP, wp: b.buttons[k].id, lp: 0 });
        }
    }
    let (p, spot) = (at?, found?.1);
    let lp = (x as u32 & 0xffff) | (y as u32) << 16;
    let to_panel = |msg, wp, lp| Msg { hwnd: p.hwnd, msg, wp, lp };
    match what {
        Mouse::Move => out.insert(0, to_panel(WM_MOUSEMOVE, 0, lp)),
        Mouse::Up(_) => {}
        Mouse::Down(b) => {
            s.held[b as usize % 5] = true;
            let on_list = matches!(spot, Spot::Item(_) | Spot::List);
            match (b, spot) {
                (0, Spot::Close) => out.push(to_panel(WM_CLOSE, 0, 0)),
                (0, Spot::Button(k)) => {
                    if let Some(Control { kind: Kind::Bar(bar), .. }) = s.controls.get(&p.bar)
                        && bar.buttons[k].enabled
                    {
                        out.push(to_panel(WM_COMMAND, bar.buttons[k].id, p.bar));
                    }
                }
                (0, Spot::Up | Spot::Down) => {
                    let rows = p.strip.map_or(1, |s| s.2);
                    scroll(&mut s.controls, p.list, if spot == Spot::Up { -rows } else { rows });
                }
                (0 | 1, _) if on_list => {
                    let code = if b == 0 { NM_CLICK } else { NM_RCLICK };
                    let id = s.controls.get(&p.list).map_or(0, |c| c.id);
                    let hdr = *s.headers.entry((p.list, code)).or_insert_with(|| {
                        let a = super::alloc(12);
                        for (k, v) in [p.list, id, code].into_iter().enumerate() {
                            mem().wr32(a + 4 * k as u32, v);
                        }
                        a
                    });
                    out.push(to_panel(WM_NOTIFY, id, hdr));
                }
                _ => {}
            }
        }
        Mouse::Wheel(n) => scroll(&mut s.controls, p.list, -n),
    }
    Some(out)
}

/// Move a list by `rows` (the next `refresh` keeps it in range).
fn scroll(controls: &mut BTreeMap<u32, Control>, list: u32, rows: i32) {
    if let Some(Control { kind: Kind::List(l), .. }) = controls.get_mut(&list) {
        l.top = (l.top + rows).max(0);
        touch();
    }
}

// ---- the controls' messages --------------------------------------------------------------------

/// A message to a control of ours: its answer (`None`: not ours, or one every window has).
pub fn message(c: &mut Cpu, hwnd: u32, msg: u32, wp: u32, lp: u32) -> Option<u32> {
    if !ANY.load(Ordering::Relaxed) || msg < WM_USER {
        return None;
    }
    if msg == TIP {
        let parent = state().controls.get(&hwnd)?.parent;
        let text = needed_text(c, parent, hwnd, wp);
        if let Some(Control { kind: Kind::Bar(b), .. }) = state().controls.get_mut(&hwnd) {
            b.tip = Some((wp, text));
        }
        touch();
        return Some(0);
    }
    let mut s = state();
    let s = &mut *s;
    let r = match &mut s.controls.get_mut(&hwnd)?.kind {
        Kind::List(l) => list_message(l, s.panels.iter().find(|p| p.list == hwnd), msg, wp, lp),
        Kind::Bar(b) => bar_message(b, hwnd, msg, wp, lp),
    };
    touch();
    Some(r)
}

/// TTN_NEEDTEXT to `parent` for the toolbar button with command `id`: the name the game gives.
fn needed_text(c: &mut Cpu, parent: u32, bar: u32, id: u32) -> String {
    // NMTTDISPINFOA: NMHDR, lpszText, szText[80], hinst, uFlags, lParam
    let (m, p) = (mem(), super::alloc(0x70));
    for k in 0..0x70 / 4 {
        m.wr32(p + 4 * k, 0);
    }
    for (k, v) in [bar, id, TTN_NEEDTEXT, p + 16].into_iter().enumerate() {
        m.wr32(p + 4 * k as u32, v);
    }
    user32::send(c, parent, WM_NOTIFY, id, p);
    // the game's text may be a buffer on its stack: read at once
    let text = m.rd32(p + 12);
    let text = if text > 0xffff { cstr(text) } else { String::new() };
    super::free(p);
    text
}

/// LVITEMA: mask (1 text, 2 image, 4 lParam), iItem, iSubItem, state, stateMask, pszText,
/// cchTextMax, iImage, lParam.
fn list_message(l: &mut List, panel: Option<&Panel>, msg: u32, wp: u32, lp: u32) -> u32 {
    let m = mem();
    match msg {
        // LVM_SETBKCOLOR, LVM_SETTEXTCOLOR, LVM_SETTEXTBKCOLOR: the panel has our colours
        0x1001 | 0x1024 | 0x1026 => 1,
        // LVM_SETIMAGELIST(kind, list): the list before
        0x1003 => std::mem::replace(&mut l.images, lp),
        // LVM_GETITEMCOUNT
        0x1004 => l.items.len() as u32,
        // LVM_GETITEMA
        0x1005 => {
            let Some(i) = l.items.get(m.rd32(lp + 4) as usize) else {
                return 0;
            };
            let mask = m.rd32(lp);
            if mask & 1 != 0 {
                put_cstr(m.rd32(lp + 0x14), &i.text, m.rd32(lp + 0x18));
            }
            if mask & 2 != 0 {
                m.wr32(lp + 0x1c, i.image as u32);
            }
            if mask & 4 != 0 {
                m.wr32(lp + 0x20, i.param);
            }
            1
        }
        // LVM_INSERTITEMA: the item's number
        0x1007 => {
            let mask = m.rd32(lp);
            let text = m.rd32(lp + 0x14);
            let item = Item {
                text: if mask & 1 != 0 && text > 0xffff { cstr(text) } else { String::new() },
                image: if mask & 2 != 0 { m.rd32(lp + 0x1c) as i32 } else { -1 },
                param: if mask & 4 != 0 { m.rd32(lp + 0x20) } else { 0 },
            };
            let at = (m.rd32(lp + 4) as usize).min(l.items.len());
            l.items.insert(at, item);
            at as u32
        }
        // LVM_DELETEITEM
        0x1008 => {
            let ours = (wp as usize) < l.items.len();
            if ours {
                l.items.remove(wp as usize);
            }
            ours as u32
        }
        // LVM_DELETEALLITEMS
        0x1009 => {
            l.items.clear();
            1
        }
        // LVM_SETITEMPOSITION: the items stand in their order, row after row
        0x100f => 1,
        // LVM_HITTEST(LVHITTESTINFO: pt, flags, iItem): the item at a place, or -1
        0x1012 => {
            let (x, y) = (m.rd32(lp) as i32, m.rd32(lp + 4) as i32);
            let hit = panel.and_then(|p| p.cells.iter().find(|c| inside(c.0, x, y)));
            // LVHT_ONITEMICON, or LVHT_NOWHERE
            m.wr32(lp + 8, if hit.is_some() { 2 } else { 1 });
            let item = hit.map_or(u32::MAX, |c| c.1 as u32);
            m.wr32(lp + 12, item);
            item
        }
        // LVM_SETITEMTEXTA(item, LVITEMA)
        0x102e => {
            let text = m.rd32(lp + 0x14);
            match l.items.get_mut(wp as usize) {
                Some(i) if m.rd32(lp + 8) == 0 && text > 0xffff => {
                    i.text = cstr(text);
                    1
                }
                _ => 0,
            }
        }
        _ => 0,
    }
}

/// TBBUTTON, 20 bytes: iBitmap, idCommand, fsState (4: enabled), fsStyle (1: separator), ...
fn buttons_at(p: u32, n: u32) -> Vec<Button> {
    let m = mem();
    (0..n)
        .map(|k| p + 20 * k)
        .map(|b| Button {
            image: m.rd32(b) as i32,
            id: m.rd32(b + 4),
            enabled: m.rd8(b + 8) & 4 != 0,
            gap: m.rd8(b + 9) & 1 != 0,
        })
        .collect()
}

fn bar_message(b: &mut Bar, hwnd: u32, msg: u32, wp: u32, lp: u32) -> u32 {
    let m = mem();
    match msg {
        // TB_ADDBITMAP(pictures, TBADDBITMAP: instance, bitmap): the first new picture's number
        0x413 => {
            let first = b.images.len() as u32;
            // an instance: a resource (the system's own pictures), not drawn
            let bitmap = if m.rd32(lp) == 0 { m.rd32(lp + 4) } else { 0 };
            b.images.extend((0..wp).map(|k| (bitmap, k)));
            first
        }
        // TB_ADDBUTTONS(count, TBBUTTON[])
        0x414 => {
            b.buttons.extend(buttons_at(lp, wp));
            1
        }
        // TB_DELETEBUTTON(number)
        0x416 => {
            let ours = (wp as usize) < b.buttons.len();
            if ours {
                b.buttons.remove(wp as usize);
            }
            ours as u32
        }
        // TB_BUTTONCOUNT
        0x418 => b.buttons.len() as u32,
        // TB_GETTOOLTIPS: the names show on the panel, the toolbar stands for their window
        0x423 => hwnd,
        _ => 0,
    }
}

// ---- COMCTL32's functions --------------------------------------------------------------------

/// ImageList_Create(cx, cy, flags, initial, grow): an empty list.
fn image_list_create(_: &mut Cpu) -> u32 {
    let mut s = state();
    s.next_list += 4;
    let h = s.next_list;
    s.lists.insert(h, Vec::new());
    h
}

/// ImageList_ReplaceIcon(list, number, icon): a copy of the icon in place of picture `number`,
/// or as a new picture (-1); the picture's number, -1 if there is no such icon or list.
fn image_list_replace_icon(c: &mut Cpu) -> u32 {
    let (list, at, icon) = (arg(c, 0), arg(c, 1) as i32, arg(c, 2));
    let Some(icon) = cursor::copy(icon) else {
        return u32::MAX;
    };
    let mut s = state();
    let Some(l) = s.lists.get_mut(&list) else {
        return u32::MAX;
    };
    let at = match usize::try_from(at) {
        Ok(k) if k < l.len() => {
            l[k] = icon;
            k
        }
        Ok(_) => return u32::MAX,
        Err(_) => {
            l.push(icon);
            l.len() - 1
        }
    };
    drop(s);
    touch();
    at as u32
}

/// ImageList_Remove(list, number): that picture, or all (-1).
fn image_list_remove(c: &mut Cpu) -> u32 {
    let (list, at) = (arg(c, 0), arg(c, 1) as i32);
    let mut s = state();
    let Some(l) = s.lists.get_mut(&list) else {
        return 0;
    };
    match usize::try_from(at) {
        Ok(k) if k < l.len() => drop(l.remove(k)),
        Ok(_) => return 0,
        Err(_) => l.clear(),
    }
    drop(s);
    touch();
    1
}

/// ImageList_Destroy(list).
fn image_list_destroy(c: &mut Cpu) -> u32 {
    state().lists.remove(&arg(c, 0)).is_some() as u32
}

/// CreateToolbarEx(parent, style, id, pictures, instance, bitmap, buttons, count, button's
/// width and height, picture's width and height, TBBUTTON's size): the toolbar's window.
fn create_toolbar_ex(c: &mut Cpu) -> u32 {
    let a: Vec<u32> = (0..13).map(|k| arg(c, k)).collect();
    let cell = (
        if a[10] as i32 > 0 { a[10] as i32 } else { 16 },
        if a[11] as i32 > 0 { a[11] as i32 } else { 16 },
    );
    let width = user32::info(a[0]).map_or(OV_W, |i| i.rect[2] - i.rect[0]);
    let hwnd = user32::create_control("ToolbarWindow32", a[0], a[2], a[1], [0, 0, width, cell.1 + 7]);
    // the pictures of a resource (the system's own for instance -1) are not drawn
    let bitmap = if a[4] == 0 { a[5] } else { 0 };
    let bar = Bar {
        images: (0..a[3]).map(|k| (bitmap, k)).collect(),
        cell,
        buttons: if a[6] != 0 { buttons_at(a[6], a[7]) } else { Vec::new() },
        tip: None,
    };
    let (parent, id, kind) = (a[0], a[2], Kind::Bar(bar));
    state().controls.insert(hwnd, Control { parent, id, kind });
    ANY.store(true, Ordering::Relaxed);
    touch();
    hwnd
}

pub const IMPORTS: &[Import] = &[
    ("ImageList_Create", 5, image_list_create),
    ("ImageList_ReplaceIcon", 3, image_list_replace_icon),
    ("ImageList_Remove", 2, image_list_remove),
    ("ImageList_Destroy", 1, image_list_destroy),
    ("CreateToolbarEx", 13, create_toolbar_ex),
];

#[cfg(test)]
mod tests {
    use super::*;

    fn button(id: u32, gap: bool) -> Button {
        Button { image: 0, id, enabled: true, gap }
    }

    #[test]
    fn list_items_stand_in_rows_of_whole_cells() {
        // 164 wide: three cells of 54 a row; 100 high: two rows
        let (cells, top, strip) = cell_rects([2, 20, 166, 120], 5, 0);
        assert_eq!((top, strip), (0, None));
        assert_eq!(cells.len(), 5);
        assert_eq!(cells[0], ([2, 20, 56, 66], 0));
        assert_eq!(cells[2], ([110, 20, 164, 66], 2));
        assert_eq!(cells[3], ([2, 66, 56, 112], 3));
    }

    #[test]
    fn a_list_with_more_rows_than_fit_scrolls() {
        // 7 items, two rows of three show: a strip takes 7 of the width (157: two cells a row
        // now, four rows)
        let area = [2, 20, 166, 120];
        let (cells, top, strip) = cell_rects(area, 7, 0);
        assert_eq!(top, 0);
        assert_eq!(strip, Some(([159, 20, 166, 120], 4, 2)));
        assert_eq!(cells.iter().map(|c| c.1).collect::<Vec<_>>(), [0, 1, 2, 3]);
        // scrolled past the end: the last two rows
        let (cells, top, _) = cell_rects(area, 7, 9);
        assert_eq!(top, 2);
        assert_eq!(cells.iter().map(|c| c.1).collect::<Vec<_>>(), [4, 5, 6]);
        assert_eq!(cells[0].0, [2, 20, 80, 66]);
    }

    #[test]
    fn an_empty_list_has_no_cells() {
        assert_eq!(cell_rects([0, 0, 164, 100], 0, 3), (Vec::new(), 0, None));
    }

    #[test]
    fn a_separator_is_a_gap_between_buttons() {
        let b = [button(7, false), button(0, true), button(9, false)];
        let r = button_rects(4, 16, (20, 20), &b);
        assert_eq!(r, [([4, 16, 24, 36], 0), ([31, 16, 51, 36], 2)]);
    }

    #[test]
    fn a_place_on_a_panel_is_its_part() {
        let p = Panel {
            rect: [460, 310, 630, 470],
            close: [616, 312, 628, 324],
            buttons: vec![([464, 326, 484, 346], 0)],
            list: 8,
            area: [462, 349, 628, 468],
            cells: vec![([462, 349, 516, 395], 0)],
            strip: Some(([621, 349, 628, 468], 4, 2)),
            ..Panel::default()
        };
        assert_eq!(p.spot(620, 315), Spot::Close);
        assert_eq!(p.spot(470, 330), Spot::Button(0));
        assert_eq!(p.spot(470, 360), Spot::Item(0));
        assert_eq!(p.spot(560, 360), Spot::List);
        assert_eq!(p.spot(624, 360), Spot::Up);
        assert_eq!(p.spot(624, 460), Spot::Down);
        assert_eq!(p.spot(500, 316), Spot::Other);
    }
}
