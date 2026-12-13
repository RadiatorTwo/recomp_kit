//! PowerVR SGL (sgl.dll of the PCX1/PCX2 boards): the "SGL Direct" part games used, drawn by
//! our PowerVR renderer (`pvr.rs`, OpenGL). A game loads sgl.dll itself and takes its functions
//! with GetProcAddress (`proc_address`); the DLL is always there, beside glide2x.dll: the
//! game's own menu chooses between them.
//!
//! Textures (`sgl_create_texture` from an intermediate map of 8-bit RGBA, or a map in the
//! board's own form: 16-bit texels in twiddled order with its mipmaps, made earlier by
//! `sgl_preprocess_texture` or kept on disk by a game), and triangles and quads of D3D-like
//! vertices (`SGLVERTEX`: screen x y, 1/w, colours, u v) with a context (`SGLCONTEXT`) that
//! says how they are drawn, collected for the frame and rendered at `sgltri_render`. The
//! declarations are those of the SGL sources Imagination published
//! (github.com/powervr-graphics/PowerVR-Series1, `Source/sgl.h`, header 1.33; MIT). Textures
//! are always the board's 16-bit texels (555, or 4444 when translucent), as it drew them; the
//! triangles' shading and translucency are worked out as its driver does (`dshade.c`,
//! `dprocess.h`, `dtex.c`), for the renderer to draw.

use super::pvr::{self, Draw, Look, Texels, Vertex};
use super::{Import, alloc, arg, free, log, mem, thunk};
use recomp::rt::Cpu;
use std::collections::HashMap;
use std::sync::Mutex;

/// The module handle LoadLibraryA gives for sgl.dll.
pub const MODULE: u32 = 0x1100_0000;

// SGLTRIANGLETYPE flags (SGLCONTEXT.u32Flags)
const GOURAUD: u32 = 0x1;
const TEXTURE: u32 = 0x2;
const HIGHLIGHT: u32 = 0x4;
const GLOBALTRANS: u32 = 0x20;
const VERTEXTRANS: u32 = 0x200;
const MIPMAPOFFSET: u32 = 0x400;
const FACESIND3DFORMAT: u32 = 0x800;
const DISABLEZBUFFER: u32 = 0x2000;
const AVERAGECOLOUR: u32 = 0x4000;
const VERTEXFOG: u32 = 0x8000;
const NEWPASSPERTRI: u32 = 0x2_0000;
const OPAQUE: u32 = 0x4_0000;
const BILINEAR: u32 = 0x8_0000;
const SELECTTRANSSORT: u32 = 0x800_0000;

/// SGLTRANSSORT: passes sorted by their nearest point
const MINZ_SORT: u32 = 3;

// sgl_map_types
const MAP_16BIT_MM: u32 = 1;
const MAP_8BIT: u32 = 2;
const MAP_TRANS16: u32 = 3;
const MAP_TRANS16_MM: u32 = 4;

const ERR_BAD_PARAMETER: i32 = -252;
const ERR_BAD_NAME: i32 = -253;

struct Tex {
    /// given to the renderer yet
    loaded: bool,
    translucent: bool,
    /// the texels (empty: a texture without texels yet)
    texels: Texels,
}

struct Sgl {
    textures: HashMap<i32, Tex>,
    /// the frame's corners and passes so far
    vertices: Vec<Vertex>,
    draws: Vec<Draw>,
    /// MINZ_SORT chosen at sgltri_startofframe
    sort: bool,
    /// the device's screen, while there is one
    screen: Option<(u32, u32)>,
}

static SGL: Mutex<Option<Sgl>> = Mutex::new(None);

fn with<R>(f: impl FnOnce(&mut Sgl) -> R) -> R {
    let mut g = SGL.lock().unwrap_or_else(|e| e.into_inner());
    let s = g.get_or_insert_with(|| Sgl {
        textures: HashMap::new(),
        vertices: Vec::new(),
        draws: Vec::new(),
        sort: false,
        screen: None,
    });
    f(s)
}

fn f32_at(a: u32) -> f32 {
    f32::from_bits(mem().rd32(a))
}

// ---- device -------------------------------------------------------------------------------------

/// sgl_get_versions(): { char *library; char *required_header }.
fn get_versions(_: &mut Cpu) -> u32 {
    static P: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    *P.get_or_init(|| {
        let p = alloc(8);
        mem().wr32(p, super::new_cstr("3.2.1"));
        mem().wr32(p + 4, super::new_cstr("1.33"));
        p
    })
}

/// sgl_create_screen_device(device, width, height, colour type, double buffer): the device's
/// name (>= 0).
fn create_screen_device(c: &mut Cpu) -> u32 {
    let (w, h) = (arg(c, 1), arg(c, 2));
    log!("sgl: sgl_create_screen_device {w}x{h}");
    if w == 0 || h == 0 {
        return (-244i32) as u32; // sgl_err_bad_device
    }
    pvr::open(w, h);
    with(|s| {
        s.screen = Some((w, h));
        s.vertices.clear();
        s.draws.clear();
    });
    0
}

fn delete_device(_: &mut Cpu) -> u32 {
    with(|s| {
        s.screen = None;
        s.vertices.clear();
        s.draws.clear();
    });
    pvr::close();
    0
}

/// sgl_use_address_mode(callback, status): the board writes its picture where the callback
/// says. Ours shows it itself (`sgltri_render`).
fn use_address_mode(_: &mut Cpu) -> u32 {
    0
}

/// Texture memory left: as much as a game may want.
fn get_free_texture_mem(_: &mut Cpu) -> u32 {
    32 << 20
}

/// sgl_get_free_texture_mem_info(info): plenty of every kind.
fn get_free_texture_mem_info(c: &mut Cpu) -> u32 {
    let p = arg(c, 0);
    let m = mem();
    for k in 0..12 {
        m.wr16(p + 4 + 2 * k, 1000);
    }
    m.wr32(p + 28, 32 << 20);
    m.wr32(p + 32, 32 << 20);
    0
}

// ---- textures -----------------------------------------------------------------------------------

/// An intermediate map: id ("IMAP", or "PT" type size for a preprocessed one), x_dim, y_dim,
/// pixels.
struct Map {
    id: [u8; 4],
    w: u32,
    h: u32,
    pixels: u32,
}

fn read_map(p: u32) -> Map {
    let m = mem();
    Map {
        id: m.rd32(p).to_le_bytes(),
        w: m.rd32(p + 4),
        h: m.rd32(p + 8),
        pixels: m.rd32(p + 12),
    }
}

/// An IMAP's pixels (r g b a, alpha 0 opaque) as rgba with alpha 255 opaque, `dim` square:
/// its top left corner, black where it is smaller (as the board's driver copied it).
fn imap_rgba(map: &Map, dim: u32) -> Vec<u8> {
    let m = mem();
    let mut out: Vec<u8> = [0, 0, 0, 255].repeat((dim * dim) as usize);
    for y in 0..dim.min(map.h) {
        for x in 0..dim.min(map.w) {
            let p = m.rd32(map.pixels + 4 * (y * map.w + x)).to_le_bytes();
            let at = 4 * (y * dim + x) as usize;
            out[at..at + 4].copy_from_slice(&[p[0], p[1], p[2], 255 - p[3]]);
        }
    }
    out
}

fn map_size(size: u32) -> u32 {
    32 << size.min(3)
}

fn mipmapped(ty: u32) -> bool {
    matches!(ty, MAP_16BIT_MM | MAP_TRANS16_MM)
}

fn translucent_map(ty: u32) -> bool {
    matches!(ty, MAP_TRANS16 | MAP_TRANS16_MM)
}

/// The bytes of a preprocessed map's texels (the driver's TextureSize).
fn processed_bytes(ty: u32, size: u32) -> u32 {
    const LENGTH: [[u32; 4]; 2] = [
        [0x800, 0x2000, 0x8000, 0x2_0000],
        [0xaac, 0x2aac, 0xa_aaac, 0x2_aaac],
    ];
    LENGTH[mipmapped(ty) as usize][size.min(3) as usize]
}

/// Where a level `dim` square starts in a preprocessed map, in texels: mipmaps lie smallest
/// first (the driver's EXTMapOffset).
fn level_offset(ty: u32, dim: u32) -> u32 {
    const OFFSET: [u32; 9] = [1, 2, 6, 0x16, 0x56, 0x156, 0x556, 0x1556, 0x5556];
    if mipmapped(ty) {
        OFFSET[dim.trailing_zeros().min(8) as usize]
    } else {
        0
    }
}

/// A texel's place in a twiddled level: the bits of y and x interleaved (x the odd ones).
fn twiddle(x: u32, y: u32) -> u32 {
    let spread = |v: u32| (0..8).fold(0, |a, k| a | (v >> k & 1) << (2 * k));
    spread(x) << 1 | spread(y)
}

/// rgba (alpha 255 opaque) as the board's 16-bit texel: 555, or 4444 with alpha 0 opaque.
fn texel16(p: &[u8], translucent: bool) -> u16 {
    let (r, g, b, a) = (p[0] as u16, p[1] as u16, p[2] as u16, p[3] as u16);
    if translucent {
        ((255 - a) & 0xf0) << 8 | (r & 0xf0) << 4 | (g & 0xf0) | b >> 4
    } else {
        (r & 0xf8) << 7 | (g & 0xf8) << 2 | b >> 3
    }
}

/// A 16-bit texel as the board's TSP expands it (`texas.c`): r g b (5 bits << 3, or 4 << 4)
/// and the translucency << 4 (0 opaque; 555 texels have none).
fn board_texel(v: u16, translucent: bool) -> [u8; 4] {
    let v = v as u32;
    if translucent {
        [v >> 8 & 15, v >> 4 & 15, v & 15, v >> 12].map(|x| (x << 4) as u8)
    } else {
        let [r, g, b] = [v >> 10 & 31, v >> 5 & 31, v & 31].map(|x| (x << 3) as u8);
        [r, g, b, 0]
    }
}

/// A level half the size: 2x2 boxes averaged.
fn halve(px: &[u8], dim: u32) -> Vec<u8> {
    let h = dim / 2;
    let mut out = Vec::with_capacity((h * h * 4) as usize);
    for y in 0..h {
        for x in 0..h {
            for c in 0..4 {
                let at = |xx: u32, yy: u32| px[(4 * (yy * dim + xx) + c) as usize] as u32;
                let s = at(2 * x, 2 * y)
                    + at(2 * x + 1, 2 * y)
                    + at(2 * x, 2 * y + 1)
                    + at(2 * x + 1, 2 * y + 1);
                out.push(((s + 2) / 4) as u8);
            }
        }
    }
    out
}

/// rgba `dim` square as a preprocessed map's texels: every level twiddled, 16 bits.
fn encode(rgba: &[u8], ty: u32, size: u32) -> Vec<u8> {
    let trans = translucent_map(ty);
    let mut out = vec![0u8; processed_bytes(ty, size) as usize];
    let mut level = rgba.to_vec();
    let mut dim = map_size(size);
    loop {
        let base = level_offset(ty, dim);
        for y in 0..dim {
            for x in 0..dim {
                let v = texel16(&level[4 * (y * dim + x) as usize..], trans);
                let at = 2 * (base + twiddle(x, y)) as usize;
                out[at..at + 2].copy_from_slice(&v.to_le_bytes());
            }
        }
        if !mipmapped(ty) || dim == 1 {
            return out;
        }
        level = halve(&level, dim);
        dim /= 2;
    }
}

/// A preprocessed map's level `dim` as the board draws it (`board_texel`).
fn decode(data: &[u8], ty: u32, dim: u32) -> Vec<u8> {
    let trans = translucent_map(ty);
    let base = level_offset(ty, dim);
    let mut out = Vec::with_capacity((dim * dim * 4) as usize);
    for y in 0..dim {
        for x in 0..dim {
            let at = 2 * (base + twiddle(x, y)) as usize;
            out.extend(board_texel(
                u16::from_le_bytes([data[at], data[at + 1]]),
                trans,
            ));
        }
    }
    out
}

/// sgl_preprocess_texture(type, size, mipmaps, dither, IMAP *src, filtered[], IMAP *out): the
/// texture as the board keeps it (a game may store that, Ultim@te Race keeps copies); its size
/// in bytes.
fn preprocess_texture(c: &mut Cpu) -> u32 {
    let (ty, size, src, out) = (arg(c, 0), arg(c, 1), arg(c, 4), arg(c, 6));
    let map = read_map(src);
    if map.id != *b"IMAP" || map.pixels == 0 || out == 0 || ty > MAP_TRANS16_MM || ty == MAP_8BIT {
        log!("sgl: sgl_preprocess_texture type {ty}: not done");
        return ERR_BAD_PARAMETER as u32;
    }
    let size = size.min(3);
    let dim = map_size(size);
    let rgba = imap_rgba(&map, dim);
    let data = encode(&rgba, ty, size);
    let p = alloc(data.len() as u32);
    let m = mem();
    m.slice(p, data.len()).copy_from_slice(&data);
    m.wr32(out, u32::from_le_bytes([b'P', b'T', ty as u8, size as u8]));
    m.wr32(out + 4, dim);
    m.wr32(out + 8, dim);
    m.wr32(out + 12, p);
    data.len() as u32
}

/// sgl_texture_size(map): the bytes of its texels.
fn texture_size(c: &mut Cpu) -> u32 {
    let map = read_map(arg(c, 0));
    if map.id == *b"IMAP" {
        return map.w * map.h * 4;
    }
    let (ty, size) = (map.id[2] as u32, map.id[3] as u32);
    if map.id[..2] != *b"PT" || ty > MAP_TRANS16_MM || size > 3 {
        return ERR_BAD_PARAMETER as u32;
    }
    processed_bytes(ty, size)
}

/// sgl_free_pixels(map): the texels sgl_preprocess_texture made.
fn free_pixels(c: &mut Cpu) -> u32 {
    let p = arg(c, 0);
    let px = mem().rd32(p + 12);
    if px != 0 {
        free(px);
        mem().wr32(p + 12, 0);
    }
    0
}

/// sgl_create_texture(type, size, mipmaps, dither, map, filtered[]): a texture's name (> 0).
/// The map may be an IMAP, a preprocessed map (its own type and size; a smaller size than it
/// was made with takes that mipmap), or NULL (texels later).
fn create_texture(c: &mut Cpu) -> u32 {
    let (ty, size, map) = (arg(c, 0), arg(c, 1), arg(c, 4));
    // the map in the board's form: given so, or made from the IMAP as the driver does
    let made = if map == 0 {
        None
    } else {
        let mp = read_map(map);
        if mp.id == *b"IMAP" {
            let ty = if ty > MAP_TRANS16_MM || ty == MAP_8BIT {
                0
            } else {
                ty
            };
            let size = size.min(3);
            Some((ty, size, encode(&imap_rgba(&mp, map_size(size)), ty, size)))
        } else {
            let (pty, psize) = (mp.id[2] as u32, mp.id[3] as u32);
            if mp.id[..2] != *b"PT" || pty > MAP_TRANS16_MM || pty == MAP_8BIT || psize > 3 {
                log!("sgl: sgl_create_texture: map {:?} not done", mp.id);
                return ERR_BAD_PARAMETER as u32;
            }
            let data = mem()
                .slice(mp.pixels, processed_bytes(pty, psize) as usize)
                .to_vec();
            Some((pty, psize, data))
        }
    };
    let (ty, dim, levels) = match made {
        None => (ty, map_size(size), Vec::new()),
        Some((ty, size, data)) => {
            let dim = map_size(size);
            // every level the map has
            let n = if mipmapped(ty) {
                dim.trailing_zeros() + 1
            } else {
                1
            };
            (
                ty,
                dim,
                (0..n).map(|k| decode(&data, ty, dim >> k)).collect(),
            )
        }
    };
    let tex = Tex {
        loaded: false,
        translucent: translucent_map(ty),
        texels: Texels { size: dim, levels },
    };
    with(|s| {
        // the lowest free name, as the driver's name table gives
        let name = (1..).find(|n| !s.textures.contains_key(n)).unwrap_or(1);
        s.textures.insert(name, tex);
        name as u32
    })
}

fn delete_texture(c: &mut Cpu) -> u32 {
    let name = arg(c, 0) as i32;
    if with(|s| s.textures.remove(&name)).is_none() {
        return ERR_BAD_NAME as u32;
    }
    pvr::delete_texture(name);
    0
}

// ---- triangles ----------------------------------------------------------------------------------

/// SGLCONTEXT (144 bytes): how the triangles of a call are drawn.
fn read_look(p: u32, textures: &HashMap<i32, Tex>) -> Look {
    let m = mem();
    let flags = m.rd32(p + 24);
    let name = m.rd32(p + 28) as i32;
    let texture =
        (flags & TEXTURE != 0 && name > 0 && textures.contains_key(&name)).then_some(name);
    let tex_translucent = texture
        .and_then(|n| textures.get(&n))
        .is_some_and(|t| t.translucent);
    // the board's fog colour: (sgl_uint32)(f * 255)
    let fog_colour = [4, 8, 12].map(|o| (f32_at(p + o).clamp(0.0, 1.0) * 255.0) as u8);
    let global_trans = flags & GLOBALTRANS != 0 && m.rd32(p + 96) < 0xf0;
    Look {
        texture,
        vertex_fog: flags & VERTEXFOG != 0,
        fog: (m.rd32(p) != 0).then(|| m.rd32(p + 16)),
        fog_colour,
        bilinear: flags & BILINEAR != 0,
        mip_offset: if flags & MIPMAPOFFSET != 0 {
            m.rd32(p + 100) as i32
        } else {
            0
        },
        cull: m.rd32(p + 20) != 0,
        depth_test: flags & DISABLEZBUFFER == 0,
        translucent: flags & OPAQUE == 0
            && (flags & VERTEXTRANS != 0 || global_trans || tex_translucent),
    }
}

/// An SGLVERTEX: x y z 1/w colour specular u v (D3DCOLOR: 0xAARRGGBB).
#[derive(Clone, Copy)]
struct SglVertex {
    x: f32,
    y: f32,
    inv_w: f32,
    colour: u32,
    specular: u32,
    /// u/w v/w
    uw: f32,
    vw: f32,
}

fn sgl_vertex(v: u32, uv_times_invw: bool) -> SglVertex {
    let m = mem();
    let inv_w = f32_at(v + 12);
    let (mut uw, mut vw) = (f32_at(v + 24), f32_at(v + 28));
    // bDoUVTimesInvW: u and v given as they are
    if uv_times_invw {
        uw *= inv_w;
        vw *= inv_w;
    }
    SglVertex {
        x: f32_at(v),
        y: f32_at(v + 4),
        inv_w,
        colour: m.rd32(v + 16),
        specular: m.rd32(v + 20),
        uw,
        vw,
    }
}

fn rgb(c: u32) -> [u32; 3] {
    [c >> 16 & 0xff, c >> 8 & 0xff, c & 0xff]
}

/// Smooth shading as the driver packs it (`dshade.c` PackTSPSmoothGetI): the triangle's hue
/// (5 bits a channel: the corners' sums scaled so the largest is full) and each corner's
/// intensity (its r + g + b, scaled back by as much).
fn smooth_shading(c: [u32; 3]) -> ([u8; 3], [f32; 3]) {
    let v = c.map(rgb);
    let total = |k: usize| v[0][k] + v[1][k] + v[2][k];
    let (rt, gt, bt) = (total(0), total(1), total(2));
    let largest = rt.max(gt).max(bt);
    if largest == 0 {
        return ([0; 3], [0.0; 3]);
    }
    let scale = ((256.0f32 * 255.0) / largest as f32) as u32;
    let hue = [
        ((scale * rt) >> 1 & 0x1f << 10) >> 10,
        ((scale * gt) >> 6 & 0x1f << 5) >> 5,
        (scale * bt) >> 11,
    ]
    .map(|h| h.min(31) as u8);
    let intensity_scale = largest as f32 * (1.0 / 255.0) / (rt + gt + bt) as f32;
    let intensity = v.map(|c| (c[0] + c[1] + c[2]) as f32 * intensity_scale);
    (hue, intensity)
}

/// A triangle's translucency (0 opaque..15) from its context and corners (`dtri.c`,
/// `dprocess.h`): the context's (SGLTT_GLOBALTRANS), or the corners' alpha (SGLTT_VERTEXTRANS:
/// the three averaged when smooth shaded, else the first's), times the context's.
fn translucency(flags: u32, global: u32, alpha: [u32; 3]) -> f32 {
    let with_global = flags & GLOBALTRANS != 0 && global < 0xf0;
    let nibble = if flags & VERTEXTRANS != 0 {
        let by85 = (85 * global) >> 7;
        match (flags & GOURAUD != 0, with_global) {
            (true, false) => ((alpha[0] + alpha[1] + alpha[2]) * 170) >> 13 & 0xf,
            (true, true) => ((alpha[0] + alpha[1] + alpha[2]) * by85) >> 13 & 0xf,
            (false, false) => alpha[0] >> 4,
            (false, true) => (alpha[0] * 3 * by85) >> 13 & 0xf,
        }
    } else if with_global {
        global >> 4
    } else {
        return 0.0;
    };
    (15 - nibble) as f32
}

/// The value at (x, y) of the plane through three corners' values (screen space).
fn plane(p: [(f32, f32, f32); 3], x: f32, y: f32) -> f32 {
    let [(x0, y0, v0), (x1, y1, v1), (x2, y2, v2)] = p;
    let det = (x1 - x0) * (y2 - y0) - (x2 - x0) * (y1 - y0);
    if det.abs() < 1e-12 {
        return v0;
    }
    let a = ((v1 - v0) * (y2 - y0) - (v2 - v0) * (y1 - y0)) / det;
    let b = ((x1 - x0) * (v2 - v0) - (x2 - x0) * (v1 - v0)) / det;
    v0 + a * (x - x0) + b * (y - y0)
}

/// A face's corners (3 or 4) as the renderer's triangles. The driver works a face out from
/// its first three corners: the shading's hue and planes, the translucency; a quad's fourth
/// corner lies on those planes.
fn face(sv: &[SglVertex], flags: u32, global: u32, out: &mut Vec<Vertex>) {
    let first3 = [sv[0], sv[1], sv[2]];
    let smooth = flags & GOURAUD != 0;
    let (shade, intensity) = if smooth {
        let (hue, i) = smooth_shading(first3.map(|v| v.colour));
        ([hue[0], hue[1], hue[2], 1], i)
    } else {
        // flat: the first corner's colour, or the face's average
        let c = if flags & AVERAGECOLOUR != 0 {
            let n = sv.len() as u32;
            let sum = sv.iter().fold([0u32; 3], |a, v| {
                let c = rgb(v.colour);
                [a[0] + c[0], a[1] + c[1], a[2] + c[2]]
            });
            sum.map(|s| s / n)
        } else {
            rgb(sv[0].colour)
        };
        ([c[0] as u8, c[1] as u8, c[2] as u8, 0], [0.0; 3])
    };
    let trans = translucency(flags, global, first3.map(|v| v.colour >> 24));
    // the highlight: the first corner's specular colour, 5 bits
    let highlight = if flags & HIGHLIGHT != 0 {
        let [r, g, b] = rgb(sv[0].specular).map(|c| (c >> 3) as u8);
        [r, g, b, 0]
    } else {
        [0; 4]
    };
    // vertex fog: the fog texture's texel each corner indexes (15 - specular alpha >> 4); flat
    // shaded faces take the first corner's
    let fog_texel = |v: &SglVertex| 15.0 - (v.specular >> 28) as f32;
    let fog: [f32; 3] = if flags & VERTEXFOG == 0 {
        [15.0; 3]
    } else if smooth {
        first3.map(|v| fog_texel(&v))
    } else {
        [fog_texel(&sv[0]); 3]
    };
    let corner = |k: usize| -> Vertex {
        let v = sv[k];
        let (i, f) = if k < 3 {
            (intensity[k], fog[k])
        } else {
            // on the planes of the first three
            let pi = [0, 1, 2].map(|j| (sv[j].x, sv[j].y, intensity[j]));
            let pf = [0, 1, 2].map(|j| (sv[j].x, sv[j].y, fog[j] * sv[j].inv_w));
            (
                plane(pi, v.x, v.y),
                plane(pf, v.x, v.y) / v.inv_w.max(1e-30),
            )
        };
        Vertex {
            x: v.x,
            y: v.y,
            uw: v.uw,
            vw: v.vw,
            inv_w: v.inv_w,
            intensity: i,
            fog: f,
            trans,
            shade,
            highlight,
        }
    };
    let g: Vec<Vertex> = (0..sv.len()).map(corner).collect();
    for k in 1..sv.len() - 1 {
        out.extend([g[0], g[k], g[k + 1]]);
    }
}

/// Whether no two of a few triangles overlap on the screen (touching edges allowed): then
/// each covers its pixels alone. Separating axes: the triangles' edge normals, measured from
/// the edge's first end in doubles (exact for floats: a shared edge's ends both at 0).
fn disjoint(tris: &[Vertex]) -> bool {
    const MOST: usize = 8;
    let n = tris.len() / 3;
    if n > MOST {
        return false;
    }
    let tri = |k: usize| [0, 1, 2].map(|j| (tris[3 * k + j].x as f64, tris[3 * k + j].y as f64));
    let apart = |a: [(f64, f64); 3], b: [(f64, f64); 3]| {
        [a, b].iter().any(|t| {
            (0..3).any(|e| {
                let (p, q) = (t[e], t[(e + 1) % 3]);
                let axis = (q.1 - p.1, p.0 - q.0);
                let span = |u: &[(f64, f64); 3]| {
                    u.iter().fold((f64::MAX, f64::MIN), |(lo, hi), v| {
                        let d = (v.0 - p.0) * axis.0 + (v.1 - p.1) * axis.1;
                        (lo.min(d), hi.max(d))
                    })
                };
                let ((a0, a1), (b0, b1)) = (span(&a), span(&b));
                a1 <= b0 || b1 <= a0
            })
        })
    };
    (0..n).all(|i| (i + 1..n).all(|j| apart(tri(i), tri(j))))
}

/// The faces of a sgltri_triangles / sgltri_quads call (`corners` 3 or 4): one pass of the
/// frame (one for each triangle with SGLTT_NEWPASSPERTRI when translucent).
fn add_faces(c: &Cpu, corners: u32) {
    let (ctx, n, faces, verts) = (arg(c, 0), arg(c, 1) as i32, arg(c, 2), arg(c, 3));
    if n <= 0 || ctx == 0 || faces == 0 || verts == 0 {
        return;
    }
    let m = mem();
    let look = with(|s| read_look(ctx, &s.textures));
    let flags = m.rd32(ctx + 24);
    let global = m.rd32(ctx + 96);
    let uv_times_invw = m.rd32(ctx + 68) != 0;
    // D3D faces: three u16 indices and flags (triangles only)
    let d3d = corners == 3 && flags & FACESIND3DFORMAT != 0;
    let index = |f: u32, k: u32| {
        if d3d {
            m.rd16(faces + 8 * f + 2 * k) as u32
        } else {
            m.rd32(faces + 4 * (corners * f + k))
        }
    };
    let mut tris = Vec::with_capacity(3 * n as usize * (corners as usize - 2));
    for f in 0..n as u32 {
        let sv: Vec<SglVertex> = (0..corners)
            .map(|k| sgl_vertex(verts + 32 * index(f, k), uv_times_invw))
            .collect();
        face(&sv, flags, global, &mut tris);
    }
    let per_tri = look.translucent && flags & NEWPASSPERTRI != 0;
    let simple = look.translucent && !per_tri && disjoint(&tris);
    with(|s| {
        let first = s.vertices.len();
        s.vertices.extend(tris);
        let end = s.vertices.len();
        if per_tri {
            for at in (first..end).step_by(3) {
                s.draws.push(Draw {
                    look,
                    first: at,
                    count: 3,
                    simple: true,
                });
            }
            return;
        }
        match s.draws.last_mut() {
            // opaque calls alike drawn as one
            Some(d) if !look.translucent && d.look == look && d.first + d.count == first => {
                d.count += end - first;
            }
            _ => s.draws.push(Draw {
                look,
                first,
                count: end - first,
                simple,
            }),
        }
    });
}

fn triangles(c: &mut Cpu) -> u32 {
    add_faces(c, 3);
    0
}

fn quads(c: &mut Cpu) -> u32 {
    add_faces(c, 4);
    0
}

/// sgltri_startofframe(context): a new frame (the translucent sort is read here).
fn start_of_frame(c: &mut Cpu) -> u32 {
    let ctx = arg(c, 0);
    let m = mem();
    let sort =
        ctx != 0 && m.rd32(ctx + 24) & SELECTTRANSSORT != 0 && m.rd32(ctx + 124) == MINZ_SORT;
    with(|s| {
        s.vertices.clear();
        s.draws.clear();
        s.sort = sort;
    });
    0
}

/// sgltri_render(context): the frame's triangles drawn and shown.
fn render(c: &mut Cpu) -> u32 {
    let ctx = arg(c, 0);
    let background = if ctx != 0 {
        [40, 44, 48].map(|o| f32_at(ctx + o).clamp(0.0, 1.0))
    } else {
        [0.0; 3]
    };
    let taken = with(|s| {
        let screen = s.screen?;
        // textures new or changed since the last frame to the renderer
        let todo: Vec<i32> = s
            .textures
            .iter()
            .filter(|(_, t)| !t.loaded && !t.texels.levels.is_empty())
            .map(|(&n, _)| n)
            .collect();
        for n in todo {
            if let Some(t) = s.textures.get_mut(&n) {
                pvr::upload_texture(n, &t.texels);
                t.loaded = true;
            }
        }
        let frame = pvr::Frame {
            background,
            vertices: std::mem::take(&mut s.vertices),
            draws: std::mem::take(&mut s.draws),
            sort: s.sort,
        };
        Some((screen, frame))
    });
    if let Some((screen, frame)) = taken {
        pvr::render(screen, &frame);
        // the buffers again for the next frame
        with(|s| {
            let (mut v, mut d) = (frame.vertices, frame.draws);
            v.clear();
            d.clear();
            if s.vertices.is_empty() {
                s.vertices = v;
            }
            if s.draws.is_empty() {
                s.draws = d;
            }
        });
    }
    0
}

// ---- the DLL ------------------------------------------------------------------------------------

const FUNCTIONS: &[Import] = &[
    ("sgl_get_versions", -1, get_versions),
    ("sgl_create_screen_device", -1, create_screen_device),
    ("sgl_delete_device", -1, delete_device),
    ("sgl_use_address_mode", -1, use_address_mode),
    ("sgl_get_free_texture_mem", -1, get_free_texture_mem),
    (
        "sgl_get_free_texture_mem_info",
        -1,
        get_free_texture_mem_info,
    ),
    ("sgl_preprocess_texture", -1, preprocess_texture),
    ("sgl_texture_size", -1, texture_size),
    ("sgl_free_pixels", -1, free_pixels),
    ("sgl_create_texture", -1, create_texture),
    ("sgl_delete_texture", -1, delete_texture),
    ("sgltri_startofframe", -1, start_of_frame),
    ("sgltri_triangles", -1, triangles),
    ("sgltri_quads", -1, quads),
    ("sgltri_render", -1, render),
];

/// GetProcAddress on sgl.dll.
pub fn proc_address(name: &str) -> u32 {
    match FUNCTIONS.iter().find(|e| e.0 == name) {
        Some(&(n, k, f)) => thunk(&format!("sgl!{n}"), k, f),
        None => super::thunk_not_implemented(&format!("sgl!{name}"), -1),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disjoint_triangles() {
        let tris = |c: &[(f32, f32)]| -> Vec<Vertex> {
            c.iter()
                .map(|&(x, y)| Vertex {
                    x,
                    y,
                    ..Default::default()
                })
                .collect()
        };
        // a quad as two triangles (from the game's training track): the shared edge's ends
        // project a rounding apart unless measured from the edge
        let quad = [(0.0, 89.62), (87.03, 200.32), (87.28, 126.85)];
        let other = [(0.0, 89.62), (87.28, 126.85), (0.0, 86.97)];
        assert!(disjoint(&tris(&[quad, other].concat())));
        // overlapping
        let over = [(10.0, 100.0), (80.0, 150.0), (60.0, 110.0)];
        assert!(!disjoint(&tris(&[quad, over].concat())));
        // one triangle, and apart
        assert!(disjoint(&tris(&quad)));
        let far = [(300.0, 10.0), (310.0, 10.0), (300.0, 20.0)];
        assert!(disjoint(&tris(&[quad, other, far].concat())));
    }

    #[test]
    fn twiddled_order() {
        // x on the odd bits, y on the even ones
        assert_eq!(twiddle(1, 0), 2);
        assert_eq!(twiddle(0, 1), 1);
        assert_eq!(twiddle(3, 3), 15);
        assert_eq!(twiddle(4, 0), 32);
    }

    #[test]
    fn texels_round_trip() {
        let px = [0xf8, 0x80, 0x08, 255];
        assert_eq!(
            board_texel(texel16(&px, false), false),
            [0xf8, 0x80, 0x08, 0]
        );
        let tp = [0xf0, 0x80, 0x10, 0x11];
        // alpha 0x11 of 255: translucency 15 - 1
        assert_eq!(
            board_texel(texel16(&tp, true), true),
            [0xf0, 0x80, 0x10, 0xe0]
        );
    }

    #[test]
    fn mipmapped_layout() {
        // 32x32 mipmapped: 1x1 at texel 1 ... 32x32 at 0x156, 0xaac bytes in all
        assert_eq!(level_offset(MAP_16BIT_MM, 32), 0x156);
        assert_eq!(processed_bytes(MAP_16BIT_MM, 0), 2 * (0x156 + 32 * 32));
        let rgba: Vec<u8> = (0..32 * 32)
            .flat_map(|k| [k as u8, (k >> 2) as u8, 7, 255])
            .collect();
        let data = encode(&rgba, MAP_16BIT_MM, 0);
        let back = decode(&data, MAP_16BIT_MM, 32);
        assert_eq!(
            back[4 * 33..4 * 33 + 3],
            board_texel(texel16(&rgba[4 * 33..], false), false)[..3]
        );
    }
}
