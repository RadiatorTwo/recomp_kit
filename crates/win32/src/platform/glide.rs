//! The game's 3dfx Glide 2.x renderer on OpenGL. The game loads glide2x.dll itself and takes
//! its functions with GetProcAddress (`proc_address`): every name gets a thunk, the decorated
//! name (`_grDrawTriangle@12`) gives the stdcall argument size.
//!
//! The game draws its depth-sorted triangles with Glide's colour and alpha combine units, alpha
//! blending and a chroma key (black texels are not drawn), textures 256x256 ARGB1555 in TMU
//! memory, no depth buffer. We draw into a texture as tall as the window or the resolution
//! chosen in Preferences (`display.rs`; high resolution:
//! the Glide screen of `grSstWinOpen` only gives the coordinates; the game opens 1280x1024
//! for its 1280x960 mode and stretches its 4:3 picture to it) and show it at `grBufferSwap`. Vertices are in Glide screen pixels, or in the space
//! the display list walker sets (`set_space`, see `walker.rs`); clip windows are always in
//! screen pixels. Widescreen (`wide.rs`): the texture takes the window's aspect, the 3D
//! picture fills it and the HUD is drawn into 4:3 parts of it (`set_view`). With filtering on, the chroma key leaves the keyed texels
//! out of the bilinear filter, and their share becomes a soft alpha edge.
//!
//! Textures are kept premultiplied by their coverage (the key is black, as the game always
//! sets it): rgb and coverage in `array`, the texture's alpha (covered and keyed share) in
//! `alpha`. Filtered by the GPU that is the keyed bilinear filter above, and it also gives
//! mipmaps and anisotropic filtering without dark fringes (`filtering`: REG_DWORD
//! `TextureFilter`). A page is an atlas of small pictures: a primitive samples inside the
//! rectangle of its texture coordinates, at a level that still has a few texels of it.

use super::gl::{compile, texture};
use super::{arg, log, mem, thunk, thunk_not_implemented};
use glow::HasContext;
use recomp::rt::{Cpu, EDX};
use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, Ordering};

/// The module handle LoadLibraryA gives for glide2x.dll.
pub const MODULE: u32 = 0x1000_0000;

/// TMU memory reported: 4 MB.
const TMU_RAM: u32 = 4 << 20;

#[derive(Clone, Copy, PartialEq, Debug)]
struct State {
    /// rgb source and destination factor
    blend: (u32, u32),
    chroma: bool,
    key: u32,
    linear: bool,
    clamp: (bool, bool),
    clip: [i32; 4],
    /// grDepthBufferMode (0 off, 1 z, 2 w, 3 z / 4 w compared to the bias), grDepthBufferFunction
    /// (GR_CMP_*), grDepthMask (grDepthBiasLevel is a vertex attribute)
    depth_mode: u32,
    depth_func: u32,
    depth_mask: bool,
    /// grFogMode, grFogColorValue (ARGB), grFogTable
    fog: u32,
    fog_color: u32,
    fog_table: [u8; 64],
    /// grColorMask: rgb, alpha
    color_mask: (bool, bool),
    /// drawn at most once on each pixel until the next clear (the stencil keeps where it
    /// was): a texture the game marks (`GlideExt::once`), blended pieces that overlap
    once: bool,
}

/// What grGlideGetState saves: everything drawing depends on.
#[derive(Clone, Copy)]
struct Saved {
    state: State,
    cc: [u32; 5],
    ac: [u32; 5],
    constant: u32,
    depth_bias: i32,
    tex: Option<u32>,
    tex_alpha_zero: bool,
    alpha_test: (u32, u32),
    cull: u32,
    lower_left: bool,
}

/// A locked linear frame buffer: a guest buffer of the Glide screen's pixels (16-bit 565),
/// written by the game and drawn over the picture at grLfbUnlock where it changed.
struct Lfb {
    buf: u32,
    write: bool,
    /// GR_LFBWRITEMODE_565 (0), 555 (1), 1555 (2)
    mode: u32,
    /// rows from the bottom (GR_ORIGIN_LOWER_LEFT)
    lower: bool,
}

/// LFB pixels handed out for writing start as this value: words the game leaves are not drawn.
/// A word the game writes with this value is not drawn either: a game that copies whole
/// pictures into the LFB (photos, video frames) has its pixels of this colour (565: 8, 4, 8)
/// show what was there before. Such a game's copy can avoid it (one step of green more).
pub const LFB_UNTOUCHED: u16 = 0x0821;
/// A grLfbUnlock drawn: the game's pixels as it wrote them (its rows, 16 bits each), how, and
/// the bands drawn of them (place, size, RGBA). A game that writes the same picture every frame
/// (Pandemonium's main menu: its background, 640x480, ~1.6 ms to turn and send each time)
/// has it drawn again as it was.
struct LfbDrawn {
    raw: Vec<u8>,
    mode: u32,
    lower: bool,
    res: (u32, u32),
    bands: Vec<((i32, i32), (u32, u32), Vec<u8>)>,
}

/// Rows apart that grLfbUnlock still draws in one band.
const LFB_BAND_GAP: u32 = 8;

/// The pixels of a locked buffer's row (16 bits each) the game wrote: from the first to past
/// the last, or None. Compared four at a time.
fn touched(row: &[u8]) -> Option<(usize, usize)> {
    let four = u64::from_ne_bytes(
        [LFB_UNTOUCHED.to_le_bytes(); 4]
            .concat()
            .try_into()
            .unwrap(),
    );
    let differs = |c: &[u8]| u64::from_ne_bytes(c.try_into().unwrap()) != four;
    let px = |x: &usize| u16::from_le_bytes([row[2 * x], row[2 * x + 1]]) != LFB_UNTOUCHED;
    let n = row.len() / 2;
    let mut chunks = row.chunks_exact(8);
    let whole = chunks.len();
    let from = chunks.clone().position(differs).unwrap_or(whole);
    let a = (4 * from..n).find(px)?;
    let end = match chunks.remainder().is_empty() {
        true => 4 * chunks.rposition(differs).unwrap() + 4,
        false => n,
    };
    let b = (a..end).rev().find(px).unwrap();
    Some((a, b + 1))
}

/// Bytes per row of a locked buffer (Glide's Voodoo: 1024 pixels of 16 bits).
const LFB_STRIDE: u32 = 2048;

/// Where the following drawing goes in the frame.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum View {
    /// the whole frame
    Full,
    /// the whole frame's width, this many times its height around its middle, cut to the
    /// frame (widescreen: a game whose field of view is widened through its focal length also
    /// draws everything lower; this puts the height back)
    Tall(f32),
    /// a 4:3 part: 0 at the left edge, 0.5 centred, 1 at the right edge
    Hud(f32),
    /// `Hud(at)` `scale` times larger around its corner `corner` (x, y: 0 left / top, 1 right /
    /// bottom)
    Scaled {
        at: f32,
        corner: (f32, f32),
        scale: f32,
    },
    /// split screen: a 4:3 HUD whose left (or right) half is centred in the left (right)
    /// player's half of the frame, and cut to it
    Half(bool),
}

/// A texture in TMU memory: a layer of the texture array.
struct Texture {
    layer: u32,
    w: u32,
    h: u32,
    /// its size in TMU memory
    bytes: u32,
    /// when it was last downloaded (a count)
    stamp: u64,
    /// its layer in the replacements' array, when parts of it are replaced (`hd.rs`)
    hd: Option<u32>,
    /// the texels of its top level as last downloaded, in `format` (empty: not known): rows
    /// downloaded again unchanged are skipped (Nuclear Strike marks a texture page's rows
    /// dirty and downloads them again every frame, ~30 000 single-row uploads a second, ~87%
    /// unchanged)
    raw: Vec<u8>,
    /// the rows of `raw` that are known
    known: Vec<bool>,
    format: u32,
    /// its top level as it goes up (premultiplied rgba, alpha and cover), and the rows not
    /// yet uploaded: a game may download textures a row at a time (Nuclear Strike ~30 000
    /// rows a second, one upload and a flush each); they go up together when the texture is
    /// next drawn with (`commit`)
    staged: Vec<u8>,
    staged_alpha: Vec<u8>,
    pending: Option<(u32, u32)>,
    /// the palette's hash (`Glide::palette_stamp`) its texels were converted with (P_8, AP_88)
    pal_stamp: u64,
    /// drawn at most once on each pixel (`State::once`)
    once: bool,
    /// the average colour of `staged` (`texture_average`), once asked for
    average: Option<[f32; 3]>,
}

/// The textures by TMU address: looked up at every primitive drawn (a tree of 2000 and std's
/// hash each cost several percent of a game thread).
type Textures = HashMap<u32, Texture, std::hash::BuildHasherDefault<AddrHasher>>;

#[derive(Default)]
struct AddrHasher(u64);

impl std::hash::Hasher for AddrHasher {
    fn finish(&self) -> u64 {
        self.0
    }
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.write_u32(b as u32);
        }
    }
    fn write_u32(&mut self, v: u32) {
        // (the table takes its place from the low bits and a tag from the top ones)
        let h = (self.0 ^ v as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        self.0 = h ^ h >> 32;
    }
}

/// Layers of the texture array at first: TMU memory holds 64 textures of 256x256 at 8 bits.
/// Small textures fit many more (Recoil downloads 621 at a mission's start): the array then
/// grows (`grow`), up to `MAX_LAYERS` or the driver's limit.
const LAYERS: u32 = 64;
const MAX_LAYERS: u32 = 2048;
/// Levels of a 256x256 texture: 256 ... 1.
const LEVELS: i32 = 9;
/// Layers of the replacements' array.
const HD_LAYERS: u32 = 32;

/// The replacement textures: pages at `scale` times the size, rgb premultiplied by the
/// coverage and the coverage (as `array`), with mipmaps; framebuffers to copy between layers.
struct Hd {
    array: glow::Texture,
    scale: u32,
    stale: bool,
}

/// Texture filtering when the game filters (or always, `GlideExt::filter_all`): 0 the original
/// (bilinear without mipmaps, or not filtered), 1 trilinear mipmaps, 2...16 also anisotropic.
pub const FILTER_CHOICES: &[u32] = &[0, 1, 2, 4, 8, 16];
static FILTER: AtomicU32 = AtomicU32::new(16);

/// The saved choice (default: anisotropic 16x); `--filter=<n>` overrides it.
pub fn filtering() -> u32 {
    if let Some(n) = recomp::config::env("FILTER")
        .ok_or(())
        .ok()
        .and_then(|v| v.parse().ok())
    {
        return n;
    }
    let v = super::advapi32::value("", "TextureFilter")
        .and_then(|(_, d)| Some(u32::from_le_bytes(d.get(..4)?.try_into().ok()?)));
    v.filter(|v| FILTER_CHOICES.contains(v)).unwrap_or(16)
}

/// Multisample anti-aliasing: samples per pixel (0 off).
pub const MSAA_CHOICES: &[u32] = &[0, 2, 4, 8];
static MSAA: AtomicU32 = AtomicU32::new(4);

/// The saved choice (REG_DWORD `Msaa`, default 4x); `--msaa=<n>` overrides it.
pub fn msaa() -> u32 {
    if let Some(n) = recomp::config::env("MSAA")
        .ok_or(())
        .ok()
        .and_then(|v| v.parse().ok())
    {
        return n;
    }
    let v = super::advapi32::value("", "Msaa")
        .and_then(|(_, d)| Some(u32::from_le_bytes(d.get(..4)?.try_into().ok()?)));
    v.filter(|v| MSAA_CHOICES.contains(v)).unwrap_or(4)
}

/// Preferences' OK: saved, and used from the next frame on.
pub fn set_msaa(n: u32) {
    super::advapi32::set_value("", "Msaa", 4, &n.to_le_bytes());
    MSAA.store(n, Ordering::Relaxed);
}

/// The filtering in use (`filtering` read at start, `set_filtering` since): Direct3D's as well.
pub fn filtering_now() -> u32 {
    FILTER.load(Ordering::Relaxed)
}

/// The samples per pixel in use (`msaa` read at start, `set_msaa` since): Direct3D's as well.
pub fn msaa_now() -> u32 {
    MSAA.load(Ordering::Relaxed)
}

/// At start, after the EXE is loaded.
pub fn init() {
    FILTER.store(filtering(), Ordering::Relaxed);
    MSAA.store(msaa(), Ordering::Relaxed);
}

/// Preferences' OK: saved, and used from the next batch on.
pub fn set_filtering(n: u32) {
    super::advapi32::set_value("", "TextureFilter", 4, &n.to_le_bytes());
    FILTER.store(n, Ordering::Relaxed);
}

struct Glide {
    /// the Glide screen
    res: (u32, u32),
    /// the texture drawn into
    target: (u32, u32),
    /// the vertices' coordinate space
    space: (u32, u32),
    view: View,
    /// a part of the HUD being drawn, placed and scaled by itself (`hud_part`)
    hud: Option<HudDraw>,
    /// the rows (screen pixels from the top, from..to) the triangles that follow are cut to,
    /// besides the clip window (`set_rows`)
    rows: Option<(i32, i32)>,
    /// the texture shown (drawn into through each thread's framebuffer, `Local`)
    color: glow::Texture,
    /// beside `color` (its second attachment, R8): where glowing effects were drawn, for
    /// `bloom`. A primitive blended and not writing depth (fire, explosions, shots, glows)
    /// writes its alpha there, any other writes 0 (blended like the colour: what is drawn in
    /// front covers the mask). Only the game's primitives (`flush`) draw into it.
    glow_mask: glow::Texture,
    /// with MSAA: the mask's multisampled renderbuffer (resolved into `glow_mask` for `bloom`)
    ms_glow: Option<glow::Renderbuffer>,
    /// beside `color` (its third attachment, R8): how far primitives hide what was cleared, for
    /// `fill_holes`. One drawn opaque writes 1, one blended by its alpha the alpha, one adding
    /// light or darkening 0; the largest stays (blended with MAX: a primitive drawn over another
    /// takes no coverage away), a clear sets 0. Without per-buffer blending (GL 4.0 or
    /// ARB_draw_buffers_blend) it is not written and the gaps are not filled.
    cover_mask: glow::Texture,
    ms_cover: Option<glow::Renderbuffer>,
    per_buffer_blend: bool,
    /// with MSAA: the multisampled renderbuffer drawn into, its samples and its number (a
    /// thread's framebuffer for it is found by that, not by the GL name, which may come again);
    /// resolved into `color` at grBufferSwap
    ms: Option<(glow::Renderbuffer, u32, u64, glow::Renderbuffer)>,
    made: u64,
    ms_max: u32,
    prog: glow::Program,
    vbo: glow::Buffer,
    /// what contexts do not share (vertex arrays, framebuffers), per thread drawing
    locals: HashMap<u64, Local>,
    /// the threads that drew and the swap they last drew at (`with`), the swaps so far
    drawers: Vec<(u64, u64)>,
    swaps: u64,
    /// every texture, 256x256 at most, in one array: rgb premultiplied by coverage and the
    /// coverage, with mipmaps (see the module)
    array: glow::Texture,
    /// the textures' alpha: its share in covered texels, and in keyed ones
    alpha: glow::Texture,
    /// the arrays' layers now, and the most they grow to
    layers: u32,
    max_layers: u32,
    /// replacement textures, when there are any
    hd: Option<Hd>,
    /// the anisotropy set on the arrays, and the most the driver takes
    aniso: f32,
    aniso_max: f32,
    textures: Textures,
    downloads: u64,
    /// the texture palette (grTexDownloadTable, 0RGB) and a hash of it (`palette_hash`):
    /// textures of a palette format are converted again when drawn with another palette than
    /// the one they were converted with
    palette: Vec<u32>,
    palette_stamp: u64,
    /// the two NCC tables (grTexDownloadTable types 0 and 1) as the 256 colours of a YIQ
    /// texel (4 bits Y, 2 I, 2 Q), their hashes, and the one grTexNCCTable chose
    ncc: [Vec<u32>; 2],
    ncc_stamp: [u64; 2],
    ncc_sel: usize,
    state: State,
    /// Vertex attributes, so that changing them draws nothing yet: the colour and alpha
    /// combine units (function, factor, local, other, invert), the constant colour (ARGB) and
    /// the TMU address of the texture
    cc: [u32; 5],
    ac: [u32; 5],
    constant: u32,
    /// grDepthBiasLevel: a vertex attribute too (Test Drive 4 sets it before almost every
    /// triangle: as a uniform each ended the batch, a third of the game thread in a race)
    depth_bias: i32,
    tex: Option<u32>,
    /// grTexCombine's alpha function is ZERO: the texture's alpha reads 0 (Recoil)
    tex_alpha_zero: bool,
    /// the alpha test: function (GR_CMP_*, 7 always) and reference value. A vertex attribute
    /// too: games change it between almost all primitives (Nuclear Strike: one draw each, the
    /// driver's draw calls ~10% of its game thread as uniforms)
    alpha_test: (u32, u32),
    /// uniform locations
    uniforms: Uniforms,
    /// vertices waiting to be drawn with `state` (`VERTEX` words each): x y r g b a s t,
    /// constant r g b a (floats), the combine units and texture (see `add`), then the
    /// rectangle of the primitive's texture coordinates s0 t0 s1 t1, ooz oow and the depth
    /// bias (floats)
    batch: Vec<u32>,
    batch_mode: u32,
    /// the batch's parts with a blending of their own: (vertices before its end, its blending).
    /// A change of the blending alone does not end the batch (Ultim@te Race Pro switches
    /// between opaque and translucent ~200 times a picture): the parts are drawn one after the
    /// other with everything else set once and one upload. The last part's blending is
    /// `state.blend`.
    parts: Vec<(usize, (u32, u32))>,
    gamma: f32,
    /// the depth buffer of `color` (its storage follows the target's size)
    depth_rb: glow::Renderbuffer,
    /// grCullMode: 0 none, 1 negative, 2 positive (triangles are culled as they are added)
    cull: u32,
    /// grSstOrigin: lower left (y up) instead of upper left
    lower_left: bool,
    /// grGlideGetState's saves, by the guest address of their GrState
    saved: HashMap<u32, Saved>,
    lfb: Option<Lfb>,
    /// grLfbUnlock's pixels (kept, not made anew each picture)
    lfb_rgba: Vec<u8>,
    /// the last grLfbUnlock's: what the game wrote and the bands drawn of it (`LfbDrawn`)
    lfb_last: Option<LfbDrawn>,
    /// the texture of `blit` holds the last grLfbUnlock's only band
    blit_holds_lfb: bool,
    /// drawing LFB pixels over the picture: a program and a texture
    blit: (glow::Program, glow::Texture),
    /// the glow's passes, once used (`bloom`)
    bloom: Option<super::bloom::Bloom>,
    /// the gaps' filling, once used (`fill_holes`)
    fill: Option<super::fill::Fill>,
    /// a tiled background is being drawn, point sampled (`tiles`); its filter, once used
    tiles: bool,
    smooth: Option<super::smooth::Smooth>,
}

/// Glide's state, global: a game may draw from more than one thread (Nuclear Strike: its game
/// thread, and a thread writing the text before and after a mission). Each thread draws with
/// its own context sharing the window's (`window::with_gl`).
static GLIDE: Mutex<Option<Glide>> = Mutex::new(None);

/// TMU memory: the textures downloaded and the palette. The Voodoo keeps them through
/// grSstWinClose and grSstWinOpen; POD downloads its cars' textures, opens the screen again
/// and draws with them (the cars were white).
struct Tmu {
    textures: Textures,
    downloads: u64,
    palette: Vec<u32>,
    palette_stamp: u64,
}

/// The TMU memory between grSstWinClose and the next grSstWinOpen.
static TMU: Mutex<Option<Tmu>> = Mutex::new(None);

// GL names only (numbers); they are used with a context current on the calling thread
unsafe impl Send for Glide {}

/// A thread's own GL objects: a vertex array, a framebuffer for each texture (true) or
/// renderbuffer (false, by its number) drawn into, two for copies.
struct Local {
    vao: glow::VertexArray,
    /// without attributes, for drawing LFB pixels
    empty: glow::VertexArray,
    fbos: HashMap<(bool, u64), glow::Framebuffer>,
    copy: [glow::Framebuffer; 2],
    /// the picture and its depth at the Glide screen's size, for reading them back
    /// (`read_screen`, `read_depth`)
    read: Option<(glow::Framebuffer, [glow::Renderbuffer; 2], (u32, u32))>,
    /// the depth buffer's reads into pixel buffers, taking turns (`depth_late`)
    depth_reads: [Option<DepthRead>; 2],
    /// the slot read into last
    depth_last: Option<usize>,
}

/// A read of the depth buffer into a pixel buffer: its size and origin (bottom row first), and
/// the fence after it until it was waited for.
struct DepthRead {
    pbo: glow::Buffer,
    key: (u32, u32, bool),
    fence: Option<glow::Fence>,
}

impl Local {
    fn new(gl: &glow::Context, vbo: glow::Buffer) -> Local {
        unsafe {
            let vao = gl.create_vertex_array().expect("GL vertex array");
            gl.bind_vertex_array(Some(vao));
            gl.bind_buffer(glow::ARRAY_BUFFER, Some(vbo));
            vertex_layout(gl);
            let empty = gl.create_vertex_array().expect("GL vertex array");
            let fbo = || gl.create_framebuffer().expect("GL framebuffer");
            Local {
                vao,
                empty,
                fbos: HashMap::new(),
                copy: [fbo(), fbo()],
                read: None,
                depth_reads: [None, None],
                depth_last: None,
            }
        }
    }

    /// Delete it (on its own thread).
    fn delete(self, gl: &glow::Context) {
        unsafe {
            gl.delete_vertex_array(self.vao);
            gl.delete_vertex_array(self.empty);
            for f in self.fbos.into_values().chain(self.copy) {
                gl.delete_framebuffer(f);
            }
            for r in self.depth_reads.into_iter().flatten() {
                gl.delete_buffer(r.pbo);
                if let Some(f) = r.fence {
                    gl.delete_sync(f);
                }
            }
            if let Some((f, rbs, _)) = self.read {
                gl.delete_framebuffer(f);
                for rb in rbs {
                    gl.delete_renderbuffer(rb);
                }
            }
        }
    }
}

/// The batched vertices' layout (see `VERTEX`), for the vertex array bound.
fn vertex_layout(gl: &glow::Context) {
    unsafe {
        for (loc, n, off) in [
            (0, 2, 0),
            (1, 4, 8),
            (2, 3, 24),
            (3, 4, 36),
            (5, 4, 68),
            (6, 3, 84),
        ] {
            gl.enable_vertex_attrib_array(loc);
            gl.vertex_attrib_pointer_f32(loc, n, glow::FLOAT, false, 4 * VERTEX as i32, off);
        }
        gl.enable_vertex_attrib_array(4);
        gl.vertex_attrib_pointer_i32(4, 4, glow::UNSIGNED_INT, 4 * VERTEX as i32, 52);
    }
}

/// A number for the calling thread (asked at every Glide call: thread::current() cost).
fn thread_id() -> u64 {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    thread_local! {
        static ID: u64 = NEXT.fetch_add(1, Ordering::Relaxed);
    }
    ID.with(|i| *i)
}

const VS: &str = r#"
uniform vec2 space;
layout(location = 0) in vec2 pos;
layout(location = 1) in vec4 col;
layout(location = 2) in vec3 tc;
layout(location = 3) in vec4 kc;
layout(location = 4) in uvec4 mode;
layout(location = 5) in vec4 box;
layout(location = 6) in vec3 dz;
out vec4 vcol;
noperspective out vec3 stq;
noperspective out vec2 depth;
flat out float bias;
flat out vec4 konst;
flat out uvec4 vmode;
flat out vec4 st_box;
void main() {
    vcol = col / 255.0;
    konst = kc;
    st_box = box;
    vmode = mode;
    // s/w, t/w and 1/w go linearly over the screen: divided per pixel (perspective-correct)
    stq = tc;
    depth = dz.xy;
    bias = dz.z;
    gl_Position = vec4(pos.x / space.x * 2.0 - 1.0, 1.0 - pos.y / space.y * 2.0, 0.0, 1.0);
}
"#;

const FS: &str = r#"
uniform sampler2DArray tex;     // rgb * coverage, coverage
uniform sampler2DArray tex_a;   // alpha * coverage, alpha * (1 - coverage)
uniform sampler2DArray tex_hd;  // replacements: rgb * coverage, coverage, larger
uniform int mipmaps;            // filtered by the GPU with mipmaps
uniform ivec2 clamp_st;
uniform int chroma;
uniform vec3 key;
uniform int linear_filter;
uniform int edge;      // how the chroma key's soft edge is applied (see `flush`)
uniform int depth_mode;   // 0 off, 1 z-buffer (ooz), 2 w-buffer (1/oow)
uniform int fog_mode;     // grFogMode: 1 iterated alpha, 2 table, | 0x100 mult2, | 0x200 add2
uniform vec3 fog_color;
uniform float fog_table[64];  // grFogTable, 0..1
in vec4 vcol;
noperspective in vec3 stq;
noperspective in vec2 depth;  // ooz, oow
vec2 st;
flat in float bias;    // grDepthBiasLevel
flat in vec4 konst;    // the constant colour
flat in uvec4 vmode;   // combine units and texture, packed by `add`
flat in vec4 st_box;   // the primitive's texture rectangle
uniform float glow;    // 1: a glowing effect's primitive (see `Glide::glow_mask`)
uniform int cover;     // the coverage written: 0 none, 1 the alpha, 2 one (see `cover_mask`)
layout(location = 0) out vec4 color;
layout(location = 1) out vec4 glow_mask;
layout(location = 2) out vec4 cover_mask;

ivec4 cc;              // colour combine: function, factor, local, other
int cc_inv;
ivec4 ac;              // alpha combine
int ac_inv;
int use_tex;
int layer;
int hd_layer;          // the replacement's layer, -1: none
ivec2 tex_size;

ivec4 bytes4(uint w) { return ivec4(w & 255u, (w >> 8) & 255u, (w >> 16) & 255u, w >> 24); }

vec4 texel(ivec2 p) {
    ivec2 s = tex_size;
    p = ivec2(clamp_st.x != 0 ? clamp(p.x, 0, s.x - 1) : ((p.x % s.x) + s.x) % s.x,
              clamp_st.y != 0 ? clamp(p.y, 0, s.y - 1) : ((p.y % s.y) + s.y) % s.y);
    vec4 a = texelFetch(tex_a, ivec3(p, layer), 0);
    return vec4(texelFetch(tex, ivec3(p, layer), 0).rgb, a.r + a.g);
}

// The GPU's trilinear (and anisotropic) filter: inside the primitive's texture rectangle,
// at most at the level where that still spans 4 texels (a page is an atlas). A replacement
// gives the colour and coverage; the texel alpha stays the original's.
vec4 sample_mip(out float cover) {
    vec2 size = vec2(textureSize(tex, 0).xy);
    vec2 dx = dFdx(st), dy = dFdy(st);
    vec2 lo = st_box.xy, hi = st_box.zw;
    // a texture repeated over the primitive (its rectangle leaves the texture): the place in
    // the texture, inside the whole texture
    vec2 ts = vec2(tex_size);
    bvec2 wrap = bvec2(clamp_st.x == 0 && (lo.x < 0.0 || hi.x > ts.x), clamp_st.y == 0 && (lo.y < 0.0 || hi.y > ts.y));
    vec2 q = st;
    if (wrap.x) { lo.x = 0.0; hi.x = ts.x; q.x = mod(st.x, ts.x); }
    if (wrap.y) { lo.y = 0.0; hi.y = ts.y; q.y = mod(st.y, ts.y); }
    // clamped (or a rectangle inside the texture): never past the texture's edge
    lo = clamp(lo, vec2(0.0), ts);
    hi = clamp(hi, lo, ts);
    float lod = log2(max(max(length(dx), length(dy)), 1e-8));
    float top = max(log2(max(min(hi.x - lo.x, hi.y - lo.y), 1.0)) - 2.0, 0.0);
    if (lod > top) {
        float k = exp2(top - lod);
        dx *= k;
        dy *= k;
        lod = top;
    }
    vec2 m = vec2(0.5 * exp2(max(lod, 0.0)));
    vec2 p = clamp(q, lo + min(m, (hi - lo) * 0.5), hi - min(m, (hi - lo) * 0.5));
    vec3 uv = vec3(p / size, float(layer));
    vec4 c = textureGrad(tex, uv, dx / size, dy / size);
    vec4 a = textureGrad(tex_a, uv, dx / size, dy / size);
    float ta = c.a > 0.0 ? a.r / c.a : 0.0;
    if (hd_layer >= 0) c = textureGrad(tex_hd, vec3(uv.xy, float(hd_layer)), dx / size, dy / size);
    if (chroma == 0) {
        cover = 1.0;
        return vec4(c.rgb, a.r + a.g);
    }
    cover = c.a;
    return c.a > 0.0 ? vec4(c.rgb / c.a, ta) : vec4(0.0);
}

bool keyed(vec3 c) { return chroma != 0 && all(lessThan(abs(c - key), vec3(0.5 / 255.0))); }

// the texture colour and how much of it is not keyed out
vec4 sample_tex(out float cover) {
    if (hd_layer >= 0 || linear_filter != 0 && mipmaps != 0) return sample_mip(cover);
    if (linear_filter == 0) {
        vec4 t = texel(ivec2(floor(st)));
        cover = keyed(t.rgb) ? 0.0 : 1.0;
        return t;
    }
    vec2 p = st - 0.5;
    ivec2 i = ivec2(floor(p));
    vec2 f = p - floor(p);
    vec4 sum = vec4(0.0);
    float wsum = 0.0;
    for (int k = 0; k < 4; k++) {
        ivec2 o = ivec2(k & 1, k >> 1);
        vec4 t = texel(i + o);
        float w = (o.x == 1 ? f.x : 1.0 - f.x) * (o.y == 1 ? f.y : 1.0 - f.y);
        if (keyed(t.rgb)) w = 0.0;
        sum += t * w;
        wsum += w;
    }
    cover = wsum;
    return wsum > 0.0 ? sum / wsum : vec4(0.0);
}

vec3 factor3(int f, vec3 local, float local_a, float other_a, float tex_a) {
    if (f == 0) return vec3(0.0);
    if (f == 1) return local;
    if (f == 2) return vec3(other_a);
    if (f == 3) return vec3(local_a);
    if (f == 4) return vec3(tex_a);
    if (f == 8) return vec3(1.0);
    if (f == 9) return 1.0 - local;
    if (f == 10) return vec3(1.0 - other_a);
    if (f == 11) return vec3(1.0 - local_a);
    if (f == 12) return vec3(1.0 - tex_a);
    return vec3(1.0);
}

vec3 combine3(int fn_, vec3 f, vec3 local, float local_a, vec3 other) {
    if (fn_ == 0) return vec3(0.0);
    if (fn_ == 1) return local;
    if (fn_ == 2) return vec3(local_a);
    if (fn_ == 3) return f * other;
    if (fn_ == 4) return f * other + local;
    if (fn_ == 5) return f * other + local_a;
    if (fn_ == 6) return f * (other - local);
    if (fn_ == 7) return f * (other - local) + local;
    if (fn_ == 8) return f * (other - local) + local_a;
    if (fn_ == 9) return -f * local + local;
    if (fn_ == 16) return -f * local + local_a;
    return local;
}

void main() {
    cc = bytes4(vmode.x);
    ac = bytes4(vmode.y);
    cc_inv = int(vmode.z & 1u);
    ac_inv = int((vmode.z >> 1) & 1u);
    use_tex = int((vmode.z >> 2) & 1u);
    bool tex_alpha_zero = ((vmode.z >> 3) & 1u) != 0u;
    layer = int((vmode.z >> 8) & 4095u);
    hd_layer = int(vmode.z >> 20) - 1;
    tex_size = ivec2(vmode.w & 0x3ffu, (vmode.w >> 10) & 0x3ffu);
    st = stq.z != 0.0 ? stq.xy / stq.z : stq.xy;
    // the depth compared: z-buffer ooz / 65535 (larger nearer); w-buffer 1 / (w + 1) (larger
    // nearer, exact far away; the depth functions are turned around for it, see `flush`)
    if (depth_mode == 1) gl_FragDepth = clamp((depth.x + bias) / 65535.0, 0.0, 1.0);
    else if (depth_mode == 2) gl_FragDepth = 1.0 / (1.0 / max(depth.y, 1e-30) + bias + 1.0);
    else gl_FragDepth = 0.5;
    float cover = 1.0;
    vec4 t = use_tex != 0 ? sample_tex(cover) : vec4(1.0);
    if (tex_alpha_zero) t.a = 0.0;
    // alpha first: colour factors may use it
    float a_local = ac.z == 0 ? vcol.a : konst.a;
    float a_other = ac.w == 0 ? vcol.a : ac.w == 1 ? t.a : konst.a;
    float af = factor3(ac.y, vec3(a_local), a_local, a_other, t.a).x;
    float a = clamp(combine3(ac.x, vec3(af), vec3(a_local), a_local, vec3(a_other)).x, 0.0, 1.0);
    if (ac_inv != 0) a = 1.0 - a;
    vec3 c_local = cc.z == 0 ? vcol.rgb : konst.rgb;
    vec3 c_other = cc.w == 0 ? vcol.rgb : cc.w == 1 ? t.rgb : konst.rgb;
    // the chroma key compares the colour unit's "other" input
    if (cc.w != 1 && keyed(c_other)) discard;
    if (cc.w != 1) cover = 1.0;
    vec3 cf = factor3(cc.y, c_local, a_local, a_other, t.a);
    vec3 c = clamp(combine3(cc.x, cf, c_local, a_local, c_other), 0.0, 1.0);
    if (cc_inv != 0) c = 1.0 - c;
    // the alpha test: GR_CMP_* function, reference value
    int ai = int(round(a * 255.0)), ar = int(vmode.w >> 24);
    int f = int((vmode.w >> 20) & 7u);
    bool pass = f == 7 || (f == 1 && ai < ar) || (f == 2 && ai == ar) || (f == 3 && ai <= ar)
        || (f == 4 && ai > ar) || (f == 5 && ai != ar) || (f == 6 && ai >= ar);
    if (!pass) discard;
    if (edge == 0 && cover < 0.5) discard;
    if (edge == 1) a = cover;
    if (edge == 2) a *= cover;
    if (edge == 3) c *= cover;
    if (cover <= 0.0) discard;
    // fog after the combine units: the factor is the iterated alpha or the table's entry for w
    if ((fog_mode & 0xff) == 1 || (fog_mode & 0xff) == 2) {
        float f;
        if ((fog_mode & 0xff) == 1) {
            f = clamp(vcol.a, 0.0, 1.0);
        } else {
            // entry i is for w = 2^(3 + i/4) / (8 - i%4) (guFogTableIndexToW): four entries per
            // octave of w, evenly spaced in 1/w; between two entries the hardware interpolates
            float i = 63.0;
            if (depth.y > 0.0) {
                float w = max(1.0 / depth.y, 1.0);
                float e = floor(log2(w));
                i = clamp(4.0 * e + 8.0 - 8.0 / (w / exp2(e)), 0.0, 63.0);
            }
            int i0 = int(i);
            f = mix(fog_table[i0], fog_table[min(i0 + 1, 63)], i - float(i0));
        }
        if ((fog_mode & 0x100) != 0) c = (1.0 - f) * c;
        else if ((fog_mode & 0x200) != 0) c = f * fog_color;
        else c = mix(c, fog_color, f);
    }
    color = vec4(c, a);
    // blended like the colour (its alpha the factor): an effect's coverage, 0 for the rest
    glow_mask = vec4(glow, 0.0, 0.0, a);
    cover_mask = vec4(cover == 2 ? 1.0 : cover == 1 ? a : 0.0, 0.0, 0.0, 1.0);
}
"#;

/// The blending `blend` (Glide's factors) in GL with what depends on it in the shader (the
/// chroma key's soft edge, the glow and the coverage written), for state `s`.
///
/// # Safety
/// A GL call: the program is in use.
unsafe fn set_blend(
    gl: &glow::Context,
    u: &Uniforms,
    per_buffer_blend: bool,
    s: &State,
    blend: (u32, u32),
) {
    unsafe {
        // blending: Glide factors 0 zero, 1 src alpha, 2 src/dst colour, 3 dst alpha, 4 one,
        // 5 1 - src alpha, 6 1 - src/dst colour, 7 1 - dst alpha
        let factor = |f: u32, dst: bool| match f {
            0 => glow::ZERO,
            1 => glow::SRC_ALPHA,
            2 => {
                if dst {
                    glow::SRC_COLOR
                } else {
                    glow::DST_COLOR
                }
            }
            3 => glow::DST_ALPHA,
            5 => glow::ONE_MINUS_SRC_ALPHA,
            6 => {
                if dst {
                    glow::ONE_MINUS_SRC_COLOR
                } else {
                    glow::ONE_MINUS_DST_COLOR
                }
            }
            7 => glow::ONE_MINUS_DST_ALPHA,
            _ => glow::ONE,
        };
        let (src, dst) = (factor(blend.0, false), factor(blend.1, true));
        let opaque = src == glow::ONE && dst == glow::ZERO;
        let soft = s.chroma && s.linear;
        // the soft chroma key edge: 0 cut at half, 1 alpha = cover (blending turned on for
        // it), 2 alpha *= cover, 3 rgb *= cover (additive). Untextured vertices have a
        // cover of 1, which leaves them as they are.
        let edge = if !soft {
            0
        } else if opaque {
            1
        } else if src == glow::SRC_ALPHA || dst == glow::ONE_MINUS_SRC_ALPHA {
            2
        } else if src == glow::ONE && dst == glow::ONE {
            3
        } else {
            0
        };
        gl.uniform_1_i32(u.edge.as_ref(), edge);
        let glowing = !opaque && !s.depth_mask;
        gl.uniform_1_f32(u.glow.as_ref(), glowing as u8 as f32);
        // how far it hides what is below (`cover_mask`)
        let cover = if opaque && edge != 1 {
            2
        } else if edge == 1
            || (src == glow::SRC_ALPHA || src == glow::ONE) && dst == glow::ONE_MINUS_SRC_ALPHA
        {
            1
        } else {
            0
        };
        gl.uniform_1_i32(u.cover.as_ref(), cover);
        if opaque && edge != 1 {
            gl.disable(glow::BLEND);
        } else {
            gl.enable(glow::BLEND);
            if edge == 1 {
                gl.blend_func(glow::SRC_ALPHA, glow::ONE_MINUS_SRC_ALPHA);
            } else {
                gl.blend_func(src, dst);
            }
            if per_buffer_blend {
                gl.blend_func_draw_buffer(2, glow::ONE, glow::ONE);
                gl.blend_equation_draw_buffer(2, glow::MAX);
            }
        }
    }
}

/// LFB pixels drawn over the picture: a rectangle (GL coordinates x0 y0 x1 y1) of a texture,
/// its transparent texels left out.
const BLIT_VS: &str = r#"
uniform vec4 rect;
out vec2 uv;
void main() {
    vec2 c = vec2(gl_VertexID & 1, gl_VertexID >> 1);
    uv = vec2(c.x, 1.0 - c.y);
    gl_Position = vec4(mix(rect.xy, rect.zw, c), 0.0, 1.0);
}
"#;

const BLIT_FS: &str = r#"
uniform sampler2D img;
in vec2 uv;
out vec4 color;
void main() {
    color = texture(img, uv);
    if (color.a == 0.0) discard;
}
"#;

/// Words per batched vertex: x y, r g b a, sow tow oow, constant r g b a, the mode (4 words),
/// the texture rectangle s0 t0 s1 t1, ooz oow.
const VERTEX: usize = 24;

/// The shaders' uniforms, looked up once.
struct Uniforms {
    space: Option<glow::UniformLocation>,
    tex: Option<glow::UniformLocation>,
    tex_a: Option<glow::UniformLocation>,
    tex_hd: Option<glow::UniformLocation>,
    mipmaps: Option<glow::UniformLocation>,
    clamp_st: Option<glow::UniformLocation>,
    chroma: Option<glow::UniformLocation>,
    key: Option<glow::UniformLocation>,
    linear_filter: Option<glow::UniformLocation>,
    edge: Option<glow::UniformLocation>,
    depth_mode: Option<glow::UniformLocation>,
    fog_mode: Option<glow::UniformLocation>,
    fog_color: Option<glow::UniformLocation>,
    fog_table: Option<glow::UniformLocation>,
    glow: Option<glow::UniformLocation>,
    cover: Option<glow::UniformLocation>,
}

impl Uniforms {
    fn new(gl: &glow::Context, prog: glow::Program) -> Uniforms {
        let u = |n: &str| unsafe { gl.get_uniform_location(prog, n) };
        Uniforms {
            space: u("space"),
            tex: u("tex"),
            tex_a: u("tex_a"),
            tex_hd: u("tex_hd"),
            mipmaps: u("mipmaps"),
            clamp_st: u("clamp_st"),
            chroma: u("chroma"),
            key: u("key"),
            linear_filter: u("linear_filter"),
            edge: u("edge"),
            depth_mode: u("depth_mode"),
            fog_mode: u("fog_mode"),
            fog_color: u("fog_color"),
            fog_table: u("fog_table"),
            glow: u("glow"),
            cover: u("cover"),
        }
    }
}

/// A mask's storage for a target of `size` (cleared: nothing glows, nothing covered).
fn mask_storage(gl: &glow::Context, t: glow::Texture, (w, h): (u32, u32)) {
    unsafe {
        gl.bind_texture(glow::TEXTURE_2D, Some(t));
        gl.tex_image_2d(
            glow::TEXTURE_2D,
            0,
            glow::R8 as i32,
            w as i32,
            h as i32,
            0,
            glow::RED,
            glow::UNSIGNED_BYTE,
            glow::PixelUnpackData::Slice(Some(&vec![0u8; (w * h) as usize])),
        );
        gl.bind_texture(glow::TEXTURE_2D, None);
    }
}

/// The TMU addresses of the textures downloaded (`savestate`'s fingerprint).
pub fn texture_addresses() -> Vec<u32> {
    let mut a: Vec<u32> = with(|g, _| g.textures.keys().copied().collect()).unwrap_or_default();
    a.sort_unstable();
    a
}

/// The aspect drawn for a window of aspect `a` (None: Glide closes): the game's choice.
fn aspect(a: Option<f32>) -> f32 {
    crate::game::game()
        .glide()
        .map_or(4.0 / 3.0, |x| x.aspect(a))
}

fn with<R>(f: impl FnOnce(&mut Glide, &glow::Context) -> R) -> Option<R> {
    // the context first: getting one may wait for the window's thread, which may call Glide
    if !super::window::gl_here() {
        return None;
    }
    let mut g = GLIDE.lock().unwrap_or_else(|e| e.into_inner());
    let g = g.as_mut()?;
    super::window::with_gl(|gl| {
        let r = f(g, gl);
        // while another thread draws too (within the last two pictures), the next call may be
        // its context: it sees this one's work once it is flushed
        let me = thread_id();
        let swaps = g.swaps;
        let mut other = false;
        let mut known = false;
        for d in g.drawers.iter_mut() {
            if d.0 == me {
                d.1 = swaps;
                known = true;
            } else if d.1 + 2 >= swaps {
                other = true;
            }
        }
        if !known {
            g.drawers.push((me, swaps));
        }
        if other {
            unsafe { gl.flush() };
        }
        r
    })
}

fn f32_arg(c: &Cpu, n: u32) -> f32 {
    f32::from_bits(arg(c, n))
}

/// Size of a texture level: LOD 0 is 256, 8 is 1; aspect 0..6 is 8:1 .. 1:8.
/// Pixels of `ch` bytes, w x h, at half the size (a box of 2x2, or 2 where a side is 1).
fn half(px: &[u8], w: usize, h: usize, ch: usize) -> (Vec<u8>, usize, usize) {
    let (hw, hh) = ((w / 2).max(1), (h / 2).max(1));
    let (sx, sy) = (if w > 1 { 2 } else { 1 }, if h > 1 { 2 } else { 1 });
    let mut out = vec![0u8; hw * hh * ch];
    for y in 0..hh {
        for x in 0..hw {
            for c in 0..ch {
                let mut sum = 0u32;
                for dy in 0..sy {
                    for dx in 0..sx {
                        sum += px[((y * sy + dy) * w + x * sx + dx) * ch + c] as u32;
                    }
                }
                let n = (sx * sy) as u32;
                out[(y * hw + x) * ch + c] = ((sum + n / 2) / n) as u8;
            }
        }
    }
    (out, hw, hh)
}

/// A texture array of `n` layers of 256x256 with mipmaps, filtered trilinear, clamped.
unsafe fn layer_array(gl: &glow::Context, format: u32, n: u32) -> glow::Texture {
    unsafe {
        let t = gl.create_texture().expect("GL texture");
        gl.bind_texture(glow::TEXTURE_2D_ARRAY, Some(t));
        gl.tex_parameter_i32(
            glow::TEXTURE_2D_ARRAY,
            glow::TEXTURE_MIN_FILTER,
            glow::LINEAR_MIPMAP_LINEAR as i32,
        );
        gl.tex_parameter_i32(
            glow::TEXTURE_2D_ARRAY,
            glow::TEXTURE_MAG_FILTER,
            glow::LINEAR as i32,
        );
        for p in [glow::TEXTURE_WRAP_S, glow::TEXTURE_WRAP_T] {
            gl.tex_parameter_i32(glow::TEXTURE_2D_ARRAY, p, glow::CLAMP_TO_EDGE as i32);
        }
        gl.tex_storage_3d(glow::TEXTURE_2D_ARRAY, LEVELS, format, 256, 256, n as i32);
        t
    }
}

fn lod_size(lod: u32, aspect: u32) -> (u32, u32) {
    let l = 256 >> lod.min(8);
    match aspect {
        0..=3 => (l, (l >> (3 - aspect)).max(1)),
        _ => ((l >> (aspect - 3)).max(1), l),
    }
}

/// Texels of a format as RGBA bytes (alpha 255 where the format has none); P_8 and AP_88
/// through `palette` (0RGB), YIQ_422 and AYIQ_8422 through an NCC table's 256 colours.
fn convert(format: u32, src: &[u8], n: usize, palette: &[u32]) -> Vec<u8> {
    let rd8 = |k: u32| src[k as usize];
    let rd16 = |k: u32| u16::from_le_bytes([src[k as usize], src[k as usize + 1]]);
    let pal = |i: u8| {
        let c = palette[i as usize];
        [(c >> 16) as u8, (c >> 8) as u8, c as u8]
    };
    let e5 = |v: u32| ((v << 3) | (v >> 2)) as u8;
    let e6 = |v: u32| ((v << 2) | (v >> 4)) as u8;
    let e4 = |v: u32| (v * 17) as u8;
    let mut out = Vec::with_capacity(n * 4);
    for k in 0..n as u32 {
        let px: [u8; 4] = match format {
            0xb => {
                let v = rd16(2 * k) as u32;
                [
                    e5(v >> 10 & 31),
                    e5(v >> 5 & 31),
                    e5(v & 31),
                    if v & 0x8000 != 0 { 255 } else { 0 },
                ]
            }
            0xa => {
                let v = rd16(2 * k) as u32;
                [e5(v >> 11), e6(v >> 5 & 63), e5(v & 31), 255]
            }
            0xc => {
                let v = rd16(2 * k) as u32;
                [e4(v >> 8 & 15), e4(v >> 4 & 15), e4(v & 15), e4(v >> 12)]
            }
            // ARGB_8888 (Glide 3's 0x12; SGL textures, `sgl.rs`)
            0x12 => {
                let at = 4 * k as usize;
                [src[at + 2], src[at + 1], src[at], src[at + 3]]
            }
            0xd => {
                let v = rd16(2 * k);
                let i = v as u8;
                [i, i, i, (v >> 8) as u8]
            }
            0 => {
                let v = rd8(k) as u32;
                [
                    (v >> 5) as u8 * 36,
                    (v >> 2 & 7) as u8 * 36,
                    (v & 3) as u8 * 85,
                    255,
                ]
            }
            2 => [255, 255, 255, rd8(k)],
            3 => {
                let i = rd8(k);
                [i, i, i, 255]
            }
            // P_8, and YIQ_422 through the NCC table's colours
            1 | 5 => {
                let [r, g, b] = pal(rd8(k));
                [r, g, b, 255]
            }
            // AP_88, AYIQ_8422
            9 | 0xe => {
                let v = rd16(2 * k);
                let [r, g, b] = pal(v as u8);
                [r, g, b, (v >> 8) as u8]
            }
            _ => [255, 0, 255, 255],
        };
        out.extend(px);
    }
    out
}

/// Converted texels (rgba) of rows r0..=r1 into a texture's staged top level, to go up at its
/// next draw: premultiplied by coverage (a black texel is keyed out), the alpha apart.
fn stage(t: &mut Texture, r0: u32, r1: u32, px: &[u8]) {
    let at = (r0 * t.w) as usize;
    let (rgb, alpha) = (&mut t.staged[at * 4..], &mut t.staged_alpha[at * 2..]);
    for (k, p) in px.chunks_exact(4).enumerate() {
        let covered = p[..3] != [0, 0, 0];
        rgb[4 * k..4 * k + 4].copy_from_slice(&if covered {
            [p[0], p[1], p[2], 255]
        } else {
            [0; 4]
        });
        alpha[2 * k..2 * k + 2].copy_from_slice(&if covered { [p[3], 0] } else { [0, p[3]] });
    }
    t.pending = Some(t.pending.map_or((r0, r1), |(a, b)| (a.min(r0), b.max(r1))));
    t.average = None;
}

/// Whether a texture format reads the palette.
fn paletted(format: u32) -> bool {
    matches!(format, 1 | 5 | 9 | 0xe)
}

/// Whether a texture format reads an NCC table (YIQ_422, AYIQ_8422).
fn ncc(format: u32) -> bool {
    matches!(format, 1 | 9)
}

/// A depth buffer's value (0..1) as Glide's z-buffer keeps it (ooz / 65535, larger nearer); a
/// w-buffer's turned round as `buffer_clear` does (an approximation: Glide keeps w as a 4.12
/// float). The cast saturates (below 0: 0, above 1: 0xffff).
fn ooz(v: f32, w_buffer: bool) -> u16 {
    let v = if w_buffer { 1.0 - v } else { v };
    (v * 65535.0 + 0.5) as u16
}

/// 0xRRGGBB as a 565 pixel.
fn to_565(c: u32) -> u16 {
    ((c >> 8 & 0xf800) | (c >> 5 & 0x07e0) | (c >> 3 & 0x1f)) as u16
}

/// A 16-bit LFB pixel (GR_LFBWRITEMODE_565 0, 555 1, 1555 2) as opaque RGBA.
fn pixel16(v: u16, mode: u32) -> [u8; 4] {
    let v = v as u32;
    let e5 = |x: u32| ((x << 3) | (x >> 2)) as u8;
    let e6 = |x: u32| ((x << 2) | (x >> 4)) as u8;
    match mode {
        1 | 2 => [e5(v >> 10 & 31), e5(v >> 5 & 31), e5(v & 31), 255],
        _ => [e5(v >> 11), e6(v >> 5 & 63), e5(v & 31), 255],
    }
}

fn bytes_per_texel(format: u32) -> u32 {
    match format {
        0x12 => 4,
        8.. => 2,
        _ => 1,
    }
}

impl Hd {
    /// The array for replacements, when there are any.
    fn open(gl: &glow::Context) -> Option<Hd> {
        let scale = super::hd::scale();
        if scale == 0 {
            return None;
        }
        let size = 256 * scale as i32;
        unsafe {
            let array = gl.create_texture().expect("GL texture");
            gl.bind_texture(glow::TEXTURE_2D_ARRAY, Some(array));
            gl.tex_parameter_i32(
                glow::TEXTURE_2D_ARRAY,
                glow::TEXTURE_MIN_FILTER,
                glow::LINEAR_MIPMAP_LINEAR as i32,
            );
            gl.tex_parameter_i32(
                glow::TEXTURE_2D_ARRAY,
                glow::TEXTURE_MAG_FILTER,
                glow::LINEAR as i32,
            );
            for p in [glow::TEXTURE_WRAP_S, glow::TEXTURE_WRAP_T] {
                gl.tex_parameter_i32(glow::TEXTURE_2D_ARRAY, p, glow::CLAMP_TO_EDGE as i32);
            }
            gl.tex_storage_3d(
                glow::TEXTURE_2D_ARRAY,
                LEVELS + scale.trailing_zeros() as i32,
                glow::RGBA8,
                size,
                size,
                HD_LAYERS as i32,
            );
            Some(Hd {
                array,
                scale,
                stale: false,
            })
        }
    }

    /// Rows `r0..=r1` of the original texture (`w` wide, in `layer` of `array`) scaled up into
    /// the replacement's `hd_layer`.
    fn scale_up(
        &mut self,
        gl: &glow::Context,
        [read, draw]: [glow::Framebuffer; 2],
        array: glow::Texture,
        layer: u32,
        hd_layer: u32,
        w: u32,
        (r0, r1): (u32, u32),
    ) {
        let k = self.scale as i32;
        let (w, r0, r1) = (w as i32, r0 as i32, r1 as i32 + 1);
        unsafe {
            gl.bind_framebuffer(glow::READ_FRAMEBUFFER, Some(read));
            gl.framebuffer_texture_layer(
                glow::READ_FRAMEBUFFER,
                glow::COLOR_ATTACHMENT0,
                Some(array),
                0,
                layer as i32,
            );
            gl.bind_framebuffer(glow::DRAW_FRAMEBUFFER, Some(draw));
            gl.framebuffer_texture_layer(
                glow::DRAW_FRAMEBUFFER,
                glow::COLOR_ATTACHMENT0,
                Some(self.array),
                0,
                hd_layer as i32,
            );
            gl.blit_framebuffer(
                0,
                r0,
                w,
                r1,
                0,
                r0 * k,
                w * k,
                r1 * k,
                glow::COLOR_BUFFER_BIT,
                glow::LINEAR,
            );
            gl.bind_framebuffer(glow::FRAMEBUFFER, None);
        }
        self.stale = true;
    }

    /// A replacement (straight alpha) into rows from `r0` (of the original) of `hd_layer`.
    fn put(&mut self, gl: &glow::Context, hd_layer: u32, r0: u32, img: &super::hd::Image) {
        let px: Vec<u8> = img
            .rgba
            .chunks(4)
            .flat_map(|p| {
                let a = p[3] as u32;
                let m = |c: u8| ((c as u32 * a + 127) / 255) as u8;
                [m(p[0]), m(p[1]), m(p[2]), p[3]]
            })
            .collect();
        unsafe {
            gl.bind_texture(glow::TEXTURE_2D_ARRAY, Some(self.array));
            let y = (r0 * self.scale) as i32;
            gl.tex_sub_image_3d(
                glow::TEXTURE_2D_ARRAY,
                0,
                0,
                y,
                hd_layer as i32,
                img.w as i32,
                img.h as i32,
                1,
                glow::RGBA,
                glow::UNSIGNED_BYTE,
                glow::PixelUnpackData::Slice(Some(&px)),
            );
        }
        self.stale = true;
    }
}

impl Glide {
    fn open(gl: &glow::Context, w: u32, h: u32) -> Glide {
        let target = (w, w * 3 / 4);
        unsafe {
            let color = texture(gl, true);
            gl.tex_image_2d(
                glow::TEXTURE_2D,
                0,
                glow::RGBA8 as i32,
                target.0 as i32,
                target.1 as i32,
                0,
                glow::RGBA,
                glow::UNSIGNED_BYTE,
                glow::PixelUnpackData::Slice(None),
            );
            let glow_mask = texture(gl, true);
            mask_storage(gl, glow_mask, target);
            let cover_mask = texture(gl, false);
            mask_storage(gl, cover_mask, target);
            let per_buffer_blend = gl.version().major >= 4
                || gl
                    .supported_extensions()
                    .contains("GL_ARB_draw_buffers_blend");
            let prog = compile(gl, VS, FS);
            let vbo = gl.create_buffer().expect("GL buffer");
            let aniso_max = if gl
                .supported_extensions()
                .iter()
                .any(|e| e.ends_with("texture_filter_anisotropic"))
            {
                gl.get_parameter_f32(glow::MAX_TEXTURE_MAX_ANISOTROPY_EXT)
            } else {
                1.0
            };
            let array = layer_array(gl, glow::RGBA8, LAYERS);
            let alpha = layer_array(gl, glow::RG8, LAYERS);
            let max_layers = (gl
                .get_parameter_i32(glow::MAX_ARRAY_TEXTURE_LAYERS)
                .max(LAYERS as i32) as u32)
                .min(MAX_LAYERS);
            let depth_rb = gl.create_renderbuffer().expect("GL renderbuffer");
            gl.bind_renderbuffer(glow::RENDERBUFFER, Some(depth_rb));
            gl.renderbuffer_storage(
                glow::RENDERBUFFER,
                glow::DEPTH32F_STENCIL8,
                target.0 as i32,
                target.1 as i32,
            );
            let blit = (compile(gl, BLIT_VS, BLIT_FS), texture(gl, false));
            Glide {
                res: (w, h),
                target,
                space: (w, h),
                view: View::Full,
                hud: None,
                rows: None,
                color,
                glow_mask,
                ms_glow: None,
                cover_mask,
                ms_cover: None,
                per_buffer_blend,
                ms: None,
                made: 0,
                ms_max: gl.get_parameter_i32(glow::MAX_SAMPLES).max(0) as u32,
                prog,
                vbo,
                locals: HashMap::new(),
                drawers: Vec::new(),
                swaps: 0,
                array,
                alpha,
                layers: LAYERS,
                max_layers,
                hd: Hd::open(gl),
                aniso: 0.0,
                aniso_max,
                textures: Textures::default(),
                downloads: 0,
                palette: vec![0; 256],
                palette_stamp: palette_hash(&[0; 256]),
                ncc: [vec![0; 256], vec![0; 256]],
                ncc_stamp: [palette_hash(&[0; 256]); 2],
                ncc_sel: 0,
                cc: [1, 0, 0, 0, 0],
                ac: [1, 0, 0, 0, 0],
                constant: 0xffff_ffff,
                depth_bias: 0,
                tex: None,
                tex_alpha_zero: false,
                alpha_test: (7, 0),
                uniforms: Uniforms::new(gl, prog),
                state: State {
                    blend: (4, 0),
                    chroma: false,
                    key: 0,
                    linear: false,
                    clamp: (true, true),
                    clip: [0, 0, w as i32, h as i32],
                    depth_mode: 0,
                    depth_func: 1,
                    depth_mask: true,
                    fog: 0,
                    fog_color: 0,
                    fog_table: [0; 64],
                    color_mask: (true, true),
                    once: false,
                },
                batch: Vec::new(),
                batch_mode: glow::TRIANGLES,
                parts: Vec::new(),
                gamma: 1.0,
                depth_rb,
                cull: 0,
                lower_left: false,
                saved: HashMap::new(),
                lfb: None,
                lfb_rgba: Vec::new(),
                lfb_last: None,
                blit_holds_lfb: false,
                blit,
                bloom: None,
                fill: None,
                tiles: false,
                smooth: None,
            }
        }
    }

    /// This thread's own GL objects.
    fn local(&mut self, gl: &glow::Context) -> &mut Local {
        let vbo = self.vbo;
        self.locals
            .entry(thread_id())
            .or_insert_with(|| Local::new(gl, vbo))
    }

    /// This thread's framebuffer drawing into `color`.
    fn color_fbo(&mut self, gl: &glow::Context) -> glow::Framebuffer {
        let (color, depth, mask, cover) =
            (self.color, self.depth_rb, self.glow_mask, self.cover_mask);
        *self
            .local(gl)
            .fbos
            .entry((true, color.0.get() as u64))
            .or_insert_with(|| unsafe {
                let f = gl.create_framebuffer().expect("GL framebuffer");
                gl.bind_framebuffer(glow::FRAMEBUFFER, Some(f));
                gl.framebuffer_texture_2d(
                    glow::FRAMEBUFFER,
                    glow::COLOR_ATTACHMENT0,
                    glow::TEXTURE_2D,
                    Some(color),
                    0,
                );
                gl.framebuffer_texture_2d(
                    glow::FRAMEBUFFER,
                    glow::COLOR_ATTACHMENT1,
                    glow::TEXTURE_2D,
                    Some(mask),
                    0,
                );
                gl.framebuffer_texture_2d(
                    glow::FRAMEBUFFER,
                    glow::COLOR_ATTACHMENT2,
                    glow::TEXTURE_2D,
                    Some(cover),
                    0,
                );
                gl.framebuffer_renderbuffer(
                    glow::FRAMEBUFFER,
                    glow::DEPTH_STENCIL_ATTACHMENT,
                    glow::RENDERBUFFER,
                    Some(depth),
                );
                f
            })
    }

    /// This thread's framebuffer at the Glide screen's size, for reading the picture back.
    fn read_fbo(&mut self, gl: &glow::Context) -> glow::Framebuffer {
        let size = self.res;
        let l = self.local(gl);
        if let Some((f, _, s)) = l.read {
            if s == size {
                return f;
            }
        }
        unsafe {
            if let Some((f, rbs, _)) = l.read.take() {
                gl.delete_framebuffer(f);
                for rb in rbs {
                    gl.delete_renderbuffer(rb);
                }
            }
            let f = gl.create_framebuffer().expect("GL framebuffer");
            gl.bind_framebuffer(glow::FRAMEBUFFER, Some(f));
            let rbs = [
                (glow::RGBA8, glow::COLOR_ATTACHMENT0),
                (glow::DEPTH32F_STENCIL8, glow::DEPTH_STENCIL_ATTACHMENT),
            ]
            .map(|(format, attachment)| {
                let rb = gl.create_renderbuffer().expect("GL renderbuffer");
                gl.bind_renderbuffer(glow::RENDERBUFFER, Some(rb));
                gl.renderbuffer_storage(glow::RENDERBUFFER, format, size.0 as i32, size.1 as i32);
                gl.framebuffer_renderbuffer(
                    glow::FRAMEBUFFER,
                    attachment,
                    glow::RENDERBUFFER,
                    Some(rb),
                );
                rb
            });
            gl.bind_renderbuffer(glow::RENDERBUFFER, None);
            gl.bind_framebuffer(glow::FRAMEBUFFER, None);
            l.read = Some((f, rbs, size));
            f
        }
    }

    /// This thread's framebuffer drawing into the multisampled renderbuffer, if there is one.
    fn ms_fbo(&mut self, gl: &glow::Context) -> Option<glow::Framebuffer> {
        let (rb, _, n, depth) = self.ms?;
        let (mask, cover) = (self.ms_glow?, self.ms_cover?);
        Some(
            *self
                .local(gl)
                .fbos
                .entry((false, n))
                .or_insert_with(|| unsafe {
                    let f = gl.create_framebuffer().expect("GL framebuffer");
                    gl.bind_framebuffer(glow::FRAMEBUFFER, Some(f));
                    gl.framebuffer_renderbuffer(
                        glow::FRAMEBUFFER,
                        glow::COLOR_ATTACHMENT0,
                        glow::RENDERBUFFER,
                        Some(rb),
                    );
                    gl.framebuffer_renderbuffer(
                        glow::FRAMEBUFFER,
                        glow::COLOR_ATTACHMENT1,
                        glow::RENDERBUFFER,
                        Some(mask),
                    );
                    gl.framebuffer_renderbuffer(
                        glow::FRAMEBUFFER,
                        glow::COLOR_ATTACHMENT2,
                        glow::RENDERBUFFER,
                        Some(cover),
                    );
                    gl.framebuffer_renderbuffer(
                        glow::FRAMEBUFFER,
                        glow::DEPTH_STENCIL_ATTACHMENT,
                        glow::RENDERBUFFER,
                        Some(depth),
                    );
                    f
                }),
        )
    }

    /// A HUD triangle's place (`hud_part`), `scale` times larger around a point. Its box
    /// decides (both triangles of a quad have the same one):
    /// - `Corners`: a triangle wholly in the screen's left or right third belongs to that
    ///   side's corner (top or bottom by its half), at the frame's edge with `edges`, else at
    ///   the 4:3 middle's; the others are centred across, around the screen's top, middle or
    ///   bottom by the third their middle is in.
    /// - `Middle`: the part's first triangle places all of it, as the middle ones above.
    fn place_hud(&mut self, gl: &glow::Context, verts: &[u32]) {
        let Some(hud) = self.hud else { return };
        if hud.placed {
            return;
        }
        let m = mem();
        let (w, h) = (self.space.0 as f32, self.space.1 as f32);
        let ([lo, hi], [top, bottom]) = verts.iter().fold(
            ([f32::MAX, f32::MIN], [f32::MAX, f32::MIN]),
            |([lo, hi], [top, bottom]), &v| {
                let (x, y) = (f32::from_bits(m.rd32(v)), f32::from_bits(m.rd32(v + 4)));
                ([lo.min(x), hi.max(x)], [top.min(y), bottom.max(y)])
            },
        );
        let y = (top + bottom) / 2.0;
        let scale = hud.scale;
        let middle = View::Scaled {
            at: 0.5,
            corner: (0.5, (y / h * 3.0).floor().clamp(0.0, 2.0) / 2.0),
            scale,
        };
        let view = match hud.part {
            HudPart::Corners { edges } => {
                let cx = if hi < w / 3.0 {
                    0.0
                } else if lo > w * 2.0 / 3.0 {
                    1.0
                } else {
                    0.5
                };
                if cx == 0.5 {
                    middle
                } else {
                    View::Scaled {
                        at: if edges { cx } else { 0.5 },
                        corner: (cx, if y < h / 2.0 { 0.0 } else { 1.0 }),
                        scale,
                    }
                }
            }
            HudPart::Middle => {
                self.hud = Some(HudDraw {
                    placed: true,
                    ..hud
                });
                middle
            }
        };
        if self.view != view {
            self.flush(gl);
            self.view = view;
        }
    }

    /// The view's rectangle in the target (x, y from the top, w, h) and the columns it is cut to.
    fn view_rect(&self) -> ([f32; 4], (f32, f32)) {
        let (tw, th) = (self.target.0 as f32, self.target.1 as f32);
        let w43 = (th * 4.0 / 3.0).min(tw);
        match self.view {
            View::Full => ([0.0, 0.0, tw, th], (0.0, tw)),
            View::Tall(s) => ([0.0, th * (1.0 - s) / 2.0, tw, th * s], (0.0, tw)),
            View::Hud(at) => ([(tw - w43) * at, 0.0, w43, th], (0.0, tw)),
            View::Scaled {
                at,
                corner: (cx, cy),
                scale,
            } => (
                [
                    (tw - w43) * at + cx * w43 * (1.0 - scale),
                    cy * th * (1.0 - scale),
                    w43 * scale,
                    th * scale,
                ],
                (0.0, tw),
            ),
            View::Half(false) => ([tw / 4.0 - w43 / 4.0, 0.0, w43, th], (0.0, tw / 2.0)),
            View::Half(true) => ([tw * 0.75 - w43 * 0.75, 0.0, w43, th], (tw / 2.0, tw)),
        }
    }

    /// A clip rectangle (x0 y0 x1 y1 in screen pixels) in the target's pixels (from the top).
    fn clip_box(&self, c: [i32; 4]) -> [i32; 4] {
        let ([vx, vy, vw, vh], (cut0, cut1)) = self.view_rect();
        let th = self.target.1 as f32;
        let (sx, sy) = (vw / self.res.0 as f32, vh / self.res.1 as f32);
        [
            (vx + c[0] as f32 * sx).max(cut0).round() as i32,
            (vy + c[1] as f32 * sy).max(0.0).round() as i32,
            (vx + c[2] as f32 * sx).min(cut1).round() as i32,
            (vy + c[3] as f32 * sy).min(th).round() as i32,
        ]
    }

    /// GL's viewport for the view, and a clip rectangle (x0 y0 x1 y1 in screen pixels) as
    /// its scissor box.
    fn scissor(&self, gl: &glow::Context, c: [i32; 4]) {
        let ([vx, vy, vw, vh], _) = self.view_rect();
        let th = self.target.1 as f32;
        let [x0, y0, x1, y1] = self.clip_box(c);
        unsafe {
            gl.viewport(
                vx.round() as i32,
                (th - vy - vh).round() as i32,
                vw.round() as i32,
                vh.round() as i32,
            );
            gl.enable(glow::SCISSOR_TEST);
            gl.scissor(x0, th as i32 - y1, (x1 - x0).max(0), (y1 - y0).max(0));
        }
    }

    /// Size the target (between frames): as tall as the render size `h` (the window's or the
    /// chosen resolution: high resolution), as wide as the aspect `a` makes it.
    fn resize(&mut self, gl: &glow::Context, a: f32, h: u32) {
        let h = h.clamp(240, 4320);
        let w = (h as f32 * a).round() as u32;
        if (w, h) == self.target {
            // the samples may have changed in Preferences
            self.multisample(gl, false);
            return;
        }
        self.target = (w, h);
        unsafe {
            gl.bind_texture(glow::TEXTURE_2D, Some(self.color));
            gl.tex_image_2d(
                glow::TEXTURE_2D,
                0,
                glow::RGBA8 as i32,
                w as i32,
                h as i32,
                0,
                glow::RGBA,
                glow::UNSIGNED_BYTE,
                glow::PixelUnpackData::Slice(None),
            );
            mask_storage(gl, self.glow_mask, (w, h));
            mask_storage(gl, self.cover_mask, (w, h));
            gl.bind_renderbuffer(glow::RENDERBUFFER, Some(self.depth_rb));
            gl.renderbuffer_storage(
                glow::RENDERBUFFER,
                glow::DEPTH32F_STENCIL8,
                w as i32,
                h as i32,
            );
            let fbo = self.color_fbo(gl);
            gl.bind_framebuffer(glow::FRAMEBUFFER, Some(fbo));
            gl.disable(glow::SCISSOR_TEST);
            gl.clear_color(0.0, 0.0, 0.0, 1.0);
            gl.depth_mask(true);
            gl.clear_depth_f32(0.0);
            gl.clear(glow::COLOR_BUFFER_BIT | glow::DEPTH_BUFFER_BIT);
        }
        self.multisample(gl, true);
        TARGETS_MADE.fetch_add(1, Ordering::Relaxed);
    }

    /// The multisampled framebuffer for the chosen samples and the target's size (`resized`:
    /// the target changed).
    fn multisample(&mut self, gl: &glow::Context, resized: bool) {
        let samples = MSAA.load(Ordering::Relaxed).min(self.ms_max);
        let samples = if samples < 2 { 0 } else { samples };
        if !resized && self.ms.map_or(0, |m| m.1) == samples {
            return;
        }
        unsafe {
            if let Some((rb, _, n, depth)) = self.ms.take() {
                // this thread's framebuffer for it (other threads' stay unused)
                if let Some(f) = self.local(gl).fbos.remove(&(false, n)) {
                    gl.delete_framebuffer(f);
                }
                gl.delete_renderbuffer(rb);
                gl.delete_renderbuffer(depth);
            }
            for m in [self.ms_glow.take(), self.ms_cover.take()]
                .into_iter()
                .flatten()
            {
                gl.delete_renderbuffer(m);
            }
            if samples == 0 {
                return;
            }
            let (w, h) = (self.target.0 as i32, self.target.1 as i32);
            let rb = gl.create_renderbuffer().expect("GL renderbuffer");
            gl.bind_renderbuffer(glow::RENDERBUFFER, Some(rb));
            gl.renderbuffer_storage_multisample(
                glow::RENDERBUFFER,
                samples as i32,
                glow::RGBA8,
                w,
                h,
            );
            let depth = gl.create_renderbuffer().expect("GL renderbuffer");
            gl.bind_renderbuffer(glow::RENDERBUFFER, Some(depth));
            gl.renderbuffer_storage_multisample(
                glow::RENDERBUFFER,
                samples as i32,
                glow::DEPTH32F_STENCIL8,
                w,
                h,
            );
            let mask = || {
                let m = gl.create_renderbuffer().expect("GL renderbuffer");
                gl.bind_renderbuffer(glow::RENDERBUFFER, Some(m));
                gl.renderbuffer_storage_multisample(
                    glow::RENDERBUFFER,
                    samples as i32,
                    glow::R8,
                    w,
                    h,
                );
                m
            };
            self.ms_glow = Some(mask());
            self.ms_cover = Some(mask());
            self.made += 1;
            self.ms = Some((rb, samples, self.made, depth));
            let fbo = self.ms_fbo(gl).unwrap();
            gl.bind_framebuffer(glow::FRAMEBUFFER, Some(fbo));
            gl.disable(glow::SCISSOR_TEST);
            gl.clear_color(0.0, 0.0, 0.0, 1.0);
            gl.depth_mask(true);
            gl.clear_depth_f32(0.0);
            gl.clear(glow::COLOR_BUFFER_BIT | glow::DEPTH_BUFFER_BIT);
        }
    }

    /// The framebuffer drawn into.
    fn draw_fbo(&mut self, gl: &glow::Context) -> glow::Framebuffer {
        match self.ms_fbo(gl) {
            Some(f) => f,
            None => self.color_fbo(gl),
        }
    }

    /// The multisampled picture into the texture shown.
    fn resolve(&mut self, gl: &glow::Context) {
        if let Some(fbo) = self.ms_fbo(gl) {
            let (w, h) = (self.target.0 as i32, self.target.1 as i32);
            let color = self.color_fbo(gl);
            unsafe {
                gl.disable(glow::SCISSOR_TEST);
                gl.bind_framebuffer(glow::READ_FRAMEBUFFER, Some(fbo));
                gl.bind_framebuffer(glow::DRAW_FRAMEBUFFER, Some(color));
                gl.blit_framebuffer(
                    0,
                    0,
                    w,
                    h,
                    0,
                    0,
                    w,
                    h,
                    glow::COLOR_BUFFER_BIT,
                    glow::NEAREST,
                );
                gl.bind_framebuffer(glow::FRAMEBUFFER, None);
            }
        }
    }

    /// With MSAA: the glow mask's samples into `glow_mask`, inside `clip` (x y w h, GL's).
    fn resolve_glow_mask(&mut self, gl: &glow::Context, clip: [i32; 4]) {
        self.resolve_mask(gl, 1, clip);
    }

    /// With MSAA: the mask at colour attachment `n` (1 glow, 2 cover) resolved into its
    /// texture, inside `clip` (x y w h, GL's).
    fn resolve_mask(&mut self, gl: &glow::Context, n: u32, [x, y, w, h]: [i32; 4]) {
        let Some(fbo) = self.ms_fbo(gl) else {
            return;
        };
        let color = self.color_fbo(gl);
        unsafe {
            gl.disable(glow::SCISSOR_TEST);
            gl.bind_framebuffer(glow::READ_FRAMEBUFFER, Some(fbo));
            let at = glow::COLOR_ATTACHMENT0 + n;
            gl.read_buffer(at);
            gl.bind_framebuffer(glow::DRAW_FRAMEBUFFER, Some(color));
            let mut to = [glow::NONE; 3];
            to[n as usize] = at;
            gl.draw_buffers(&to[..=n as usize]);
            let (x1, y1) = (x + w, y + h);
            gl.blit_framebuffer(
                x,
                y,
                x1,
                y1,
                x,
                y,
                x1,
                y1,
                glow::COLOR_BUFFER_BIT,
                glow::NEAREST,
            );
            gl.draw_buffers(&[glow::COLOR_ATTACHMENT0]);
            gl.read_buffer(glow::COLOR_ATTACHMENT0);
            gl.bind_framebuffer(glow::FRAMEBUFFER, None);
        }
    }

    /// Draw what is batched with the current state.
    fn flush(&mut self, gl: &glow::Context) {
        if self.batch.is_empty() {
            return;
        }
        let mut s = self.state;
        let filter = FILTER.load(Ordering::Relaxed);
        // a game that never filters: the port's choice does, its soft chroma key edges too
        s.linear |= filter != 0
            && !self.tiles
            && crate::game::game().glide().is_some_and(|x| x.filter_all());
        let fbo = self.draw_fbo(gl);
        let vao = self.local(gl).vao;
        unsafe {
            gl.bind_framebuffer(glow::FRAMEBUFFER, Some(fbo));
            let mut clip = s.clip;
            if let Some((r0, r1)) = self.rows {
                clip[1] = clip[1].max(r0);
                clip[3] = clip[3].min(r1);
            }
            self.scissor(gl, clip);
            gl.use_program(Some(self.prog));
            gl.bind_vertex_array(Some(vao));
            if self.per_buffer_blend {
                gl.draw_buffers(&[
                    glow::COLOR_ATTACHMENT0,
                    glow::COLOR_ATTACHMENT1,
                    glow::COLOR_ATTACHMENT2,
                ]);
            } else {
                gl.draw_buffers(&[glow::COLOR_ATTACHMENT0, glow::COLOR_ATTACHMENT1]);
            }
            let u = &self.uniforms;
            gl.uniform_2_f32(u.space.as_ref(), self.space.0 as f32, self.space.1 as f32);
            let mipmaps = filter != 0 && s.key & 0xff_ffff == 0;
            gl.uniform_1_i32(u.mipmaps.as_ref(), mipmaps as i32);
            gl.uniform_1_i32(u.tex_a.as_ref(), 1);
            gl.uniform_1_i32(u.tex.as_ref(), 0);
            gl.uniform_1_i32(u.tex_hd.as_ref(), 2);
            let aniso = (filter.max(1) as f32).min(self.aniso_max);
            if let Some(hd) = &mut self.hd {
                gl.active_texture(glow::TEXTURE2);
                gl.bind_texture(glow::TEXTURE_2D_ARRAY, Some(hd.array));
                if hd.stale {
                    gl.generate_mipmap(glow::TEXTURE_2D_ARRAY);
                    hd.stale = false;
                }
                if aniso != self.aniso && self.aniso_max > 1.0 {
                    gl.tex_parameter_f32(
                        glow::TEXTURE_2D_ARRAY,
                        glow::TEXTURE_MAX_ANISOTROPY_EXT,
                        aniso,
                    );
                }
            }
            for (k, t) in [(glow::TEXTURE1, self.alpha), (glow::TEXTURE0, self.array)] {
                gl.active_texture(k);
                gl.bind_texture(glow::TEXTURE_2D_ARRAY, Some(t));
                if aniso != self.aniso && self.aniso_max > 1.0 {
                    gl.tex_parameter_f32(
                        glow::TEXTURE_2D_ARRAY,
                        glow::TEXTURE_MAX_ANISOTROPY_EXT,
                        aniso,
                    );
                }
            }
            self.aniso = aniso;
            gl.uniform_2_i32(u.clamp_st.as_ref(), s.clamp.0 as i32, s.clamp.1 as i32);
            gl.uniform_1_i32(u.chroma.as_ref(), s.chroma as i32);
            let key = s.key;
            gl.uniform_3_f32(
                u.key.as_ref(),
                (key >> 16 & 0xff) as f32 / 255.0,
                (key >> 8 & 0xff) as f32 / 255.0,
                (key & 0xff) as f32 / 255.0,
            );
            gl.uniform_1_i32(u.linear_filter.as_ref(), s.linear as i32);
            // the depth buffer: z (1, 3) or w (2, 4); compared values grow towards the viewer
            // for z, and the stored w values too (1 / (w + 1)): Glide's functions on w turn round
            let depth = match s.depth_mode {
                1 | 3 => 1,
                2 | 4 => 2,
                _ => 0,
            };
            gl.uniform_1_i32(u.depth_mode.as_ref(), depth);
            if depth == 0 {
                gl.disable(glow::DEPTH_TEST);
            } else {
                gl.enable(glow::DEPTH_TEST);
                let w = depth == 2;
                gl.depth_func(match s.depth_func & 7 {
                    0 => glow::NEVER,
                    1 => {
                        if w {
                            glow::GREATER
                        } else {
                            glow::LESS
                        }
                    }
                    2 => glow::EQUAL,
                    3 => {
                        if w {
                            glow::GEQUAL
                        } else {
                            glow::LEQUAL
                        }
                    }
                    4 => {
                        if w {
                            glow::LESS
                        } else {
                            glow::GREATER
                        }
                    }
                    5 => glow::NOTEQUAL,
                    6 => {
                        if w {
                            glow::LEQUAL
                        } else {
                            glow::GEQUAL
                        }
                    }
                    _ => glow::ALWAYS,
                });
            }
            gl.depth_mask(depth != 0 && s.depth_mask);
            if s.once {
                gl.enable(glow::STENCIL_TEST);
                gl.stencil_func(glow::NOTEQUAL, 1, 0xff);
                gl.stencil_op(glow::KEEP, glow::KEEP, glow::REPLACE);
            }
            gl.color_mask(
                s.color_mask.0,
                s.color_mask.0,
                s.color_mask.0,
                s.color_mask.1,
            );
            gl.uniform_1_i32(u.fog_mode.as_ref(), s.fog as i32);
            let fc = s.fog_color;
            gl.uniform_3_f32(
                u.fog_color.as_ref(),
                (fc >> 16 & 0xff) as f32 / 255.0,
                (fc >> 8 & 0xff) as f32 / 255.0,
                (fc & 0xff) as f32 / 255.0,
            );
            let table = s.fog_table.map(|v| v as f32 / 255.0);
            gl.uniform_1_f32_slice(u.fog_table.as_ref(), &table);
            gl.bind_buffer(glow::ARRAY_BUFFER, Some(self.vbo));
            let bytes =
                std::slice::from_raw_parts(self.batch.as_ptr() as *const u8, self.batch.len() * 4);
            gl.buffer_data_u8_slice(glow::ARRAY_BUFFER, bytes, glow::STREAM_DRAW);
            let last = (self.batch.len() / VERTEX, s.blend);
            let (mut from, mut blend) = (0, None);
            for &(end, b) in self.parts.iter().chain(std::iter::once(&last)) {
                if end > from {
                    if blend != Some(b) {
                        set_blend(gl, u, self.per_buffer_blend, &s, b);
                        blend = Some(b);
                    }
                    gl.draw_arrays(self.batch_mode, from as i32, (end - from) as i32);
                    super::picture_log::draw(end - from);
                }
                from = end;
            }
            gl.draw_buffers(&[glow::COLOR_ATTACHMENT0]);
            gl.disable(glow::SCISSOR_TEST);
            gl.disable(glow::BLEND);
            gl.disable(glow::DEPTH_TEST);
            gl.disable(glow::STENCIL_TEST);
            gl.depth_mask(true);
            gl.color_mask(true, true, true, true);
        }
        self.batch.clear();
        self.parts.clear();
    }

    /// Change the state, drawing what was batched with the old one first; a change of the
    /// blending alone starts a part of the batch (`parts`).
    fn set(&mut self, gl: &glow::Context, f: impl FnOnce(&mut State)) {
        let mut s = self.state;
        f(&mut s);
        if s != self.state {
            let blend_only = State {
                blend: self.state.blend,
                ..s
            } == self.state;
            if blend_only && !self.batch.is_empty() {
                self.parts
                    .push((self.batch.len() / VERTEX, self.state.blend));
            } else {
                self.flush(gl);
            }
            self.state = s;
        }
    }

    /// Add vertices (GrVertex at guest addresses) as primitives of `mode`.
    fn add(&mut self, gl: &glow::Context, mode: u32, verts: &[u32]) {
        if discarding() {
            return;
        }
        let m = mem();
        if let (1 | 2, &[a, b, c]) = (self.cull, verts) {
            // Glide's signed area (in its own y direction): negative or positive ones are culled
            let p = |v: u32| (f32::from_bits(m.rd32(v)), f32::from_bits(m.rd32(v + 4)));
            let (a, b, c) = (p(a), p(b), p(c));
            let area = (a.0 - b.0) * (b.1 - c.1) - (b.0 - c.0) * (a.1 - b.1);
            if self.cull == 1 && area < 0.0 || self.cull == 2 && area > 0.0 {
                return;
            }
        }
        if self.hud.is_some() {
            self.place_hud(gl, verts);
        }
        // the texture as the primitive uses it, looked up once: (once, pending or of a palette
        // format)
        let (once, stale) = self
            .tex
            .and_then(|a| self.textures.get(&a))
            .map_or((false, false), |t| {
                (t.once, t.pending.is_some() || paletted(t.format))
            });
        if once != self.state.once {
            self.set(gl, |s| s.once = once);
        }
        if mode != self.batch_mode {
            self.flush(gl);
            self.batch_mode = mode;
        }
        let k = self.constant;
        let ch = |sh: u32| ((k >> sh & 0xff) as f32 / 255.0).to_bits();
        let konst = [ch(16), ch(8), ch(0), ch(24)];
        // the combine units a byte each, then invert bits, texturing, the layer (12 bits: up to
        // MAX_LAYERS) and the replacement's layer + 1, its size
        let bytes = |u: [u32; 5]| u[0] | u[1] << 8 | u[2] << 16 | u[3] << 24;
        if let Some(a) = self.tex.filter(|_| stale) {
            self.repalette(a);
            self.commit(gl, a);
        }
        let tex = self.tex.and_then(|a| self.textures.get(&a));
        let mode = [
            bytes(self.cc),
            bytes(self.ac),
            (self.cc[4] & 1)
                | (self.ac[4] & 1) << 1
                | (tex.is_some() as u32) << 2
                | (self.tex_alpha_zero as u32) << 3
                | tex.map_or(0, |t| t.layer << 8 | t.hd.map_or(0, |l| l + 1) << 20),
            tex.map_or(0, |t| t.w | t.h << 10) | self.alpha_test.0 << 20 | self.alpha_test.1 << 24,
        ];
        // x y z r g b ooz a oow, then tmu 0: sow tow oow. Glide's s and t go 0..256 over the
        // texture's longer side whatever its size: in texels times its size / 256
        let k = tex.map_or(1.0, |t| t.w.max(t.h) as f32 / 256.0);
        let sow = |v: u32| {
            (
                f32::from_bits(m.rd32(v + 0x24)) * k,
                f32::from_bits(m.rd32(v + 0x28)) * k,
            )
        };
        // the vertex's oow: without grHints(GR_HINT_STWHINT, GR_STWHINT_W_DIFF_TMU0) Glide
        // ignores tmu 0's (POD leaves garbage there); tmu 0's when the vertex's is 0 (Recoil)
        let q = |v: u32| match f32::from_bits(m.rd32(v + 0x20)) {
            0.0 => match f32::from_bits(m.rd32(v + 0x2c)) {
                0.0 => 1.0,
                q => q,
            },
            q => q,
        };
        let st = |v: u32| {
            let (s, t) = sow(v);
            (s / q(v), t / q(v))
        };
        let mut b = [f32::MAX, f32::MAX, f32::MIN, f32::MIN];
        for &v in verts {
            let (s, t) = st(v);
            b = [b[0].min(s), b[1].min(t), b[2].max(s), b[3].max(t)];
        }
        let b = b.map(f32::to_bits);
        // with the origin at the lower left, y counts up from the bottom
        let flip = self.lower_left.then_some(self.space.1 as f32);
        let ext = crate::game::game().glide();
        let xy = |v: u32| {
            let (x, y) = (
                unsnap(f32::from_bits(m.rd32(v))),
                unsnap(f32::from_bits(m.rd32(v + 4))),
            );
            // the game's own place for the vertex (one more precise than Glide got)
            let (x, y) = ext
                .and_then(|e| e.vertex(v, x, y, f32::from_bits(m.rd32(v + 0x20))))
                .unwrap_or((x, y));
            (x, flip.map_or(y, |h| h - y))
        };
        // a line: a quad as wide as the game's line at its resolution
        let quad = if let [v0, v1] = *verts {
            Some(self.line_offsets(xy(v0), xy(v1)))
        } else {
            None
        };
        self.batch
            .reserve(if quad.is_some() { 6 } else { verts.len() } * VERTEX);
        let bias = (self.depth_bias as f32).to_bits();
        let mut put = |v: u32, (x, y): (f32, f32)| {
            // tmu 0's sow tow oow, interpolated linearly on the screen and divided per pixel
            let q = q(v);
            let (s, t) = sow(v);
            // (one copy into the batch: an extend for each part was ~3 % of POD Gold's game
            // thread in a race)
            let vertex: [u32; VERTEX] = [
                x.to_bits(),
                y.to_bits(),
                m.rd32(v + 0xc),
                m.rd32(v + 0x10),
                m.rd32(v + 0x14),
                m.rd32(v + 0x1c),
                s.to_bits(),
                t.to_bits(),
                q.to_bits(),
                konst[0],
                konst[1],
                konst[2],
                konst[3],
                mode[0],
                mode[1],
                mode[2],
                mode[3],
                b[0],
                b[1],
                b[2],
                b[3],
                // ooz, oow and the bias for the depth buffer
                m.rd32(v + 0x18),
                m.rd32(v + 0x20),
                bias,
            ];
            self.batch.extend_from_slice(&vertex);
        };
        if let (Some([n0, n1, n2, n3]), &[v0, v1]) = (quad, verts) {
            put(v0, n0);
            put(v0, n1);
            put(v1, n2);
            put(v1, n2);
            put(v0, n1);
            put(v1, n3);
        } else {
            for &v in verts {
                put(v, xy(v));
            }
        }
    }

    /// The corners of a line from `a` to `b` (in the vertices' space) drawn as a quad: a pixel
    /// wide at 720 lines (the laser sight: 1 pixel stayed hair-thin at high resolution), at
    /// least one; past the ends by half that, as GL draws lines.
    fn line_offsets(&self, a: (f32, f32), b: (f32, f32)) -> [(f32, f32); 4] {
        let ([_, _, vw, vh], _) = self.view_rect();
        // target pixels per unit of the vertices' space
        let (kx, ky) = (vw / self.space.0 as f32, vh / self.space.1 as f32);
        let width = (self.target.1 as f32 / 720.0).round().max(1.0);
        let (dx, dy) = ((b.0 - a.0) * kx, (b.1 - a.1) * ky);
        let len = (dx * dx + dy * dy).sqrt();
        let (ux, uy) = if len > 0.0 {
            (dx / len, dy / len)
        } else {
            (1.0, 0.0)
        };
        let h = width / 2.0;
        // along (u) and across (n = u turned) in pixels, back to the space's units
        let p = |o: (f32, f32), along: f32, across: f32| {
            (
                o.0 + (ux * along - uy * across) / kx,
                o.1 + (uy * along + ux * across) / ky,
            )
        };
        [p(a, -h, -h), p(a, -h, h), p(b, h, -h), p(b, h, h)]
    }

    /// The picture (with `depth`: its depth) so far brought down to the Glide screen's size in
    /// this thread's read framebuffer, left bound; the bottom row first if `lower`, else the
    /// top one. Only the view's rectangle is read back: reading the whole target (up to the
    /// window's size) and picking its pixels here was ~30% of a race in Motorhead.
    fn to_read_fbo(&mut self, gl: &glow::Context, depth: bool, lower: bool) {
        self.flush(gl);
        let (tw, th) = (self.target.0 as i32, self.target.1 as i32);
        if depth {
            // multisampled: its depth into the target's own first (a resolve keeps the size)
            if let Some(ms) = self.ms_fbo(gl) {
                let src = self.color_fbo(gl);
                unsafe {
                    gl.disable(glow::SCISSOR_TEST);
                    gl.bind_framebuffer(glow::READ_FRAMEBUFFER, Some(ms));
                    gl.bind_framebuffer(glow::DRAW_FRAMEBUFFER, Some(src));
                    gl.blit_framebuffer(
                        0,
                        0,
                        tw,
                        th,
                        0,
                        0,
                        tw,
                        th,
                        glow::DEPTH_BUFFER_BIT,
                        glow::NEAREST,
                    );
                }
            }
        } else {
            self.resolve(gl);
        }
        let ([vx, vy, vw, vh], _) = self.view_rect();
        let (w, h) = self.res;
        let src = self.color_fbo(gl);
        let dst = self.read_fbo(gl);
        let bit = if depth {
            glow::DEPTH_BUFFER_BIT
        } else {
            glow::COLOR_BUFFER_BIT
        };
        // GL's rows from the bottom: the guest's first row at the bottom, or turned over
        let (y0, y1) = if lower { (0, h as i32) } else { (h as i32, 0) };
        unsafe {
            gl.disable(glow::SCISSOR_TEST);
            gl.bind_framebuffer(glow::READ_FRAMEBUFFER, Some(src));
            gl.bind_framebuffer(glow::DRAW_FRAMEBUFFER, Some(dst));
            gl.blit_framebuffer(
                vx.round() as i32,
                (th as f32 - vy - vh).round() as i32,
                (vx + vw).round() as i32,
                (th as f32 - vy).round() as i32,
                0,
                y0,
                w as i32,
                y1,
                bit,
                glow::NEAREST,
            );
            gl.bind_framebuffer(glow::FRAMEBUFFER, Some(dst));
        }
    }

    /// The picture (`depth`: the depth buffer) so far at the Glide screen's size, straight into
    /// guest memory at `buf` (rows `LFB_STRIDE` apart, the bottom row first if `lower`), as
    /// Glide keeps it: 565 pixels, or z-buffer values (ooz, 0..0xffff, larger nearer). The GPU
    /// brings it down to the screen's size, turns it the right way up and converts the picture;
    /// here only the read. (Converted and written pixel by pixel here, it was about a third of
    /// a race in Motorhead.)
    fn read_back(&mut self, gl: &glow::Context, depth: bool, buf: u32, lower: bool) {
        let (w, h) = self.res;
        let out = mem().slice(buf, (LFB_STRIDE * h) as usize);
        if depth {
            let w_buffer = matches!(self.state.depth_mode, 2 | 4);
            self.depth(gl, lower, |z| {
                // a plain loop per row into u16, vectorised (a branch and byte copies per
                // pixel were ~10% of a race)
                let mut row = vec![0u16; w as usize];
                for (y, line) in z.chunks_exact(w as usize).enumerate() {
                    for (d, &v) in row.iter_mut().zip(line) {
                        *d = ooz(v, w_buffer);
                    }
                    let at = y * LFB_STRIDE as usize;
                    // SAFETY: the row's u16 as bytes (x86: little-endian, as the guest's)
                    let bytes = unsafe {
                        std::slice::from_raw_parts(row.as_ptr() as *const u8, 2 * row.len())
                    };
                    out[at..at + bytes.len()].copy_from_slice(bytes);
                }
            });
            return;
        }
        self.to_read_fbo(gl, false, lower);
        unsafe {
            gl.pixel_store_i32(glow::PACK_ROW_LENGTH, (LFB_STRIDE / 2) as i32);
            gl.pixel_store_i32(glow::PACK_ALIGNMENT, 2);
            gl.read_pixels(
                0,
                0,
                w as i32,
                h as i32,
                glow::RGB,
                glow::UNSIGNED_SHORT_5_6_5,
                glow::PixelPackData::Slice(Some(out)),
            );
            gl.pixel_store_i32(glow::PACK_ROW_LENGTH, 0);
            gl.pixel_store_i32(glow::PACK_ALIGNMENT, 4);
            gl.bind_framebuffer(glow::FRAMEBUFFER, None);
        }
    }

    /// The depth buffer so far at the Glide screen's size (the bottom row first if `lower`) as
    /// the depth buffer keeps it (floats 0..1, rows of the screen's width), to `f`: now, or a
    /// picture late when the game allows it (`GlideExt::late_depth`, `depth_late`).
    fn depth(&mut self, gl: &glow::Context, lower: bool, f: impl FnOnce(&[f32])) {
        let late = crate::game::game().glide().is_some_and(|x| x.late_depth());
        if late {
            return self.depth_late(gl, lower, f);
        }
        self.to_read_fbo(gl, true, lower);
        let (w, h) = self.res;
        let mut z = vec![0f32; (w * h) as usize];
        unsafe {
            // SAFETY: the floats as bytes, filled by the read
            let bytes = std::slice::from_raw_parts_mut(z.as_mut_ptr() as *mut u8, 4 * z.len());
            gl.read_pixels(
                0,
                0,
                w as i32,
                h as i32,
                glow::DEPTH_COMPONENT,
                glow::FLOAT,
                glow::PixelPackData::Slice(Some(bytes)),
            );
            gl.bind_framebuffer(glow::FRAMEBUFFER, None);
        }
        f(&z);
    }

    /// As `depth`, a picture late: this picture's read goes into a pixel buffer, `f` gets the
    /// last picture's (done by now) mapped. Waiting for the GPU at each read was about a fifth
    /// of a race in Motorhead; a light's visibility a picture late is not seen. The first read
    /// (or one of another size) waits for its own. (Read as 16-bit values, the driver converted
    /// them and the read waited all the same.)
    fn depth_late(&mut self, gl: &glow::Context, lower: bool, f: impl FnOnce(&[f32])) {
        self.to_read_fbo(gl, true, lower);
        let (w, h) = self.res;
        let key = (w, h, lower);
        let len = (w * h * 4) as i32;
        let l = self.local(gl);
        let k = l.depth_last.map_or(0, |j| j ^ 1);
        unsafe {
            let r = l.depth_reads[k].get_or_insert_with(|| DepthRead {
                pbo: gl.create_buffer().expect("GL buffer"),
                key: (0, 0, false),
                fence: None,
            });
            gl.bind_buffer(glow::PIXEL_PACK_BUFFER, Some(r.pbo));
            if r.key != key {
                gl.buffer_data_size(glow::PIXEL_PACK_BUFFER, len, glow::STREAM_READ);
                r.key = key;
            }
            if let Some(f) = r.fence.take() {
                gl.delete_sync(f);
            }
            gl.read_pixels(
                0,
                0,
                w as i32,
                h as i32,
                glow::DEPTH_COMPONENT,
                glow::FLOAT,
                glow::PixelPackData::BufferOffset(0),
            );
            r.fence = gl.fence_sync(glow::SYNC_GPU_COMMANDS_COMPLETE, 0).ok();
            gl.bind_framebuffer(glow::FRAMEBUFFER, None);
            let src = match l.depth_last {
                Some(j) if l.depth_reads[j].as_ref().is_some_and(|r| r.key == key) => j,
                _ => k,
            };
            l.depth_last = Some(k);
            let r = l.depth_reads[src].as_mut().unwrap();
            if let Some(f) = r.fence.take() {
                gl.client_wait_sync(f, glow::SYNC_FLUSH_COMMANDS_BIT, i32::MAX);
                gl.delete_sync(f);
            }
            gl.bind_buffer(glow::PIXEL_PACK_BUFFER, Some(r.pbo));
            let p = gl.map_buffer_range(glow::PIXEL_PACK_BUFFER, 0, len, glow::MAP_READ_BIT);
            if !p.is_null() {
                // (a mapped buffer is aligned for floats)
                f(std::slice::from_raw_parts(p as *const f32, (w * h) as usize));
                gl.unmap_buffer(glow::PIXEL_PACK_BUFFER);
            }
            gl.bind_buffer(glow::PIXEL_PACK_BUFFER, None);
        }
    }

    /// The depth buffer's z-buffer values (`depth`) at `points` of the Glide screen (from the
    /// top left); None beside the screen.
    fn depth_points(&mut self, gl: &glow::Context, points: &[(i64, i64)]) -> Vec<Option<u16>> {
        let (w, h) = (self.res.0 as i64, self.res.1 as i64);
        let w_buffer = matches!(self.state.depth_mode, 2 | 4);
        let mut out = vec![None; points.len()];
        self.depth(gl, false, |z| {
            for (o, &(x, y)) in out.iter_mut().zip(points) {
                if (0..w).contains(&x) && (0..h).contains(&y) {
                    *o = Some(ooz(z[(y * w + x) as usize], w_buffer));
                }
            }
        });
        out
    }

    /// The picture so far at the Glide screen's size, rows from the top, as 0xRRGGBB.
    fn read_screen(&mut self, gl: &glow::Context) -> Vec<u32> {
        self.to_read_fbo(gl, false, false);
        let (w, h) = self.res;
        let mut px = vec![0u8; (w * h * 4) as usize];
        unsafe {
            gl.read_pixels(
                0,
                0,
                w as i32,
                h as i32,
                glow::RGBA,
                glow::UNSIGNED_BYTE,
                glow::PixelPackData::Slice(Some(&mut px)),
            );
            gl.bind_framebuffer(glow::FRAMEBUFFER, None);
        }
        let mut out = Vec::with_capacity((w * h) as usize);
        for y in 0..h {
            let row = &px[(y * w * 4) as usize..][..(w * 4) as usize];
            out.extend(
                row.chunks_exact(4)
                    .map(|p| (p[0] as u32) << 16 | (p[1] as u32) << 8 | p[2] as u32),
            );
        }
        out
    }

    /// RGBA pixels (`w` x `h`, rows from the top) over the picture at screen position `x`, `y`
    /// (from the top); transparent ones are left out.
    fn draw_pixels(
        &mut self,
        gl: &glow::Context,
        (x, y): (i32, i32),
        (w, h): (u32, u32),
        rgba: &[u8],
    ) {
        self.blit_holds_lfb = false;
        self.draw_pixels_kept(gl, (x, y), (w, h), Some(rgba));
    }

    /// As `draw_pixels`; None: the pixels the blit texture holds already.
    fn draw_pixels_kept(
        &mut self,
        gl: &glow::Context,
        (x, y): (i32, i32),
        (w, h): (u32, u32),
        rgba: Option<&[u8]>,
    ) {
        let rect = [x as f32, y as f32, w as f32, h as f32];
        let screen = [0, 0, self.res.0 as i32, self.res.1 as i32];
        self.draw_image_kept(gl, rect, (w, h), rgba, screen, false);
    }

    /// RGBA pixels (`w` x `h`, rows from the top) stretched over `rect` (x, y from the top,
    /// width, height in screen pixels), cut to `clip` (x0 y0 x1 y1 in screen pixels, may lie
    /// beside the screen: a view narrower than the frame draws there too); transparent ones
    /// are left out, with `blend` the others are blended by their alpha.
    fn draw_image(
        &mut self,
        gl: &glow::Context,
        rect: [f32; 4],
        size: (u32, u32),
        rgba: &[u8],
        clip: [i32; 4],
        blend: bool,
    ) {
        // (the blit texture no longer holds an LFB's pixels)
        self.blit_holds_lfb = false;
        self.draw_image_kept(gl, rect, size, Some(rgba), clip, blend);
    }

    /// As `draw_image`; `rgba` None: the pixels the blit texture holds already.
    fn draw_image_kept(
        &mut self,
        gl: &glow::Context,
        [x, y, rw, rh]: [f32; 4],
        (w, h): (u32, u32),
        rgba: Option<&[u8]>,
        clip: [i32; 4],
        blend: bool,
    ) {
        self.flush(gl);
        let fbo = self.draw_fbo(gl);
        let empty = self.local(gl).empty;
        let (sw, sh) = (self.res.0 as f32, self.res.1 as f32);
        let (prog, tex) = self.blit;
        unsafe {
            gl.bind_framebuffer(glow::FRAMEBUFFER, Some(fbo));
            self.scissor(gl, clip);
            gl.active_texture(glow::TEXTURE0);
            gl.bind_texture(glow::TEXTURE_2D, Some(tex));
            if let Some(rgba) = rgba {
                gl.tex_image_2d(
                    glow::TEXTURE_2D,
                    0,
                    glow::RGBA8 as i32,
                    w as i32,
                    h as i32,
                    0,
                    glow::RGBA,
                    glow::UNSIGNED_BYTE,
                    glow::PixelUnpackData::Slice(Some(rgba)),
                );
            }
            gl.use_program(Some(prog));
            gl.uniform_1_i32(super::gl::uniform(gl, prog, "img").as_ref(), 0);
            // over the whole target (the view's viewport would cut what lies beside it), the
            // screen pixels placed as the view places them
            let ([vx, vy, vw, vh], _) = self.view_rect();
            let (tw, th) = (self.target.0 as f32, self.target.1 as f32);
            gl.viewport(0, 0, tw as i32, th as i32);
            let nx = |v: f32| (vx + v * vw / sw) / tw * 2.0 - 1.0;
            let ny = |v: f32| 1.0 - (vy + v * vh / sh) / th * 2.0;
            let r = [nx(x), ny(y + rh), nx(x + rw), ny(y)];
            gl.uniform_4_f32(
                super::gl::uniform(gl, prog, "rect").as_ref(),
                r[0],
                r[1],
                r[2],
                r[3],
            );
            if blend {
                gl.enable(glow::BLEND);
                gl.blend_func(glow::SRC_ALPHA, glow::ONE_MINUS_SRC_ALPHA);
            }
            gl.bind_vertex_array(Some(empty));
            gl.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);
            gl.disable(glow::SCISSOR_TEST);
            gl.disable(glow::BLEND);
        }
    }

    /// grLfbLock: the guest buffer of the Glide screen (read: the picture so far; write:
    /// `LFB_UNTOUCHED`, drawn where changed at grLfbUnlock).
    /// `buffer`: GR_BUFFER_FRONTBUFFER 0, BACKBUFFER 1 (the picture), AUXBUFFER 2 (depth;
    /// read only).
    fn lfb_lock(
        &mut self,
        gl: &glow::Context,
        write: bool,
        buffer: u32,
        mode: u32,
        lower: bool,
    ) -> u32 {
        static BUF: AtomicU32 = AtomicU32::new(0);
        let (w, h) = self.res;
        let mut buf = BUF.load(Ordering::Relaxed);
        if buf == 0 {
            // the largest Glide screen
            buf = super::alloc(LFB_STRIDE * 1200);
            BUF.store(buf, Ordering::Relaxed);
        }
        let m = mem();
        if write {
            let untouched = LFB_UNTOUCHED.to_le_bytes();
            for y in 0..h {
                for p in m
                    .slice(buf + y * LFB_STRIDE, 2 * w as usize)
                    .chunks_exact_mut(2)
                {
                    p.copy_from_slice(&untouched);
                }
            }
        } else {
            self.read_back(gl, buffer == 2, buf, lower);
        }
        self.lfb = Some(Lfb {
            buf,
            write,
            mode,
            lower,
        });
        buf
    }

    fn lfb_unlock(&mut self, gl: &glow::Context) {
        let Some(l) = self.lfb.take() else { return };
        if !l.write {
            return;
        }
        let (w, h) = self.res;
        let m = mem();
        let row_of = |y: u32| {
            let row = if l.lower { h - 1 - y } else { y };
            &*m.slice(l.buf + row * LFB_STRIDE, 2 * w as usize)
        };
        let px = |r: &[u8], x: usize| u16::from_le_bytes([r[2 * x], r[2 * x + 1]]);
        // the same pixels as the last time: its bands again
        let last = self.lfb_last.take();
        let alike = last
            .as_ref()
            .is_some_and(|d| (d.mode, d.lower, d.res) == (l.mode, l.lower, (w, h)));
        let (mut raw, last_bands) = last.map_or((Vec::new(), Vec::new()), |d| (d.raw, d.bands));
        let row_bytes = 2 * w as usize;
        let mut same = alike && raw.len() == row_bytes * h as usize;
        raw.resize(row_bytes * h as usize, 0);
        for y in 0..h {
            let r = row_of(y);
            let dst = &mut raw[y as usize * row_bytes..][..row_bytes];
            if same && dst != r {
                same = false;
            }
            if !same {
                dst.copy_from_slice(r);
            }
        }
        if same {
            let one = last_bands.len() == 1;
            for (at, size, rgba) in &last_bands {
                // (the blit texture still holds the only band: not sent again)
                let kept = one && self.blit_holds_lfb;
                self.draw_pixels_kept(gl, *at, *size, (!kept).then_some(&rgba[..]));
            }
            self.blit_holds_lfb = one;
            self.lfb_last = Some(LfbDrawn {
                raw,
                mode: l.mode,
                lower: l.lower,
                res: (w, h),
                bands: last_bands,
            });
            return;
        }
        // only what the game wrote is drawn, in bands of rows (a HUD: a few parts of the
        // screen, ~5000 pixels; the whole screen cost ~0.6 ms a picture, one rectangle around
        // them all ~0.25 ms)
        let mut bands: Vec<(usize, usize, u32, u32)> = Vec::new();
        for y in 0..h {
            let Some((a, b)) = touched(row_of(y)) else {
                continue;
            };
            match bands.last_mut() {
                Some(band) if y - band.3 <= LFB_BAND_GAP => {
                    *band = (band.0.min(a), band.1.max(b), band.2, y + 1);
                }
                _ => bands.push((a, b, y, y + 1)),
            }
        }
        // (the bands' buffers of the last time used again)
        let mut spare: Vec<Vec<u8>> = last_bands.into_iter().map(|b| b.2).collect();
        spare.push(std::mem::take(&mut self.lfb_rgba));
        let mut drawn = Vec::with_capacity(bands.len());
        for (x0, x1, y0, y1) in bands {
            let bw = x1 - x0;
            let mut rgba = spare.pop().unwrap_or_default();
            rgba.clear();
            rgba.resize(bw * (y1 - y0) as usize * 4, 0);
            for (i, y) in (y0..y1).enumerate() {
                let r = row_of(y);
                for x in x0..x1 {
                    let v = px(r, x);
                    if v != LFB_UNTOUCHED {
                        let p = (i * bw + x - x0) * 4;
                        rgba[p..p + 4].copy_from_slice(&pixel16(v, l.mode));
                    }
                }
            }
            let (at, size) = ((x0 as i32, y0 as i32), (bw as u32, y1 - y0));
            self.draw_pixels_kept(gl, at, size, Some(&rgba));
            drawn.push((at, size, rgba));
        }
        self.blit_holds_lfb = drawn.len() == 1;
        self.lfb_rgba = spare.pop().unwrap_or_default();
        self.lfb_last = Some(LfbDrawn {
            raw,
            mode: l.mode,
            lower: l.lower,
            res: (w, h),
            bands: drawn,
        });
    }

    /// Texels into the texture at TMU address `addr` (rows `rows` of its top level, or all).
    fn download(
        &mut self,
        gl: &glow::Context,
        addr: u32,
        lod: u32,
        aspect: u32,
        format: u32,
        data: u32,
        rows: Option<(u32, u32)>,
    ) {
        let (w, h) = lod_size(lod, aspect);
        let bpt = bytes_per_texel(format);
        let bytes = w * h * bpt;
        self.downloads += 1;
        let stamp = self.downloads;
        let (r0, r1) = rows.unwrap_or((0, h - 1));
        let r1 = r1.min(h - 1);
        // the same texels again: nothing to do (and no flush)
        let src: Option<&[u8]> =
            (r0 <= r1).then(|| &*mem().slice(data, ((r1 - r0 + 1) * w * bpt) as usize));
        let at = (r0 * w * bpt) as usize;
        if let (Some(t), Some(src)) = (self.textures.get_mut(&addr), src) {
            let known = t
                .known
                .get(r0 as usize..=r1 as usize)
                .is_some_and(|k| k.iter().all(|&k| k));
            if (t.w, t.h, t.bytes, t.format) == (w, h, bytes, format)
                && known
                && t.raw[at..at + src.len()] == src[..]
            {
                t.stamp = stamp;
                return;
            }
        }
        match self.textures.get_mut(&addr) {
            Some(t) if (t.w, t.h, t.bytes) == (w, h, bytes) => {
                t.stamp = stamp;
                if t.format != format {
                    t.known.fill(false);
                    t.format = format;
                }
                t.layer
            }
            _ => {
                // what it overwrites in TMU memory is gone; then a free layer, or the one
                // downloaded longest ago
                self.textures
                    .retain(|&a, t| a + t.bytes <= addr || addr + bytes <= a);
                if self.textures.len() as u32 >= self.layers && self.layers < self.max_layers {
                    self.grow(gl);
                }
                let layer = (0..self.layers)
                    .find(|l| self.textures.values().all(|t| t.layer != *l))
                    .unwrap_or_else(|| {
                        let (&a, t) = self.textures.iter().min_by_key(|t| t.1.stamp).unwrap();
                        let l = t.layer;
                        self.textures.remove(&a);
                        l
                    });
                self.textures.insert(
                    addr,
                    Texture {
                        layer,
                        w,
                        h,
                        bytes,
                        stamp,
                        hd: None,
                        raw: vec![0; bytes as usize],
                        known: vec![false; h as usize],
                        format,
                        staged: vec![0; (w * h * 4) as usize],
                        staged_alpha: vec![0; (w * h * 2) as usize],
                        pending: None,
                        pal_stamp: 0,
                        once: false,
                        average: None,
                    },
                );
                layer
            }
        };
        let Some(src) = src else { return };
        {
            let t = self.textures.get_mut(&addr).unwrap();
            t.raw[at..at + src.len()].copy_from_slice(src);
            t.known[r0 as usize..=r1 as usize].fill(true);
        }
        let n = ((r1 - r0 + 1) * w) as usize;
        let bytes_in = mem().slice(data, n * bytes_per_texel(format) as usize);
        let (table, table_stamp) = self.table(format);
        let mut px = convert(format, bytes_in, n, table);
        let key = super::hd::hash(format, w, r1 - r0 + 1, bytes_in);
        if let Some(x) = crate::game::game().glide() {
            x.recolour(key, &mut px);
        }
        // as a replacement has it: alpha 0 where keyed out
        let original: Vec<u8> = px
            .chunks(4)
            .flat_map(|p| [p[0], p[1], p[2], if p[..3] == [0, 0, 0] { 0 } else { 255 }])
            .collect();
        super::hd::dump(key, w, r1 - r0 + 1, &original);
        let t = self.textures.get_mut(&addr).unwrap();
        if (r0, r1) == (0, h - 1) {
            t.once = crate::game::game().glide().is_some_and(|x| x.once(key));
        }
        t.pal_stamp = table_stamp;
        stage(t, r0, r1, &px);
        // the replacements read the original's layer: up at once
        if self.hd.is_some() {
            self.flush(gl);
            self.commit(gl, addr);
            self.replace(gl, addr, key, (r0, r1), &original);
        }
    }

    /// The colours a texture format looks its texels up in, and their hash: the NCC table
    /// chosen for YIQ formats, else the palette.
    fn table(&self, format: u32) -> (&[u32], u64) {
        if ncc(format) {
            (&self.ncc[self.ncc_sel], self.ncc_stamp[self.ncc_sel])
        } else {
            (&self.palette, self.palette_stamp)
        }
    }

    /// A texture of a palette format drawn after the palette changed: its texels converted
    /// again with the palette now (Glide looks them up when drawing).
    fn repalette(&mut self, addr: u32) {
        let Some(format) = self.textures.get(&addr).map(|t| t.format) else {
            return;
        };
        // the fields apart (`table` borrows all of self)
        let (palette, stamp) = if ncc(format) {
            (&self.ncc[self.ncc_sel], self.ncc_stamp[self.ncc_sel])
        } else {
            (&self.palette, self.palette_stamp)
        };
        let Some(t) = self.textures.get_mut(&addr) else {
            return;
        };
        if !paletted(t.format) || t.pal_stamp == stamp || !t.known.iter().all(|&k| k) {
            return;
        }
        let mut px = convert(t.format, &t.raw, (t.w * t.h) as usize, palette);
        // the game's recolouring again: a YIQ texture is often downloaded before its NCC table
        if let Some(x) = crate::game::game().glide() {
            x.recolour(super::hd::hash(t.format, t.w, t.h, &t.raw), &mut px);
        }
        t.pal_stamp = stamp;
        let h = t.h;
        stage(t, 0, h - 1, &px);
    }

    /// Twice the layers (all textures in use, TMU memory not full): new arrays, every texture
    /// uploaded again from its staged texels at its next draw.
    /// Its TMU memory, taken out (the GL objects of the textures go with the context).
    fn take_tmu(&mut self) -> Tmu {
        Tmu {
            textures: std::mem::take(&mut self.textures),
            downloads: self.downloads,
            palette: std::mem::take(&mut self.palette),
            palette_stamp: self.palette_stamp,
        }
    }

    /// The TMU memory of the screen before: its textures go up again when next drawn with.
    fn restore_tmu(&mut self, gl: &glow::Context, tmu: Tmu) {
        let used = tmu
            .textures
            .values()
            .map(|t| t.layer + 1)
            .max()
            .unwrap_or(0);
        self.textures = tmu.textures;
        while self.layers < used.min(self.max_layers) {
            self.grow(gl);
        }
        self.textures.retain(|_, t| t.layer < self.layers);
        for t in self.textures.values_mut() {
            t.pending = Some((0, t.h - 1));
            // the replacements' array is new: found again at the next download
            t.hd = None;
        }
        self.downloads = tmu.downloads;
        self.palette = tmu.palette;
        self.palette_stamp = tmu.palette_stamp;
    }

    fn grow(&mut self, gl: &glow::Context) {
        self.flush(gl);
        let n = (self.layers * 2).min(self.max_layers);
        log!("glide: texture array grows to {n} layers");
        unsafe {
            gl.delete_texture(self.array);
            gl.delete_texture(self.alpha);
            self.array = layer_array(gl, glow::RGBA8, n);
            self.alpha = layer_array(gl, glow::RG8, n);
        }
        self.layers = n;
        // the filter is set on the new arrays at the next draw
        self.aniso = 0.0;
        for t in self.textures.values_mut() {
            t.pending = Some((0, t.h - 1));
        }
    }

    /// Upload the rows of the texture at `addr` downloaded since its last upload into its
    /// layer, what was batched before drawn first (with the old texels).
    fn commit(&mut self, gl: &glow::Context, addr: u32) {
        let Some(t) = self.textures.get_mut(&addr) else {
            return;
        };
        let Some((r0, r1)) = t.pending else { return };
        if !self.batch.is_empty() {
            self.flush(gl);
        }
        let t = self.textures.get_mut(&addr).unwrap();
        t.pending = None;
        let (w, h, layer) = (t.w as usize, t.h as usize, t.layer);
        let rows = r0 as usize * w..(r1 as usize + 1) * w;
        unsafe {
            for (tex, format, px) in [
                (
                    self.array,
                    glow::RGBA,
                    &t.staged[rows.start * 4..rows.end * 4],
                ),
                (
                    self.alpha,
                    glow::RG,
                    &t.staged_alpha[rows.start * 2..rows.end * 2],
                ),
            ] {
                gl.bind_texture(glow::TEXTURE_2D_ARRAY, Some(tex));
                gl.tex_sub_image_3d(
                    glow::TEXTURE_2D_ARRAY,
                    0,
                    0,
                    r0 as i32,
                    layer as i32,
                    w as i32,
                    (r1 - r0 + 1) as i32,
                    1,
                    format,
                    glow::UNSIGNED_BYTE,
                    glow::PixelUnpackData::Slice(Some(px)),
                );
            }
            // its mipmaps, from the whole texture (the GPU's generate_mipmap would build every
            // layer's: with hundreds of textures downloaded at a mission's start that took the
            // driver down)
            for (tex, format, ch, px) in [
                (self.array, glow::RGBA, 4, &t.staged),
                (self.alpha, glow::RG, 2, &t.staged_alpha),
            ] {
                gl.bind_texture(glow::TEXTURE_2D_ARRAY, Some(tex));
                let (mut px, mut lw, mut lh) = (px[..w * h * ch].to_vec(), w, h);
                for level in 1..LEVELS {
                    if lw == 1 && lh == 1 {
                        break;
                    }
                    (px, lw, lh) = half(&px, lw, lh, ch);
                    gl.tex_sub_image_3d(
                        glow::TEXTURE_2D_ARRAY,
                        level,
                        0,
                        0,
                        layer as i32,
                        lw as i32,
                        lh as i32,
                        1,
                        format,
                        glow::UNSIGNED_BYTE,
                        glow::PixelUnpackData::Slice(Some(&px)),
                    );
                }
            }
        }
    }

    /// After a download of rows `r0..=r1` (known by `key`) into the texture at `addr`: its
    /// replacement into the replacements' layer, or the original scaled up when other parts of
    /// the page are replaced. A whole page without a replacement gives its layer up.
    fn replace(
        &mut self,
        gl: &glow::Context,
        addr: u32,
        key: u64,
        rows: (u32, u32),
        original: &[u8],
    ) {
        if self.hd.is_none() {
            return;
        }
        let fbos = self.local(gl).copy;
        let Some(hd) = &mut self.hd else { return };
        let t = &self.textures[&addr];
        let (layer, w, h) = (t.layer, t.w, t.h);
        let img = super::hd::find(key, w, rows.1 - rows.0 + 1, original);
        let whole = rows == (0, h - 1);
        let hd_layer = match (t.hd, &img) {
            (Some(l), Some(_)) => l,
            (Some(l), None) if !whole => l,
            (Some(_), None) => {
                self.textures.get_mut(&addr).unwrap().hd = None;
                return;
            }
            (None, None) => return,
            (None, Some(_)) => {
                // a free layer, or the one of the texture downloaded longest ago
                let l = (0..HD_LAYERS)
                    .find(|l| self.textures.values().all(|t| t.hd != Some(*l)))
                    .unwrap_or_else(|| {
                        let t = self
                            .textures
                            .values_mut()
                            .filter(|t| t.hd.is_some())
                            .min_by_key(|t| t.stamp)
                            .unwrap();
                        t.hd.take().unwrap()
                    });
                self.textures.get_mut(&addr).unwrap().hd = Some(l);
                // the rest of the page as it is
                if !whole {
                    hd.scale_up(gl, fbos, self.array, layer, l, w, (0, h - 1));
                }
                l
            }
        };
        match img {
            Some(img) => hd.put(gl, hd_layer, rows.0, &img),
            None => hd.scale_up(gl, fbos, self.array, layer, hd_layer, w, rows),
        }
    }
}

// ---- the Glide functions ---------------------------------------------------------------------

fn ret1(_: &mut Cpu) -> u32 {
    1
}
fn ret0(_: &mut Cpu) -> u32 {
    0
}

fn sst_query_boards(c: &mut Cpu) -> u32 {
    mem().wr32(arg(c, 0), 1);
    1
}

fn sst_query_hardware(c: &mut Cpu) -> u32 {
    let p = arg(c, 0);
    let m = mem();
    m.slice(p, 0x40).fill(0);
    // one Voodoo with 6 MB frame buffer memory (the game offers up to 1280x960 for it)
    for (off, v) in [
        (0, 1),
        (4, 0),
        (8, 6),
        (0xc, 2),
        (0x10, 1),
        (0x14, 0),
        (0x18, 1),
        (0x1c, TMU_RAM >> 20),
    ] {
        m.wr32(p + off, v);
    }
    1
}

/// grSstWinOpen's colour format (GR_COLORFORMAT_*): how the game gives colour values.
static COLOR_FORMAT: AtomicU32 = AtomicU32::new(0);

/// A colour value of the game (grConstantColorValue, grBufferClear, grFogColorValue,
/// grChromakeyValue) as ARGB, from the colour format grSstWinOpen took: 0 ARGB, 1 ABGR,
/// 2 RGBA, 3 BGRA. Test Drive 4 opens ABGR: read as ARGB, red and blue were swapped.
fn argb(v: u32) -> u32 {
    match COLOR_FORMAT.load(Ordering::Relaxed) {
        1 => v & 0xff00_ff00 | (v & 0xff) << 16 | (v >> 16 & 0xff),
        2 => v.rotate_right(8),
        3 => v.swap_bytes(),
        _ => v,
    }
}

fn sst_win_open(c: &mut Cpu) -> u32 {
    let res = arg(c, 1);
    COLOR_FORMAT.store(arg(c, 3) & 3, Ordering::Relaxed);
    let (w, h) = match res {
        0 => (320, 200),
        1 => (320, 240),
        2 => (400, 256),
        3 => (512, 384),
        4 => (640, 200),
        5 => (640, 350),
        6 => (640, 400),
        7 => (640, 480),
        8 => (800, 600),
        9 => (960, 720),
        0xa => (856, 480),
        0xb => (512, 256),
        0xc => (1024, 768),
        0xd => (1280, 1024),
        0xe => (1600, 1200),
        _ => (640, 480),
    };
    log!("glide: grSstWinOpen {w}x{h}");
    super::window::set_screen(Some((w, h)));
    if !super::window::gl_here() {
        return 0;
    }
    let mut g = super::window::with_gl(|gl| {
        let mut g = Glide::open(gl, w, h);
        let fbo = g.color_fbo(gl);
        unsafe {
            gl.bind_framebuffer(glow::FRAMEBUFFER, Some(fbo));
            gl.clear_color(0.0, 0.0, 0.0, 1.0);
            gl.clear(glow::COLOR_BUFFER_BIT);
        }
        g
    });
    let mut glide = GLIDE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(g) = &mut g {
        let (ww, wh) = super::display::render_size();
        let a = aspect(Some(ww as f32 / wh.max(1) as f32));
        // opened again without grSstWinClose: the old screen's TMU memory
        let tmu = match glide.as_mut() {
            Some(old) => Some(old.take_tmu()),
            None => TMU.lock().unwrap_or_else(|e| e.into_inner()).take(),
        };
        super::window::with_gl(|gl| {
            g.resize(gl, a, wh);
            if let Some(tmu) = tmu {
                g.restore_tmu(gl, tmu);
            }
        });
    }
    let ok = g.is_some();
    *glide = g;
    ok as u32
}

fn sst_win_close(_: &mut Cpu) -> u32 {
    super::window::set_screen(None);
    with(|g, gl| unsafe {
        // this thread's objects; other threads' are left (their contexts are not current here)
        if let Some(l) = g.locals.remove(&thread_id()) {
            l.delete(gl);
        }
        if let Some((rb, _, _, depth)) = g.ms.take() {
            gl.delete_renderbuffer(rb);
            gl.delete_renderbuffer(depth);
        }
        gl.delete_renderbuffer(g.depth_rb);
        gl.delete_program(g.blit.0);
        if let Some(mut b) = g.bloom.take() {
            b.delete(gl);
        }
        if let Some(mut s) = g.smooth.take() {
            s.delete(gl);
        }
        if let Some(mut f) = g.fill.take() {
            f.delete(gl);
        }
        gl.delete_texture(g.blit.1);
        gl.delete_texture(g.color);
        gl.delete_texture(g.glow_mask);
        gl.delete_texture(g.cover_mask);
        for m in [g.ms_glow.take(), g.ms_cover.take()].into_iter().flatten() {
            gl.delete_renderbuffer(m);
        }
        gl.delete_texture(g.array);
        gl.delete_texture(g.alpha);
        *TMU.lock().unwrap_or_else(|e| e.into_inner()) = Some(g.take_tmu());
    });
    *GLIDE.lock().unwrap_or_else(|e| e.into_inner()) = None;
    aspect(None);
    1
}

/// Drawing left out (`set_discard`).
static DISCARD: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Leave out the game's drawing (clears, primitives, linear frame buffer writes, the swap)
/// while its state and textures still go on as it sets them: a logic frame whose picture is
/// drawn again afterwards (pictures between logic frames, GUIDE 8b).
pub fn set_discard(on: bool) {
    DISCARD.store(on, Ordering::Relaxed);
}

fn discarding() -> bool {
    DISCARD.load(Ordering::Relaxed)
}

fn buffer_clear(c: &mut Cpu) -> u32 {
    if discarding() {
        return 0;
    }
    let (color, depth) = (argb(arg(c, 0)), arg(c, 2) & 0xffff);
    with(|g, gl| {
        g.flush(gl);
        let fbo = g.draw_fbo(gl);
        let s = g.state;
        unsafe {
            gl.bind_framebuffer(glow::FRAMEBUFFER, Some(fbo));
            g.scissor(gl, s.clip);
            let ch = |sh: u32| (color >> sh & 0xff) as f32 / 255.0;
            gl.clear_color(ch(16), ch(8), ch(0), 1.0);
            gl.color_mask(
                s.color_mask.0,
                s.color_mask.0,
                s.color_mask.0,
                s.color_mask.1,
            );
            let mut bits = glow::COLOR_BUFFER_BIT;
            // the depth buffer when it is on and written: z as it is, w turned round (0xffff
            // the farthest)
            if s.depth_mode != 0 && s.depth_mask {
                let d = depth as f32 / 65535.0;
                gl.clear_depth_f32(if matches!(s.depth_mode, 2 | 4) {
                    1.0 - d
                } else {
                    d
                });
                gl.depth_mask(true);
                bits |= glow::DEPTH_BUFFER_BIT;
            }
            // the stencil of `State::once`: every pixel free again
            gl.stencil_mask(0xff);
            gl.clear_stencil(0);
            bits |= glow::STENCIL_BUFFER_BIT;
            gl.clear(bits);
            gl.color_mask(true, true, true, true);
            // the masks where the colour was cleared (their draw buffers set: after a flush
            // only the colour's is)
            if s.color_mask.0 {
                gl.draw_buffers(&[
                    glow::COLOR_ATTACHMENT0,
                    glow::COLOR_ATTACHMENT1,
                    glow::COLOR_ATTACHMENT2,
                ]);
                gl.clear_buffer_f32_slice(glow::COLOR, 1, &[0.0; 4]);
                gl.clear_buffer_f32_slice(glow::COLOR, 2, &[0.0; 4]);
                gl.draw_buffers(&[glow::COLOR_ATTACHMENT0]);
            }
            gl.disable(glow::SCISSOR_TEST);
        }
    });
    0
}

fn cull_mode(c: &mut Cpu) -> u32 {
    let mode = arg(c, 0);
    with(|g, _| g.cull = mode);
    0
}

/// grSstOrigin(GR_ORIGIN_UPPER_LEFT 0, LOWER_LEFT 1).
fn sst_origin(c: &mut Cpu) -> u32 {
    let lower = arg(c, 0) == 1;
    with(|g, _| g.lower_left = lower);
    0
}

fn depth_buffer_mode(c: &mut Cpu) -> u32 {
    let v = arg(c, 0);
    with(|g, gl| g.set(gl, |s| s.depth_mode = v));
    0
}

fn depth_buffer_function(c: &mut Cpu) -> u32 {
    let v = arg(c, 0);
    with(|g, gl| g.set(gl, |s| s.depth_func = v));
    0
}

fn depth_mask(c: &mut Cpu) -> u32 {
    let v = arg(c, 0) != 0;
    with(|g, gl| g.set(gl, |s| s.depth_mask = v));
    0
}

fn depth_bias_level(c: &mut Cpu) -> u32 {
    let v = arg(c, 0) as i16 as i32;
    with(|g, _| g.depth_bias = v);
    0
}

fn fog_mode(c: &mut Cpu) -> u32 {
    let v = arg(c, 0);
    if v & 0xff > 2 {
        log!("warn: grFogMode({v:#x}): only iterated alpha and table fog are done");
    }
    with(|g, gl| g.set(gl, |s| s.fog = v));
    0
}

fn fog_color_value(c: &mut Cpu) -> u32 {
    let v = argb(arg(c, 0));
    with(|g, gl| g.set(gl, |s| s.fog_color = v));
    0
}

/// grFogTable(GrFog_t table[64]): the fog factor for each w (see the fragment shader).
fn fog_table(c: &mut Cpu) -> u32 {
    let mut t = [0u8; 64];
    t.copy_from_slice(mem().slice(arg(c, 0), 64));
    with(|g, gl| g.set(gl, |s| s.fog_table = t));
    0
}

fn color_mask(c: &mut Cpu) -> u32 {
    let v = (arg(c, 0) != 0, arg(c, 1) != 0);
    with(|g, gl| g.set(gl, |s| s.color_mask = v));
    0
}

/// grGlideGetState(GrState*): our state, kept by the address of the game's GrState.
fn glide_get_state(c: &mut Cpu) -> u32 {
    let p = arg(c, 0);
    with(|g, _| {
        let s = Saved {
            state: g.state,
            cc: g.cc,
            ac: g.ac,
            constant: g.constant,
            depth_bias: g.depth_bias,
            tex: g.tex,
            tex_alpha_zero: g.tex_alpha_zero,
            alpha_test: g.alpha_test,
            cull: g.cull,
            lower_left: g.lower_left,
        };
        g.saved.insert(p, s);
    });
    0
}

fn glide_set_state(c: &mut Cpu) -> u32 {
    let p = arg(c, 0);
    with(|g, gl| {
        let Some(s) = g.saved.get(&p).copied() else {
            return;
        };
        g.set(gl, |st| *st = s.state);
        (
            g.cc,
            g.ac,
            g.constant,
            g.depth_bias,
            g.tex,
            g.tex_alpha_zero,
            g.alpha_test,
            g.cull,
            g.lower_left,
        ) = (
            s.cc,
            s.ac,
            s.constant,
            s.depth_bias,
            s.tex,
            s.tex_alpha_zero,
            s.alpha_test,
            s.cull,
            s.lower_left,
        );
    });
    0
}

/// grLfbLock(type, buffer, write mode, origin, pixel pipeline, GrLfbInfo*): type bit 0 is
/// write. GrLfbInfo: size, pointer, stride, write mode, origin.
fn lfb_lock(c: &mut Cpu) -> u32 {
    let (ty, buffer, mode, origin, info) = (arg(c, 0), arg(c, 1), arg(c, 2), arg(c, 3), arg(c, 5));
    let write = ty & 1 != 0;
    if write && buffer == 2 {
        log!("warn: grLfbLock: writing the depth buffer not supported");
    }
    let mode = if mode == 0xff { 0 } else { mode };
    if write && mode > 2 {
        log!("warn: grLfbLock write mode {mode:#x} not supported");
    }
    let lower = origin == 1;
    let Some(buf) = with(|g, gl| g.lfb_lock(gl, write, buffer, mode, lower)) else {
        return 0;
    };
    let m = mem();
    m.wr32(info + 4, buf);
    m.wr32(info + 8, LFB_STRIDE);
    m.wr32(info + 12, mode);
    m.wr32(info + 16, origin);
    1
}

fn lfb_unlock(_: &mut Cpu) -> u32 {
    with(|g, gl| g.lfb_unlock(gl));
    1
}

/// grLfbWriteRegion(buffer, x, y, source format, w, h, stride, data): source formats 565 (0),
/// 555 (1), 1555 (2), 888 (4), 8888 (5).
fn lfb_write_region(c: &mut Cpu) -> u32 {
    if discarding() {
        return 1;
    }
    let (x, y, fmt, w, h, stride, data) = (
        arg(c, 1),
        arg(c, 2),
        arg(c, 3),
        arg(c, 4),
        arg(c, 5),
        arg(c, 6),
        arg(c, 7),
    );
    let m = mem();
    let mut rgba = Vec::with_capacity((w * h * 4) as usize);
    for r in 0..h {
        let row = data + r * stride;
        for k in 0..w {
            rgba.extend(match fmt {
                0..=2 => pixel16(m.rd16(row + 2 * k), fmt),
                4 | 5 => {
                    let v = m.rd32(row + 4 * k);
                    [(v >> 16) as u8, (v >> 8) as u8, v as u8, 255]
                }
                _ => [255, 0, 255, 255],
            });
        }
    }
    with(|g, gl| {
        let y = if g.lower_left {
            g.res.1 as i32 - (y + h) as i32
        } else {
            y as i32
        };
        let rgba = if g.lower_left {
            rgba.chunks((w * 4) as usize)
                .rev()
                .flatten()
                .copied()
                .collect()
        } else {
            rgba
        };
        g.draw_pixels(gl, (x as i32, y), (w, h), &rgba);
    });
    1
}

/// grLfbReadRegion(buffer, x, y, w, h, stride, data): the picture so far as 565.
fn lfb_read_region(c: &mut Cpu) -> u32 {
    let (x, y, w, h, stride, data) = (
        arg(c, 1),
        arg(c, 2),
        arg(c, 3),
        arg(c, 4),
        arg(c, 5),
        arg(c, 6),
    );
    with(|g, gl| {
        let px = g.read_screen(gl);
        let (sw, sh) = g.res;
        let m = mem();
        for r in 0..h {
            let sy = if g.lower_left {
                sh.saturating_sub(1 + y + r)
            } else {
                y + r
            };
            for k in 0..w {
                let (sx, sy) = ((x + k).min(sw - 1), sy.min(sh - 1));
                m.wr16(
                    data + r * stride + 2 * k,
                    to_565(px[(sy * sw + sx) as usize]),
                );
            }
        }
    })
    .is_some() as u32
}

/// The depth buffer at `points` of the Glide screen (from the top left) as Glide's z-buffer
/// keeps it (a picture late with `GlideExt::late_depth`); None beside the screen or without
/// Glide. For a game's own test whether something is hidden (Motorhead: its lights' halos),
/// cheaper than locking the whole depth buffer.
pub fn depth_at(points: &[(i64, i64)]) -> Vec<Option<u16>> {
    with(|g, gl| g.depth_points(gl, points)).unwrap_or_else(|| vec![None; points.len()])
}

/// grDrawPolygonVertexList(n, GrVertex[n]): a convex polygon, as a fan of triangles.
fn draw_polygon_vertex_list(c: &mut Cpu) -> u32 {
    let (n, list) = (arg(c, 0), arg(c, 1));
    // GrVertex: x y z r g b ooz a oow, two TMUs' sow tow oow
    let v = |k: u32| list + 0x3c * k;
    with(|g, gl| {
        for k in 1..n.saturating_sub(1) {
            g.add(gl, glow::TRIANGLES, &[v(0), v(k), v(k + 1)]);
        }
    });
    0
}

/// A screen coordinate without the "snap" games add (x + 3 * 2^18, as the Glide SDK
/// recommends: the float's lowest bits are then the hardware's fixed point). The hardware
/// only reads those bits, so the added value is gone (Ultim@te Race).
fn unsnap(x: f32) -> f32 {
    const SNAP: f32 = (3 << 18) as f32;
    if x >= SNAP - 262_144.0 { x - SNAP } else { x }
}

/// grDrawPolygon(n, int ilist[n], GrVertex vlist[]): a convex polygon of the vertices the
/// indices name, as a fan of triangles. grDrawPlanarPolygon and grAADrawPolygon (the same
/// arguments) are drawn the same way.
fn draw_polygon(c: &mut Cpu) -> u32 {
    let (n, ilist, vlist) = (arg(c, 0), arg(c, 1), arg(c, 2));
    let m = mem();
    let v = |k: u32| vlist + 0x3c * m.rd32(ilist + 4 * k);
    with(|g, gl| {
        for k in 1..n.saturating_sub(1) {
            g.add(gl, glow::TRIANGLES, &[v(0), v(k), v(k + 1)]);
        }
    });
    0
}

/// guFogGenerateExp(GrFog_t table[64], float density): exponential fog, as the Glide SDK
/// makes it: 1 - e^(-density w), scaled so that the farthest entry is 255.
fn fog_generate_exp(c: &mut Cpu) -> u32 {
    let (p, density) = (arg(c, 0), f32::from_bits(arg(c, 1)) as f64);
    let w = |i: u32| 2f64.powi(3 + (i >> 2) as i32) / (8 - (i & 3)) as f64;
    let scale = 1.0 / (1.0 - (-density * w(63)).exp());
    let m = mem();
    for i in 0..64 {
        let f = ((1.0 - (-density * w(i)).exp()) * scale).clamp(0.0, 1.0);
        m.wr8(p + i, (f * 255.0) as u8);
    }
    0
}

fn buffer_swap(_: &mut Cpu) -> u32 {
    if discarding() {
        return 0;
    }
    super::sample::start();
    let shown = with(|g, gl| {
        g.flush(gl);
        g.resolve(gl);
        g.swaps += 1;
        (
            g.color,
            g.target,
            crate::game::game()
                .glide()
                .map_or(g.gamma, |x| x.gamma(g.gamma)),
        )
    });
    if let Some((tex, (w, h), gamma)) = shown {
        let t0 = std::time::Instant::now();
        if let Some(x) = crate::game::game().glide() {
            x.before_shown();
        }
        let t1 = std::time::Instant::now();
        super::window::show_texture(tex, w, h, gamma);
        let handed = t1.elapsed();
        super::stats::shown(t1 - t0, handed);
        super::picture_log::picture(t1 - t0, handed);
        // the next frame follows the window
        refit();
    }
    0
}

/// Size the frame about to be drawn anew (`GlideExt::aspect` gives another answer now): else it
/// keeps the size it got at the last swap. Only between frames.
pub fn refit() {
    let (ww, wh) = super::display::render_size();
    let a = aspect(Some(ww as f32 / wh.max(1) as f32));
    with(|g, gl| g.resize(gl, a, wh));
}

/// The coordinate space of the vertices that follow (None: screen pixels).
pub fn set_space(space: Option<(u32, u32)>) {
    with(|g, gl| {
        let s = space.unwrap_or(g.res);
        if s != g.space {
            g.flush(gl);
            g.space = s;
        }
    });
}

/// RGBA pixels (`w` x `h`, rows from the top) blended over the frame by their alpha, stretched
/// over `rect` (x, y from the top, width, height in the game's screen pixels of the current
/// view), cut to the screen's `rows` (from, to); beside the screen's columns too, where the
/// frame is wider (widescreen: a mark beyond the 4:3 middle).
pub fn draw_image(rect: [f32; 4], size: (u32, u32), rgba: &[u8], (r0, r1): (i32, i32)) {
    with(|g, gl| {
        let w = g.res.0 as i32;
        g.draw_image(gl, rect, size, rgba, [-4 * w, r0, 5 * w, r1], true);
    });
}

/// Triangles of a port's own (GrVertex at guest addresses, three each), drawn as grDrawTriangle
/// draws them: with the state the game set.
pub fn draw_triangles(verts: &[u32]) {
    with(|g, gl| {
        for t in verts.chunks_exact(3) {
            g.add(gl, glow::TRIANGLES, t);
        }
    });
}

/// Triangles of a port's own (GrVertex at guest addresses, three each) in their iterated
/// colour, blended over the picture by their iterated alpha: no texture, no chroma key, no
/// alpha test, depth tested as the game set it but not written (drawn over triangles of the
/// same depth, they show where those did). The game's state is put back after them.
pub fn draw_blended(verts: &[u32]) {
    with(|g, gl| {
        let (cc, ac, tex, test, zero) = (g.cc, g.ac, g.tex, g.alpha_test, g.tex_alpha_zero);
        let state = g.state;
        g.set(gl, |s| {
            s.blend = (1, 5);
            s.chroma = false;
            s.depth_mask = false;
        });
        // colour and alpha: LOCAL, NONE, LOCAL_ITERATED, OTHER_ITERATED
        (g.cc, g.ac) = ([1, 0, 0, 0, 0], [1, 0, 0, 0, 0]);
        (g.tex, g.alpha_test, g.tex_alpha_zero) = (None, (7, 0), false);
        for t in verts.chunks_exact(3) {
            g.add(gl, glow::TRIANGLES, t);
        }
        (g.cc, g.ac, g.tex, g.alpha_test, g.tex_alpha_zero) = (cc, ac, tex, test, zero);
        g.set(gl, |s| *s = state);
    });
}

/// The average colour (rgb 0..1) of the texture drawn with now (grTexSource), of its top
/// level as last downloaded; keyed texels left out.
pub fn texture_average() -> Option<[f32; 3]> {
    with(|g, _| {
        let t = g.textures.get_mut(&g.tex?)?;
        if t.average.is_none() {
            // premultiplied by the coverage: rgb * cover, cover
            let px = t.staged.get(..(t.w * t.h * 4) as usize)?;
            let mut sum = [0u64; 4];
            for p in px.chunks_exact(4) {
                for k in 0..4 {
                    sum[k] += p[k] as u64;
                }
            }
            t.average =
                (sum[3] > 0).then(|| std::array::from_fn(|k| sum[k] as f32 / sum[3] as f32));
        }
        t.average
    })
    .flatten()
}

/// How often the frame was made anew (a new size or aspect): it starts black, so what a game
/// drew only once (a HUD's panel) is gone and must be drawn again.
static TARGETS_MADE: AtomicU32 = AtomicU32::new(0);

/// A count that grows each time the frame is made anew (see `TARGETS_MADE`).
pub fn targets_made() -> u32 {
    TARGETS_MADE.load(Ordering::Relaxed)
}

/// Frame pixels per screen pixel of the game (the picture's height over the screen's).
pub fn frame_scale() -> f32 {
    with(|g, _| g.target.1 as f32 / g.res.1.max(1) as f32).unwrap_or(1.0)
}

/// The aspect of the frame being drawn (4/3 while Glide is closed).
pub fn frame_aspect() -> f32 {
    with(|g, _| g.target.0 as f32 / g.target.1.max(1) as f32).unwrap_or(4.0 / 3.0)
}

/// The rows (screen pixels from the top, from..to) the triangles that follow are cut to,
/// besides the clip window; `None`: the clip window's only. A game that cuts its 3D to a view
/// itself but lets some of it out (Recoil's particles: tested at their centre only) is kept in
/// it; the clears and images are not cut.
pub fn set_rows(rows: Option<(i32, i32)>) {
    with(|g, gl| {
        if rows != g.rows {
            g.flush(gl);
            g.rows = rows;
        }
    });
}

/// The 3D views are drawn (before the HUD): the glow over them (`bloom.rs`), when it is on,
/// inside the rows (screen pixels from the top, from..to), as wide as the view goes.
pub fn bloom(rows: (i32, i32)) {
    if !super::bloom::enabled() {
        return;
    }
    with(|g, gl| {
        g.flush(gl);
        let ([_, vy, _, vh], (cut0, cut1)) = g.view_rect();
        let th = g.target.1 as f32;
        let sy = vh / g.res.1 as f32;
        let y0 = (vy + rows.0 as f32 * sy).round().max(0.0);
        let y1 = (vy + rows.1 as f32 * sy).round().min(th);
        let (x0, x1) = (cut0.round(), cut1.round());
        if y1 <= y0 || x1 <= x0 {
            return;
        }
        let clip = [
            x0 as i32,
            (th - y1) as i32,
            (x1 - x0) as i32,
            (y1 - y0) as i32,
        ];
        let out = g.draw_fbo(gl);
        g.resolve_glow_mask(gl, clip);
        let (target, mask) = (g.target, g.glow_mask);
        g.bloom
            .get_or_insert_with(|| super::bloom::Bloom::new(gl))
            .run(gl, out, mask, target, clip);
    });
}

/// A 3D view is drawn (before the HUD): inside the clip window, the pixels no primitive
/// covered since the last clear take the colour around them (`fill.rs`).
pub fn fill_holes() {
    with(|g, gl| {
        g.flush(gl);
        if !g.per_buffer_blend {
            return;
        }
        let [x0, y0, x1, y1] = g.clip_box(g.state.clip);
        if x1 <= x0 || y1 <= y0 {
            return;
        }
        let th = g.target.1 as i32;
        let clip = [x0, th - y1, x1 - x0, y1 - y0];
        let out = g.draw_fbo(gl);
        g.resolve_mask(gl, 2, clip);
        let (target, mask) = (g.target, g.cover_mask);
        g.fill
            .get_or_insert_with(|| super::fill::Fill::new(gl))
            .run(gl, out, mask, target, clip);
    });
}

/// Whether a background of tiles is to be filtered as one picture (`smooth_tiles`): the textures
/// are filtered though the game does not ask for it.
pub fn filters_all() -> bool {
    FILTER.load(Ordering::Relaxed) != 0
        && crate::game::game().glide().is_some_and(|x| x.filter_all())
}

/// What follows is a background of tiles, drawn point sampled for `smooth_tiles` (or no longer).
pub fn tiles(on: bool) {
    with(|g, gl| {
        if g.tiles != on {
            g.flush(gl);
            g.tiles = on;
        }
    });
}

/// The background of tiles is drawn (nothing over it yet): filtered across the tiles' edges
/// (`smooth.rs`). Its texels are `texel` units of the vertices' space large, on a grid through
/// its origin; the picture is moved by `shift` (those units, less than a texel).
pub fn smooth_tiles(texel: f32, shift: (f32, f32)) {
    with(|g, gl| {
        g.flush(gl);
        let [x0, y0, x1, y1] = g.clip_box(g.state.clip);
        if x1 <= x0 || y1 <= y0 {
            return;
        }
        let th = g.target.1;
        let clip = [x0, th as i32 - y1, x1 - x0, y1 - y0];
        let ([vx, vy, vw, vh], _) = g.view_rect();
        let (kx, ky) = (vw / g.space.0 as f32, vh / g.space.1 as f32);
        // (GL counts y from the bottom)
        let grid = super::smooth::Grid {
            origin: (vx, th as f32 - vy - vh + (g.space.1 as f32 % texel) * ky),
            texel: (texel * kx, texel * ky),
            shift: (shift.0 * kx, -shift.1 * ky),
        };
        let out = g.draw_fbo(gl);
        let target = g.target;
        g.smooth
            .get_or_insert_with(|| super::smooth::Smooth::new(gl))
            .run(gl, out, target, clip, &grid);
    });
}

/// How a part of the HUD is placed in the frame (`hud_part`, `Glide::place_hud`).
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum HudPart {
    /// elements in the screen's corners (a dashboard), each triangle by itself; `edges`: at the
    /// frame's edges
    Corners { edges: bool },
    /// one element across the middle (a message), placed by its first triangle
    Middle,
}

#[derive(Clone, Copy)]
struct HudDraw {
    part: HudPart,
    scale: f32,
    /// the view before
    base: View,
    /// placed already (`Middle`)
    placed: bool,
}

/// With `Some((part, scale))`, what follows is drawn as that part of the HUD, `scale` times
/// larger (`Glide::place_hud`); only while the view is `Full` or `Hud`. `None`: the view as
/// before.
pub fn hud_part(part: Option<(HudPart, f32)>) {
    with(|g, gl| {
        if let Some(hud) = g.hud.take() {
            if g.view != hud.base {
                g.flush(gl);
                g.view = hud.base;
            }
        }
        if let Some((part, scale)) = part {
            if matches!(g.view, View::Full | View::Hud(_)) {
                g.hud = Some(HudDraw {
                    part,
                    scale,
                    base: g.view,
                    placed: false,
                });
            }
        }
    });
}

/// Where the vertices that follow go in the frame.
pub fn set_view(view: View) {
    with(|g, gl| {
        if view != g.view {
            g.flush(gl);
            g.view = view;
        }
    });
}

fn draw_triangle(c: &mut Cpu) -> u32 {
    let v = [arg(c, 0), arg(c, 1), arg(c, 2)];
    with(|g, gl| g.add(gl, glow::TRIANGLES, &v));
    0
}

fn draw_line(c: &mut Cpu) -> u32 {
    let v = [arg(c, 0), arg(c, 1)];
    with(|g, gl| g.add(gl, glow::TRIANGLES, &v));
    0
}

fn draw_point(c: &mut Cpu) -> u32 {
    let v = [arg(c, 0)];
    with(|g, gl| g.add(gl, glow::POINTS, &v));
    0
}

fn clip_window(c: &mut Cpu) -> u32 {
    let r = [
        arg(c, 0) as i32,
        arg(c, 1) as i32,
        arg(c, 2) as i32,
        arg(c, 3) as i32,
    ];
    with(|g, gl| {
        // kept from the top (with the origin at the lower left, y counts up)
        let h = g.res.1 as i32;
        let r = if g.lower_left {
            [r[0], h - r[3], r[2], h - r[1]]
        } else {
            r
        };
        g.set(gl, |s| s.clip = r)
    });
    0
}

fn combine(c: &Cpu) -> [u32; 5] {
    [arg(c, 0), arg(c, 1), arg(c, 2), arg(c, 3), arg(c, 4)]
}

fn color_combine(c: &mut Cpu) -> u32 {
    let v = combine(c);
    with(|g, _| g.cc = v);
    0
}

fn alpha_combine(c: &mut Cpu) -> u32 {
    let v = combine(c);
    with(|g, _| g.ac = v);
    0
}

fn tex_combine(c: &mut Cpu) -> u32 {
    // grTexCombine(tmu, rgb function, factor, alpha function, factor, rgb invert, alpha invert):
    // one TMU, so LOCAL passes the texture through and ZERO gives 0 (Recoil: rgb LOCAL, alpha
    // ZERO, for every texture). Other functions need a second TMU: taken as LOCAL.
    let (rgb, alpha) = (arg(c, 1), arg(c, 3));
    if rgb != 1 || alpha > 1 {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| log!("warn: grTexCombine({rgb}, {alpha}) taken as LOCAL"));
    }
    with(|g, _| g.tex_alpha_zero = alpha == 0);
    0
}

/// grTexCombineFunction(tmu, function), Glide 2's short form of grTexCombine: with one TMU
/// every function but ZERO (0) passes the texture through.
fn tex_combine_function(c: &mut Cpu) -> u32 {
    let f = arg(c, 1);
    if !matches!(f, 0 | 1) {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| log!("warn: grTexCombineFunction({f}) taken as DECAL"));
    }
    with(|g, _| g.tex_alpha_zero = f == 0);
    0
}

/// guColorCombineFunction(function), Glide 2: the grColorCombine it stands for (function,
/// factor, local, other, invert) as the Glide 2 SDK sets it. Combine functions: 0 zero,
/// 1 local, 3 scale other, 4 + local, 5 + local alpha, 6 - local, 7 blend; factors: 0 none,
/// 1 local, 3 local alpha, 4 texture alpha, 8 one; local: 0 iterated, 1 constant; other:
/// 0 iterated, 1 texture, 2 constant.
fn color_combine_function(c: &mut Cpu) -> u32 {
    let v = match arg(c, 0) {
        0 => [0, 0, 1, 2, 0],     // ZERO
        1 => [1, 0, 1, 2, 0],     // CCRGB
        2 | 3 => [1, 0, 0, 2, 0], // ITRGB, ITRGB_DELTA0
        4 => [3, 8, 1, 1, 0],     // DECAL_TEXTURE
        5 => [3, 1, 1, 1, 0],     // TEXTURE_TIMES_CCRGB
        6 | 7 => [3, 1, 0, 1, 0], // TEXTURE_TIMES_ITRGB (DELTA0)
        8 => [5, 1, 0, 1, 0],     // TEXTURE_TIMES_ITRGB_ADD_ALPHA
        9 => [3, 3, 1, 1, 0],     // TEXTURE_TIMES_ALPHA
        10 => [4, 3, 0, 1, 0],    // TEXTURE_TIMES_ALPHA_ADD_ITRGB
        11 => [4, 8, 0, 1, 0],    // TEXTURE_ADD_ITRGB
        12 => [6, 8, 0, 1, 0],    // TEXTURE_SUB_ITRGB
        13 => [7, 4, 0, 2, 0],    // CCRGB_BLEND_ITRGB_ON_TEXALPHA
        14 => [4, 3, 0, 1, 0],    // DIFF_SPEC_A
        15 => [5, 1, 0, 1, 0],    // DIFF_SPEC_B
        _ => [0, 0, 1, 2, 1],     // ONE: zero, inverted
    };
    with(|g, _| g.cc = v);
    0
}

/// guAlphaSource(source), Glide 2: the grAlphaCombine it stands for (function, factor, local,
/// other, invert) as the Glide 2 SDK sets it.
fn alpha_source(c: &mut Cpu) -> u32 {
    let v = match arg(c, 0) {
        // constant colour's alpha: LOCAL, NONE, LOCAL_CONSTANT, OTHER_NONE
        0 => [1, 0, 1, 2, 0],
        // iterated alpha: LOCAL, NONE, LOCAL_ITERATED, OTHER_NONE
        1 => [1, 0, 0, 2, 0],
        // texture alpha: SCALE_OTHER, ONE, LOCAL_NONE, OTHER_TEXTURE
        2 => [3, 8, 1, 1, 0],
        // texture alpha times iterated alpha: SCALE_OTHER, LOCAL, LOCAL_ITERATED, OTHER_TEXTURE
        _ => [3, 1, 0, 1, 0],
    };
    with(|g, _| g.ac = v);
    0
}

fn constant_color(c: &mut Cpu) -> u32 {
    let v = argb(arg(c, 0));
    with(|g, _| g.constant = v);
    0
}

fn alpha_blend(c: &mut Cpu) -> u32 {
    let b = (arg(c, 0), arg(c, 1));
    with(|g, gl| g.set(gl, |s| s.blend = b));
    0
}

/// grAlphaTestFunction: no flush, the vertices carry it.
fn alpha_test_function(c: &mut Cpu) -> u32 {
    let f = arg(c, 0) & 7;
    with(|g, _| g.alpha_test.0 = f);
    0
}

fn alpha_test_reference(c: &mut Cpu) -> u32 {
    let v = arg(c, 0) & 0xff;
    with(|g, _| g.alpha_test.1 = v);
    0
}

fn chromakey_mode(c: &mut Cpu) -> u32 {
    let on = arg(c, 0) != 0;
    with(|g, gl| g.set(gl, |s| s.chroma = on));
    0
}

/// grAlphaControlsITRGBLighting(FxBool): with TRUE the alpha's sign would pick constant or
/// iterated color as the lighting. FALSE is Glide's default (POD only passes FALSE).
fn alpha_controls_itrgb_lighting(c: &mut Cpu) -> u32 {
    if arg(c, 0) != 0 {
        log!("warn: grAlphaControlsITRGBLighting(TRUE) is not done");
    }
    0
}

fn chromakey_value(c: &mut Cpu) -> u32 {
    let k = argb(arg(c, 0));
    with(|g, gl| g.set(gl, |s| s.key = k));
    0
}

fn tex_filter_mode(c: &mut Cpu) -> u32 {
    let linear = arg(c, 2) != 0;
    with(|g, gl| g.set(gl, |s| s.linear = linear));
    0
}

fn tex_clamp_mode(c: &mut Cpu) -> u32 {
    let cl = (arg(c, 1) != 0, arg(c, 2) != 0);
    with(|g, gl| g.set(gl, |s| s.clamp = cl));
    0
}

fn gamma_value(c: &mut Cpu) -> u32 {
    set_gamma(f32_arg(c, 0));
    0
}

/// grGammaCorrectionValue; Preferences' OK too (the game sets it only when Glide starts).
pub fn set_gamma(v: f32) {
    with(|g, _| g.gamma = if v > 0.0 { v } else { 1.0 });
}

fn tex_min_address(_: &mut Cpu) -> u32 {
    0
}

fn tex_max_address(_: &mut Cpu) -> u32 {
    // the last start address a 256x256 16-bit texture fits at
    TMU_RAM - 0x2_0000
}

/// GrTexInfo: smallLod, largeLod, aspect, format, data
fn tex_info(p: u32) -> (u32, u32, u32, u32, u32) {
    let m = mem();
    (
        m.rd32(p),
        m.rd32(p + 4),
        m.rd32(p + 8),
        m.rd32(p + 12),
        m.rd32(p + 16),
    )
}

fn tex_mem_required(info: (u32, u32, u32, u32, u32)) -> u32 {
    let (small, large, aspect, format, _) = info;
    (large..=small.max(large))
        .map(|l| {
            let (w, h) = lod_size(l, aspect);
            w * h * bytes_per_texel(format)
        })
        .sum::<u32>()
        .next_multiple_of(8)
}

fn tex_texture_mem_required(c: &mut Cpu) -> u32 {
    tex_mem_required(tex_info(arg(c, 1)))
}

fn tex_calc_mem_required(c: &mut Cpu) -> u32 {
    tex_mem_required((arg(c, 0), arg(c, 1), arg(c, 2), arg(c, 3), 0))
}

fn tex_download_mipmap(c: &mut Cpu) -> u32 {
    let (addr, info) = (arg(c, 1), tex_info(arg(c, 3)));
    let (_, large, aspect, format, data) = info;
    with(|g, gl| g.download(gl, addr, large, aspect, format, data, None));
    0
}

fn tex_download_mipmap_level(c: &mut Cpu) -> u32 {
    let (addr, this, large, aspect, format, data) = (
        arg(c, 1),
        arg(c, 2),
        arg(c, 3),
        arg(c, 4),
        arg(c, 5),
        arg(c, 7),
    );
    if this == large {
        with(|g, gl| g.download(gl, addr, this, aspect, format, data, None));
    }
    0
}

fn tex_download_mipmap_level_partial(c: &mut Cpu) -> u32 {
    let (addr, this, large, aspect, format, data, r0, r1) = (
        arg(c, 1),
        arg(c, 2),
        arg(c, 3),
        arg(c, 4),
        arg(c, 5),
        arg(c, 7),
        arg(c, 8),
        arg(c, 9),
    );
    if this == large {
        // `data` points at the first row downloaded
        with(|g, gl| g.download(gl, addr, this, aspect, format, data, Some((r0, r1))));
    }
    0
}

/// grTexDownloadTable(tmu, type, data): an NCC table (GR_TEXTABLE_NCC0, NCC1: a GuNccTable)
/// or the palette (GR_TEXTABLE_PALETTE, 2: 256 0RGB entries).
fn tex_download_table(c: &mut Cpu) -> u32 {
    table(arg(c, 1), arg(c, 2), 0, 255);
    0
}

/// grTexDownloadTablePartial(tmu, type, data, start, end): entries start..=end of the table at
/// data.
fn tex_download_table_partial(c: &mut Cpu) -> u32 {
    table(arg(c, 1), arg(c, 2), arg(c, 3), arg(c, 4));
    0
}

fn table(ty: u32, data: u32, start: u32, end: u32) {
    if ty < 2 {
        let colours = ncc_colours(data);
        with(|g, _| {
            let k = ty as usize;
            if g.ncc[k] != colours {
                g.ncc_stamp[k] = palette_hash(&colours);
                g.ncc[k] = colours;
            }
        });
        return;
    }
    if ty != 2 {
        log!("warn: grTexDownloadTable type {ty} not known");
        return;
    }
    let m = mem();
    with(|g, _| {
        let mut changed = false;
        for i in start..=end.min(255) {
            let v = m.rd32(data + 4 * i) & 0xff_ffff;
            changed |= g.palette[i as usize] != v;
            g.palette[i as usize] = v;
        }
        if changed {
            g.palette_stamp = palette_hash(&g.palette);
        }
    });
}

/// A GuNccTable (yRGB[16] bytes, iRGB[4][3] and qRGB[4][3] 9-bit signed) as the 0RGB
/// colour of each YIQ texel: Y from bits 7..4, I from 3..2, Q from 1..0, each channel
/// y + i + q clamped to 0..255.
fn ncc_colours(p: u32) -> Vec<u32> {
    let m = mem();
    let y: Vec<i32> = (0..16).map(|k| m.rd8(p + k) as i32).collect();
    // 9-bit signed values (0x1fd is -3), not extended to 16 bits
    let iq = |at: u32, k: u32, ch: u32| {
        let v = (m.rd16(p + at + 6 * k + 2 * ch) & 0x1ff) as i32;
        if v & 0x100 != 0 { v - 0x200 } else { v }
    };
    (0..256u32)
        .map(|t| {
            let (yy, i, q) = (y[(t >> 4) as usize], t >> 2 & 3, t & 3);
            (0..3).fold(0, |c, ch| {
                let v = (yy + iq(16, i, ch) + iq(40, q, ch)).clamp(0, 255) as u32;
                c << 8 | v
            })
        })
        .collect()
}

/// grTexNCCTable(tmu, table): which NCC table YIQ textures read (0 or 1).
fn tex_ncc_table(c: &mut Cpu) -> u32 {
    let k = (arg(c, 1) & 1) as usize;
    with(|g, _| g.ncc_sel = k);
    0
}

/// A palette's contents as a number (FNV-1a; never 0, a texture's "converted with none").
/// Not a count of changes: a game that switches between palettes (Motorhead: A, B, A...) would
/// have every texture converted and uploaded again at each switch, ~60% of its time in a race.
fn palette_hash(p: &[u32]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &v in p {
        for b in v.to_le_bytes() {
            h = (h ^ b as u64).wrapping_mul(0x100_0000_01b3);
        }
    }
    h | 1
}

/// grGlideGetVersion(char[80]): the version of the Glide 2 the game expects.
fn glide_get_version(c: &mut Cpu) -> u32 {
    super::put_cstr(arg(c, 0), "2.43", 80);
    0
}

fn tex_source(c: &mut Cpu) -> u32 {
    let addr = arg(c, 1);
    with(|g, _| g.tex = Some(addr));
    0
}

fn sst_screen_width(c: &mut Cpu) -> u32 {
    let w = with(|g, _| g.res.0).unwrap_or(640);
    c.r[EDX] = 0;
    w
}

/// grSstVRetraceOn: whether the screen is in its vertical retrace, on a 60 Hz clock of our
/// own (the first millisecond of each period). Games wait for it in a loop to pace themselves
/// (Test Drive 4 waits 64 retraces on its title screens).
fn sst_vretrace_on(_: &mut Cpu) -> u32 {
    use std::sync::OnceLock;
    use std::time::Instant;
    static START: OnceLock<Instant> = OnceLock::new();
    let us = START.get_or_init(Instant::now).elapsed().as_micros() as u64;
    (us % 16_667 < 1_000) as u32
}

fn sst_screen_height(_: &mut Cpu) -> u32 {
    with(|g, _| g.res.1).unwrap_or(480)
}

/// The Glide functions we implement; anything else the game asks for gets `not_implemented`.
const FUNCTIONS: &[(&str, fn(&mut Cpu) -> u32)] = &[
    ("grGlideInit", ret0),
    ("grGlideShutdown", ret0),
    ("grSstQueryBoards", sst_query_boards),
    ("grSstQueryHardware", sst_query_hardware),
    ("grSstSelect", ret0),
    ("grSstWinOpen", sst_win_open),
    ("grSstWinClose", sst_win_close),
    ("grSstIdle", ret0),
    ("grSstControl", ret1),
    ("grSstScreenWidth", sst_screen_width),
    ("grSstScreenHeight", sst_screen_height),
    ("grSstVRetraceOn", sst_vretrace_on),
    ("grErrorSetCallback", ret0),
    ("grBufferClear", buffer_clear),
    ("grBufferSwap", buffer_swap),
    ("grDrawTriangle", draw_triangle),
    ("grDrawPolygon", draw_polygon),
    ("grDrawPlanarPolygon", draw_polygon),
    ("grAADrawPolygon", draw_polygon),
    ("guFogGenerateExp", fog_generate_exp),
    // hints about the vertices (GR_HINT_STWHINT), the detail texture and the LOD bias: the
    // picture does not need them
    ("grHints", ret0),
    ("grTexDetailControl", ret0),
    ("grTexLodBiasValue", ret0),
    ("guDrawTriangleWithClip", draw_triangle),
    ("grDrawLine", draw_line),
    ("grDrawPoint", draw_point),
    ("grClipWindow", clip_window),
    ("grColorCombine", color_combine),
    ("grAlphaCombine", alpha_combine),
    ("grTexCombine", tex_combine),
    ("grTexCombineFunction", tex_combine_function),
    ("guAlphaSource", alpha_source),
    ("guColorCombineFunction", color_combine_function),
    ("guTexCombineFunction", tex_combine_function),
    ("grConstantColorValue", constant_color),
    ("grAlphaBlendFunction", alpha_blend),
    ("grAlphaTestFunction", alpha_test_function),
    ("grAlphaTestReferenceValue", alpha_test_reference),
    ("grChromakeyMode", chromakey_mode),
    ("grChromakeyValue", chromakey_value),
    (
        "grAlphaControlsITRGBLighting",
        alpha_controls_itrgb_lighting,
    ),
    ("grTexFilterMode", tex_filter_mode),
    ("grTexClampMode", tex_clamp_mode),
    ("grTexMipMapMode", ret0),
    ("grDepthBufferMode", depth_buffer_mode),
    ("grDepthBufferFunction", depth_buffer_function),
    ("grDepthMask", depth_mask),
    ("grDepthBiasLevel", depth_bias_level),
    ("grCullMode", cull_mode),
    ("grSstOrigin", sst_origin),
    ("grFogMode", fog_mode),
    ("grFogColorValue", fog_color_value),
    ("grFogTable", fog_table),
    ("grColorMask", color_mask),
    ("grRenderBuffer", ret0),
    ("grGlideGetState", glide_get_state),
    ("grGlideSetState", glide_set_state),
    ("grDrawPolygonVertexList", draw_polygon_vertex_list),
    ("grLfbLock", lfb_lock),
    ("grLfbUnlock", lfb_unlock),
    ("grLfbWriteRegion", lfb_write_region),
    ("grLfbReadRegion", lfb_read_region),
    ("grDitherMode", ret0),
    ("grGammaCorrectionValue", gamma_value),
    ("grTexMinAddress", tex_min_address),
    ("grTexMaxAddress", tex_max_address),
    ("grTexTextureMemRequired", tex_texture_mem_required),
    ("grTexCalcMemRequired", tex_calc_mem_required),
    ("grTexDownloadMipMap", tex_download_mipmap),
    ("grTexDownloadMipMapLevel", tex_download_mipmap_level),
    (
        "grTexDownloadMipMapLevelPartial",
        tex_download_mipmap_level_partial,
    ),
    ("grTexSource", tex_source),
    ("grTexDownloadTable", tex_download_table),
    ("grTexNCCTable", tex_ncc_table),
    ("grTexDownloadTablePartial", tex_download_table_partial),
    ("grGlideGetVersion", glide_get_version),
    // pictures are shown by the present thread: none waits in a queue
    ("grBufferNumPending", ret0),
];

/// A Glide function by its name, for a renderer drawn through this one (`sgl.rs`): it reads
/// its arguments from the guest stack as the game's calls do.
pub fn function(name: &str) -> Option<fn(&mut Cpu) -> u32> {
    FUNCTIONS.iter().find(|e| e.0 == name).map(|e| e.1)
}

/// GetProcAddress on glide2x.dll: a thunk for the name (`_grName@argbytes`).
pub fn proc_address(name: &str) -> u32 {
    let plain = name.trim_start_matches('_');
    let (base, bytes) = plain
        .split_once('@')
        .map_or((plain, 0), |(b, n)| (b, n.parse().unwrap_or(0)));
    let name = format!("glide2x!{base}");
    match FUNCTIONS.iter().find(|e| e.0 == base) {
        Some(&(_, f)) => thunk(&name, (bytes / 4) as i32, f),
        None => thunk_not_implemented(&name, (bytes / 4) as i32),
    }
}

#[cfg(test)]
mod tests {
    use super::half;

    #[test]
    fn half_averages_boxes() {
        // 2x2, one byte a pixel: one pixel, the average (rounded)
        assert_eq!(half(&[0, 10, 20, 31], 2, 2, 1), (vec![15], 1, 1));
        // 4x1: a side of 1 stays 1, pairs averaged
        assert_eq!(half(&[0, 2, 4, 8], 4, 1, 1), (vec![1, 6], 2, 1));
        // two bytes a pixel: each averaged on its own
        assert_eq!(
            half(&[0, 100, 2, 100, 4, 100, 6, 100], 2, 2, 2),
            (vec![3, 100], 1, 1)
        );
    }
}
