//! Cursors and icons a game makes itself from bitmaps (CreateIconIndirect) and shows with
//! SetCursor: an adventure's mouse pointers. The window shows them as the system's cursor
//! (`window::set_cursor`), scaled as the picture is.

use super::gdi32;
use super::{arg, mem, window};
use recomp::rt::Cpu;
use std::collections::BTreeMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, Ordering};

/// The colours of an icon's pixels, rows from the top.
#[derive(Clone, Debug, PartialEq)]
enum Colors {
    /// only the mask's two halves: black, white, transparent
    Mono,
    /// numbers of the screen's palette (a bitmap of 8 bits on a screen of 256 colours): the
    /// colours are the palette's when the cursor is set
    Indexed(Vec<u8>),
    /// 0RGB
    Rgb(Vec<u32>),
}

/// An icon or cursor as CreateIconIndirect copied it from its bitmaps.
#[derive(Clone, Debug, PartialEq)]
pub struct Icon {
    pub w: u32,
    pub h: u32,
    hot: (u32, u32),
    /// the AND mask, a pixel each: the screen shows through
    clear: Vec<bool>,
    /// mono only, the XOR mask: white (and where the screen shows through: inverted)
    white: Vec<bool>,
    colors: Colors,
}

/// Bit `x` of a row of a bitmap of 1 bit a pixel (the leftmost pixel is the highest bit).
fn bit(row: &[u8], x: u32) -> bool {
    row.get(x as usize / 8)
        .is_some_and(|b| b & (0x80 >> (x % 8)) != 0)
}

impl Icon {
    /// From the mask bitmap (1 bit a pixel; without a colour bitmap twice the height: AND
    /// mask above, XOR mask below) and the colour bitmap, each (width, height, bits a pixel,
    /// pixels with rows padded to 16 bits).
    fn new(
        hot: (u32, u32),
        (mw, mh, mbpp, mask): (u32, u32, u32, &[u8]),
        color: Option<(u32, u32, u32, &[u8])>,
    ) -> Option<Icon> {
        if mbpp != 1 || mw == 0 || mh == 0 {
            return None;
        }
        let mstride = (mw.div_ceil(16) * 2) as usize;
        let (w, h) = match color {
            Some((w, h, ..)) => (w, h),
            None => (mw, mh / 2),
        };
        if w > mw || h > mh || w == 0 || h == 0 {
            return None;
        }
        let mask_bit = |x: u32, y: u32| mask.get(y as usize * mstride..).is_some_and(|r| bit(r, x));
        let each = |f: &dyn Fn(u32, u32) -> bool| -> Vec<bool> {
            (0..h).flat_map(|y| (0..w).map(move |x| (x, y))).map(|(x, y)| f(x, y)).collect()
        };
        let clear = each(&|x, y| mask_bit(x, y));
        let (white, colors) = match color {
            None => (each(&|x, y| mask_bit(x, y + h)), Colors::Mono),
            Some((_, _, bpp, px)) => {
                let stride = ((w * bpp).div_ceil(16) * 2) as usize;
                let at = |x: u32, y: u32, n: usize| -> &[u8] {
                    let o = y as usize * stride + x as usize * n;
                    px.get(o..o + n).unwrap_or(&[0, 0, 0, 0][..n])
                };
                let all = |f: &dyn Fn(u32, u32) -> u32| -> Vec<u32> {
                    (0..h).flat_map(|y| (0..w).map(move |x| (x, y))).map(|(x, y)| f(x, y)).collect()
                };
                let colors = match bpp {
                    8 => Colors::Indexed(all(&|x, y| at(x, y, 1)[0] as u32).iter().map(|&v| v as u8).collect()),
                    // 555
                    16 => Colors::Rgb(all(&|x, y| {
                        let v = u16::from_le_bytes([at(x, y, 2)[0], at(x, y, 2)[1]]) as u32;
                        let c = |s: u32| (v >> s & 31) * 255 / 31;
                        c(10) << 16 | c(5) << 8 | c(0)
                    })),
                    24 | 32 => Colors::Rgb(all(&|x, y| {
                        let p = at(x, y, bpp as usize / 8);
                        (p[2] as u32) << 16 | (p[1] as u32) << 8 | p[0] as u32
                    })),
                    _ => return None,
                };
                (Vec::new(), colors)
            }
        };
        Some(Icon { w, h, hot, clear, white, colors })
    }

    /// The icon as RGBA bytes with the screen's palette (256 times 0RGB). Where a mono cursor
    /// would invert the screen it is black: a system cursor has no inverting pixels.
    pub fn rgba(&self, palette: &[u32]) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.clear.len() * 4);
        for (k, &clear) in self.clear.iter().enumerate() {
            let rgb = match &self.colors {
                Colors::Mono => {
                    let white = self.white[k];
                    match (clear, white) {
                        (true, false) => None,
                        (true, true) => Some(0),
                        (false, w) => Some(if w { 0xffffff } else { 0 }),
                    }
                }
                Colors::Indexed(px) => (!clear).then(|| palette.get(px[k] as usize).copied().unwrap_or(0)),
                Colors::Rgb(px) => (!clear).then_some(px[k]),
            };
            match rgb {
                Some(c) => out.extend([(c >> 16) as u8, (c >> 8) as u8, c as u8, 255]),
                None => out.extend([0, 0, 0, 0]),
            }
        }
        out
    }
}

static ICONS: Mutex<BTreeMap<u32, Icon>> = Mutex::new(BTreeMap::new());

fn icons() -> std::sync::MutexGuard<'static, BTreeMap<u32, Icon>> {
    ICONS.lock().unwrap_or_else(|e| e.into_inner())
}

/// The cursor set last (SetCursor's handle; the arrow at first).
static CURRENT: AtomicU32 = AtomicU32::new(ARROW);

/// What LoadCursorA and LoadIconA give: the system's arrow stands for all of them.
pub const ARROW: u32 = 0x5500;

/// CreateIconIndirect(ICONINFO*: icon or cursor, hot spot x, y, mask bitmap, colour bitmap):
/// a copy of the two bitmaps (the game deletes them afterwards).
pub fn create_icon_indirect(c: &mut Cpu) -> u32 {
    static NEXT: AtomicU32 = AtomicU32::new(0x1c00_0000);
    let (m, p) = (mem(), arg(c, 0));
    let is_icon = m.rd32(p) != 0;
    let (mask, color) = (gdi32::ddb(m.rd32(p + 12)), gdi32::ddb(m.rd32(p + 16)));
    let Some((md, mpx)) = mask else {
        super::set_last_error(87); // ERROR_INVALID_PARAMETER
        return 0;
    };
    let color = color.as_ref().map(|(d, px)| (d.w, d.h, d.bpp, &px[..]));
    let Some(mut icon) = Icon::new((m.rd32(p + 4), m.rd32(p + 8)), (md.w, md.h, md.bpp, &mpx), color)
    else {
        super::set_last_error(87);
        return 0;
    };
    // an icon's hot spot is its middle, whatever the structure says
    if is_icon {
        icon.hot = (icon.w / 2, icon.h / 2);
    }
    let h = NEXT.fetch_add(4, Ordering::Relaxed);
    icons().insert(h, icon);
    h
}

/// A copy of an icon (an image list keeps one: the game destroys its icon afterwards).
pub fn copy(h: u32) -> Option<Icon> {
    icons().get(&h).cloned()
}

/// DestroyIcon(icon) and DestroyCursor(cursor).
pub fn destroy_icon(c: &mut Cpu) -> u32 {
    icons().remove(&arg(c, 0)).is_some() as u32
}

/// SetCursor(cursor): the cursor before. 0 takes the cursor off the screen; a cursor that is
/// not one of the game's own is the system's arrow.
pub fn set_cursor(c: &mut Cpu) -> u32 {
    let h = arg(c, 0);
    let before = CURRENT.swap(h, Ordering::Relaxed);
    if h != before {
        show(h);
    }
    before
}

/// Give the window the cursor `h` in the screen's colours of now.
fn show(h: u32) {
    let image = icons().get(&h).map(|i| window::CursorImage {
        rgba: i.rgba(&super::ddraw::screen_palette()),
        w: i.w,
        h: i.h,
        hot: i.hot,
    });
    window::set_cursor(match image {
        Some(i) => window::GameCursor::Image(i),
        None if h == 0 => window::GameCursor::None,
        None => window::GameCursor::Arrow,
    });
}

/// The screen's palette changed: a cursor in its colours is drawn again.
pub fn palette_changed() {
    let h = CURRENT.load(Ordering::Relaxed);
    let indexed = icons()
        .get(&h)
        .is_some_and(|i| matches!(i.colors, Colors::Indexed(_)));
    if indexed {
        show(h);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_colour_cursor_takes_the_palettes_colours_where_its_mask_is_clear() {
        // 3 x 2: the mask's rows are 0b010..., 0b100... (padded to 16 bits), the colours 8 bits
        let mask = [0b0100_0000, 0, 0b1000_0000, 0];
        let px = [1, 2, 3, 0, 4, 5, 6, 0];
        let icon = Icon::new((1, 1), (3, 2, 1, &mask), Some((3, 2, 8, &px))).unwrap();
        assert_eq!((icon.w, icon.h, icon.hot), (3, 2, (1, 1)));
        let mut pal = vec![0u32; 256];
        for (k, p) in pal.iter_mut().enumerate() {
            *p = (k as u32) << 16 | 0x80 << 8 | k as u32 * 2;
        }
        let rgba = icon.rgba(&pal);
        let want: Vec<u8> = [
            [1, 0x80, 2, 255], [0, 0, 0, 0], [3, 0x80, 6, 255],
            [0, 0, 0, 0], [5, 0x80, 10, 255], [6, 0x80, 12, 255],
        ]
        .concat();
        assert_eq!(rgba, want);
    }

    #[test]
    fn a_mono_cursor_is_black_white_or_clear() {
        // 2 x 2 from a mask 2 x 4: AND rows 00, 11; XOR rows 01, 01
        let mask = [0b0000_0000, 0, 0b1100_0000, 0, 0b0100_0000, 0, 0b0100_0000, 0];
        let icon = Icon::new((0, 0), (2, 4, 1, &mask), None).unwrap();
        assert_eq!((icon.w, icon.h), (2, 2));
        let want: Vec<u8> = [
            [0, 0, 0, 255], [255, 255, 255, 255],
            // the screen shows through; where it would be inverted: black
            [0, 0, 0, 0], [0, 0, 0, 255],
        ]
        .concat();
        assert_eq!(icon.rgba(&[]), want);
    }

    #[test]
    fn bitmaps_that_make_no_icon_are_refused() {
        assert!(Icon::new((0, 0), (2, 2, 8, &[0; 8]), None).is_none());
        assert!(Icon::new((0, 0), (0, 0, 1, &[]), None).is_none());
        // a colour bitmap larger than its mask
        assert!(Icon::new((0, 0), (2, 2, 1, &[0; 4]), Some((4, 4, 8, &[0; 16]))).is_none());
        // short pixel data reads as 0, it does not panic
        let icon = Icon::new((0, 0), (2, 2, 1, &[0]), Some((2, 2, 8, &[9]))).unwrap();
        assert_eq!(icon.colors, Colors::Indexed(vec![9, 0, 0, 0]));
    }
}
