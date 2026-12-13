//! The PowerVR PCX1/PCX2 board (Series 1) on OpenGL: what `sgl.rs` hands it at
//! `sgltri_render`, drawn by the board's rules, without Glide in between. The rules come from
//! the sources Imagination published (github.com/powervr-graphics/PowerVR-Series1, MIT): the
//! driver (`dtri.c`, `dshade.c`, `dtex.c`, `dprocess.h`, `pkisp.c`, `txmops.c`) and the
//! hardware simulator (`simulat3/hwsabren.c`, `simulat3/texas.c`).
//!
//! Hidden surfaces (ISP): the board renders a whole frame at once; every pixel shows the
//! nearest opaque surface, whatever order they came in (depth = 1/w, nearer larger).
//! Translucent triangles come in passes, one for each `sgltri_triangles`/`sgltri_quads` call
//! (or each triangle with SGLTT_NEWPASSPERTRI), drawn after the opaque ones in the order they
//! came (or sorted with MINZ_SORT): in a pass a pixel takes only the pass's nearest surface in
//! front of the opaque ones, blended over what is there. Here: the opaque triangles with the
//! depth buffer. A pass whose triangles do not overlap on the screen (nearly all: one face, or
//! a quad as two triangles) is its own nearest surface wherever it is: drawn straight against
//! the opaque depth, and passes alike in a row in one draw (GL blends in their order). Any
//! other pass first into a copy of the opaque depth (its box only), its nearest depth
//! written, then its colour where the depth is that one, once a sample (stencil).
//!
//! Shading (TSP, `texas.c`): smooth shading is one 5-bit hue for the triangle times an
//! intensity interpolated over the screen (9 bits): the driver makes both from the corners'
//! colours (`sgl.rs`); flat shading an 8-bit colour. A texture's 16-bit texels (555, 4444)
//! come as the board expands them (5 bits << 3, 4 bits << 4); the texel colour times the
//! shading >> 8. Plus the highlight (5-bit colour << 3), clipped. Global fog (bFogOn): the
//! depth as the chip has it (1/w · fMinInvZ 0.01 · 2^31, `pkisp.c`/`dispml.asm`) shifted
//! right by u32FogDensity indexes 256 · 2^(-i/128) >> (i >> 7): the share of the fog colour
//! (`hwsabren.c` Fog). Translucency: 0 opaque..15, the texel's (4444) plus the triangle's,
//! at most 15; 15 draws nothing; the pixel is (frame · t + colour · (16 - t)) / 16. Vertex fog
//! is a plane of its own over the surface: the fog colour at translucency 15 - texel of a
//! 16-texel fog texture the corners index (`dtex.c`), interpolated with perspective.
//!
//! Textures repeat (the board has no clamping), bilinear when the context asks
//! (SGLTT_BILINEAR) else point sampled; mipmaps only for the map types that have them, the
//! level picked per pixel from the texture's compression (texels per pixel, by area), moved
//! by n32MipmapOffset (SGLTT_MIPMAPOFFSET) steps of the compression's exponent: half a level
//! each.
//!
//! Not the board's: the picture is drawn at the window's resolution with the port's
//! anti-aliasing, and kept at 8 bits a channel (the board wrote 16-bit pixels, dithered).

use super::gl::compile;
use super::log;
use glow::HasContext;
use std::collections::HashMap;
use std::sync::Mutex;

/// fMinInvZ: the driver's scale of 1/w into the chip's depth (INVZ_DEFAULT_SCALE_VALUE).
const MIN_INV_Z: f32 = 0.01;

/// 1/w into the depth buffer (32-bit float, nearer larger): HUD triangles come at 1/w ~6.
const DEPTH_SCALE: f32 = 1.0 / 16.0;

/// A corner as the board's TSP takes it, worked out per triangle by `sgl.rs` the way the
/// driver does: screen x y (device pixels), u/w v/w 1/w; the shading (`shade`: bytes r g b and
/// 1 for smooth shading, whose r g b are the triangle's 5-bit hue and `intensity` the corner's
/// intensity, else the flat 8-bit colour); the triangle's translucency (0 opaque..15), the
/// corner's vertex fog (the fog texture's texel 0..15, 15 no fog) and highlight (5-bit r g b).
#[derive(Clone, Copy, Default)]
#[repr(C)]
pub struct Vertex {
    pub x: f32,
    pub y: f32,
    pub uw: f32,
    pub vw: f32,
    pub inv_w: f32,
    pub intensity: f32,
    pub fog: f32,
    pub trans: f32,
    pub shade: [u8; 4],
    pub highlight: [u8; 4],
}

const STRIDE: i32 = std::mem::size_of::<Vertex>() as i32;

/// How a call's triangles are drawn (from its SGLCONTEXT).
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Look {
    pub texture: Option<i32>,
    pub vertex_fog: bool,
    /// global fog: its density register (None: off)
    pub fog: Option<u32>,
    /// the fog colour as the board keeps it (8 bits a channel)
    pub fog_colour: [u8; 3],
    pub bilinear: bool,
    /// n32MipmapOffset (0 without SGLTT_MIPMAPOFFSET)
    pub mip_offset: i32,
    pub cull: bool,
    pub depth_test: bool,
    pub translucent: bool,
}

/// A pass: a call's triangles (or one triangle's), `count` vertices from `first`.
#[derive(Clone, Copy)]
pub struct Draw {
    pub look: Look,
    pub first: usize,
    pub count: usize,
    /// translucent, its triangles not overlapping on the screen: the pass's nearest surface
    /// wherever it is (no hidden surfaces of its own to work out)
    pub simple: bool,
}

/// A frame as `sgltri_render` hands it over.
pub struct Frame {
    pub background: [f32; 3],
    pub vertices: Vec<Vertex>,
    pub draws: Vec<Draw>,
    /// translucent passes sorted by their nearest point (MINZ_SORT)
    pub sort: bool,
}

/// A texture's texels as the board expands them: square levels, largest first (one when the
/// map has no mipmaps), RGBA: colour (5 bits << 3 or 4 << 4) and the translucency << 4.
pub struct Texels {
    pub size: u32,
    pub levels: Vec<Vec<u8>>,
}

struct Target {
    /// the picture's size
    size: (u32, u32),
    samples: u32,
    /// shown: the resolved colour
    color: glow::Texture,
    /// drawn into: with MSAA a renderbuffer, else `color`
    ms_color: Option<glow::Renderbuffer>,
    /// the opaque depth, and the translucent passes' copy of it (depth and stencil)
    depth: glow::Renderbuffer,
    pass_depth: glow::Renderbuffer,
}

/// This thread's GL objects (contexts do not share framebuffers and vertex arrays).
struct Local {
    thread: std::thread::ThreadId,
    vao: glow::VertexArray,
    /// colour + opaque depth; colour + the passes' depth; the resolved colour
    main: glow::Framebuffer,
    pass: glow::Framebuffer,
    resolve: glow::Framebuffer,
    /// the target these were made for
    made: (u32, u32, u32),
}

struct Pvr {
    target: Option<Target>,
    local: Option<Local>,
    prog: glow::Program,
    vbo: glow::Buffer,
    /// GL textures by name, and whether they have mipmaps
    textures: HashMap<i32, (glow::Texture, bool)>,
    /// GL_MAX_SAMPLES
    max_samples: Option<u32>,
    /// the vertices uploaded (kept for the next frame)
    vertices: Vec<Vertex>,
}

// GL names only; used with a context current on the calling thread
unsafe impl Send for Pvr {}

static PVR: Mutex<Option<Pvr>> = Mutex::new(None);

const VS: &str = r#"
uniform vec2 screen;
layout(location = 0) in vec2 pos;
layout(location = 1) in vec3 uvw;
layout(location = 2) in float intensity;
layout(location = 3) in float vfog;
layout(location = 4) in float trans;
layout(location = 5) in uvec4 shade;
layout(location = 6) in uvec4 high;
noperspective out vec3 tc;
noperspective out float v_intensity;
noperspective out float v_fog_w;
flat out float v_trans;
flat out uvec4 v_shade;
flat out uvec4 v_high;
void main() {
    // u/w, v/w and 1/w go linearly over the screen: divided per pixel; so does the vertex fog
    // texture's u (with perspective); the intensity is linear on the screen
    tc = uvw;
    v_intensity = intensity;
    v_fog_w = vfog * uvw.z;
    v_trans = trans;
    v_shade = shade;
    v_high = high;
    gl_Position = vec4(pos.x / screen.x * 2.0 - 1.0, 1.0 - pos.y / screen.y * 2.0, 0.0, 1.0);
}
"#;

const FS: &str = r#"
uniform sampler2D tex;
uniform int textured;
uniform int mipmapped;
uniform float mip_offset;   // levels
uniform int vertex_fog;
uniform int fog_shift;      // global fog: the density register, -1 off
uniform vec3 fog_colour;    // 0..255
uniform float min_inv_z;
uniform float depth_scale;
uniform int depth_only;     // a translucent pass's hidden surfaces: depth only, every texel
noperspective in vec3 tc;
noperspective in float v_intensity;
noperspective in float v_fog_w;
flat in float v_trans;
flat in uvec4 v_shade;
flat in uvec4 v_high;
out vec4 color;

// the chip's fog share (0..256) at a depth (hwsabren.c Fog)
float fog_share(float inv_w) {
    float d = min(inv_w * min_inv_z * 2147483648.0, 2147483647.0);
    uint i = uint(d) >> uint(fog_shift);
    uint f = i >> 7u;
    if (f > 8u) return 0.0;
    uint k = i & 127u;
    float t = k == 0u ? 255.0 : floor(exp2(-float(k) / 128.0) * 256.0);
    return float(uint(t) >> f);
}

void main() {
    float inv_w = max(tc.z, 1e-30);
    gl_FragDepth = clamp(inv_w * depth_scale, 0.0, 1.0);
    // the ISP decides what is visible before the texture is looked at
    if (depth_only != 0) {
        color = vec4(0.0);
        return;
    }
    // shading: smooth (hue x intensity, texas.c) or flat
    vec3 c;
    if (v_shade.a != 0u) {
        uint f = uint(clamp(v_intensity, 0.0, 1.0) * 65536.0) >> 8;
        c = vec3((v_shade.rgb * f) >> 5u);
        if (f == 256u) c += 4.0;
    } else {
        c = vec3(v_shade.rgb);
    }
    float t = v_trans;
    if (textured != 0) {
        vec2 uv = tc.xy / inv_w;
        vec4 x;
        if (mipmapped != 0) {
            // the level from the compression: texels per pixel by area
            vec2 size = vec2(textureSize(tex, 0));
            vec2 dx = dFdx(uv) * size, dy = dFdy(uv) * size;
            float area = abs(dx.x * dy.y - dx.y * dy.x);
            float lod = 0.5 * log2(max(area, 1e-20)) + mip_offset;
            x = textureLod(tex, uv, max(lod, 0.0));
        } else {
            x = textureLod(tex, uv, 0.0);
        }
        c = floor(floor(x.rgb * 255.0 + 0.5) * c / 256.0);
        t += floor(x.a * 255.0 / 16.0 + 0.001);
    }
    c = min(c + vec3(v_high.rgb << 3), 255.0);
    if (fog_shift >= 0) c += floor((fog_colour - c) * fog_share(inv_w) / 256.0);
    t = min(t, 15.0);
    if (t >= 15.0) discard;
    vec3 rgb = c / 255.0;
    // vertex fog: the fog plane over the surface
    if (vertex_fog != 0) {
        float texel = clamp(floor(v_fog_w / inv_w + 0.5), 0.0, 15.0);
        float a = 15.0 - texel;
        if (a < 15.0) rgb = (rgb * a + fog_colour / 255.0 * (16.0 - a)) / 16.0;
    }
    color = vec4(rgb, (16.0 - t) / 16.0);
}
"#;

fn with<R>(f: impl FnOnce(&mut Pvr, &glow::Context) -> R) -> Option<R> {
    // the context first: getting one may wait for the window's thread
    if !super::window::gl_here() {
        return None;
    }
    let mut g = PVR.lock().unwrap_or_else(|e| e.into_inner());
    super::window::with_gl(|gl| {
        let p = g.get_or_insert_with(|| Pvr::new(gl));
        f(p, gl)
    })
}

impl Pvr {
    fn new(gl: &glow::Context) -> Pvr {
        unsafe {
            Pvr {
                target: None,
                local: None,
                prog: compile(gl, VS, FS),
                vbo: gl.create_buffer().expect("GL buffer"),
                textures: HashMap::new(),
                max_samples: None,
                vertices: Vec::new(),
            }
        }
    }

    /// The target at the render size's height `rh` (made anew when that or the
    /// samples changed), and this thread's framebuffers for it.
    fn target(&mut self, gl: &glow::Context, rh: u32) {
        let h = rh.clamp(240, 4320);
        let size = ((h as f32 * 4.0 / 3.0).round() as u32, h);
        // asked once: a glGet waits for the driver's thread to finish what it was given
        let ms_max = *self.max_samples.get_or_insert_with(|| unsafe {
            gl.get_parameter_i32(glow::MAX_SAMPLES).max(0) as u32
        });
        let samples = match super::glide::msaa().min(ms_max) {
            n if n < 2 => 0,
            n => n,
        };
        let same = self
            .target
            .as_ref()
            .is_some_and(|t| t.size == size && t.samples == samples);
        if !same {
            if let Some(t) = self.target.take() {
                unsafe { delete_target(gl, t) };
            }
            self.target = Some(unsafe { make_target(gl, size, samples) });
        }
        let t = self.target.as_ref().expect("target");
        let key = (size.0, size.1, samples);
        let me = std::thread::current().id();
        if self
            .local
            .as_ref()
            .is_some_and(|l| l.thread == me && l.made == key)
        {
            return;
        }
        unsafe {
            if let Some(l) = self.local.take() {
                if l.thread == me {
                    gl.delete_vertex_array(l.vao);
                    for f in [l.main, l.pass, l.resolve] {
                        gl.delete_framebuffer(f);
                    }
                }
            }
            self.local = Some(make_local(gl, t, self.vbo, key));
        }
    }

    /// A texture's texels into GL (anew if it was there).
    fn upload(&mut self, gl: &glow::Context, name: i32, texels: &Texels) {
        unsafe {
            let t = *self
                .textures
                .entry(name)
                .or_insert_with(|| (gl.create_texture().expect("GL texture"), false));
            self.textures.get_mut(&name).expect("texture").1 = texels.levels.len() > 1;
            let t = t.0;
            gl.bind_texture(glow::TEXTURE_2D, Some(t));
            gl.pixel_store_i32(glow::UNPACK_ALIGNMENT, 1);
            let mut dim = texels.size;
            for (k, px) in texels.levels.iter().enumerate() {
                gl.tex_image_2d(
                    glow::TEXTURE_2D,
                    k as i32,
                    glow::RGBA8 as i32,
                    dim as i32,
                    dim as i32,
                    0,
                    glow::RGBA,
                    glow::UNSIGNED_BYTE,
                    glow::PixelUnpackData::Slice(Some(px)),
                );
                dim = (dim / 2).max(1);
            }
            let top = texels.levels.len() as i32 - 1;
            gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_BASE_LEVEL, 0);
            gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_MAX_LEVEL, top);
            let wrap = glow::REPEAT as i32;
            gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_WRAP_S, wrap);
            gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_WRAP_T, wrap);
        }
    }

    /// The texture's filtering for a look: bilinear or point sampled, the nearest level.
    fn filter(gl: &glow::Context, bilinear: bool, mipmapped: bool) {
        let (min, mag) = match (bilinear, mipmapped) {
            (true, true) => (glow::LINEAR_MIPMAP_NEAREST, glow::LINEAR),
            (true, false) => (glow::LINEAR, glow::LINEAR),
            (false, true) => (glow::NEAREST_MIPMAP_NEAREST, glow::NEAREST),
            (false, false) => (glow::NEAREST, glow::NEAREST),
        };
        unsafe {
            gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_MIN_FILTER, min as i32);
            gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_MAG_FILTER, mag as i32);
        }
    }

    fn set_look(&self, gl: &glow::Context, look: &Look) {
        let p = self.prog;
        let u = |name| super::gl::uniform(gl, p, name);
        let tex = look.texture.and_then(|n| self.textures.get(&n).copied());
        unsafe {
            gl.uniform_1_i32(u("textured").as_ref(), tex.is_some() as i32);
            if let Some((t, mipmapped)) = tex {
                gl.active_texture(glow::TEXTURE0);
                gl.bind_texture(glow::TEXTURE_2D, Some(t));
                Self::filter(gl, look.bilinear, mipmapped);
                gl.uniform_1_i32(u("mipmapped").as_ref(), mipmapped as i32);
            }
            gl.uniform_1_f32(u("mip_offset").as_ref(), look.mip_offset as f32 * 0.5);
            gl.uniform_1_i32(u("vertex_fog").as_ref(), look.vertex_fog as i32);
            gl.uniform_1_i32(
                u("fog_shift").as_ref(),
                look.fog.map_or(-1, |d| d.min(31) as i32),
            );
            let [r, g, b] = look.fog_colour.map(|v| v as f32);
            gl.uniform_3_f32(u("fog_colour").as_ref(), r, g, b);
            if look.cull {
                gl.enable(glow::CULL_FACE);
            } else {
                gl.disable(glow::CULL_FACE);
            }
        }
    }

    fn render(&mut self, gl: &glow::Context, screen: (u32, u32), rh: u32, frame: &Frame) {
        self.target(gl, rh);
        let t = self.target.as_ref().expect("target");
        let l = self.local.as_ref().expect("local");
        let (w, h) = (t.size.0 as i32, t.size.1 as i32);
        let (sx, sy) = (
            t.size.0 as f32 / screen.0 as f32,
            t.size.1 as f32 / screen.1 as f32,
        );
        let (main, pass, vao, prog) = (l.main, l.pass, l.vao, self.prog);
        unsafe {
            gl.bind_framebuffer(glow::FRAMEBUFFER, Some(main));
            gl.viewport(0, 0, w, h);
            gl.disable(glow::SCISSOR_TEST);
            gl.disable(glow::BLEND);
            gl.disable(glow::STENCIL_TEST);
            gl.color_mask(true, true, true, true);
            gl.depth_mask(true);
            gl.stencil_mask(0xff);
            let [r, g, b] = frame.background;
            gl.clear_color(r, g, b, 1.0);
            gl.clear_depth_f32(0.0);
            gl.clear_stencil(0);
            gl.clear(glow::COLOR_BUFFER_BIT | glow::DEPTH_BUFFER_BIT | glow::STENCIL_BUFFER_BIT);

            // the translucent passes in the order they are drawn
            let mut passes: Vec<&Draw> =
                frame.draws.iter().filter(|d| d.look.translucent).collect();
            if frame.sort {
                // farthest first by the nearest point
                let near = |d: &Draw| {
                    frame.vertices[d.first..d.first + d.count]
                        .iter()
                        .fold(0f32, |a, v| a.max(v.inv_w))
                };
                passes.sort_by(|a, b| near(a).total_cmp(&near(b)));
            }
            // their vertices in that order after the frame's, and runs of passes alike that
            // need no hidden surfaces of their own drawn as one
            let mut vertices = std::mem::take(&mut self.vertices);
            vertices.clear();
            vertices.extend_from_slice(&frame.vertices);
            let mut runs: Vec<Draw> = Vec::with_capacity(passes.len());
            for d in passes {
                let first = vertices.len();
                vertices.extend_from_slice(&frame.vertices[d.first..d.first + d.count]);
                match runs.last_mut() {
                    Some(r) if r.simple && d.simple && r.look == d.look => r.count += d.count,
                    _ => runs.push(Draw { first, ..*d }),
                }
            }

            gl.bind_vertex_array(Some(vao));
            gl.bind_buffer(glow::ARRAY_BUFFER, Some(self.vbo));
            let bytes = std::slice::from_raw_parts(
                vertices.as_ptr() as *const u8,
                vertices.len() * STRIDE as usize,
            );
            gl.buffer_data_u8_slice(glow::ARRAY_BUFFER, bytes, glow::STREAM_DRAW);
            gl.use_program(Some(prog));
            let u = |name| super::gl::uniform(gl, prog, name);
            gl.uniform_2_f32(u("screen").as_ref(), screen.0 as f32, screen.1 as f32);
            gl.uniform_1_f32(u("depth_scale").as_ref(), DEPTH_SCALE);
            gl.uniform_1_f32(u("min_inv_z").as_ref(), MIN_INV_Z);
            gl.uniform_1_i32(u("tex").as_ref(), 0);
            let depth_only = u("depth_only");
            gl.uniform_1_i32(depth_only.as_ref(), 0);
            gl.enable(glow::DEPTH_TEST);
            gl.front_face(glow::CCW);
            gl.cull_face(glow::BACK);

            // the opaque triangles: the nearest wins (a later one at the same depth too)
            let mut last: Option<Look> = None;
            for d in frame.draws.iter().filter(|d| !d.look.translucent) {
                if last != Some(d.look) {
                    self.set_look(gl, &d.look);
                    last = Some(d.look);
                }
                gl.depth_func(if d.look.depth_test {
                    glow::GEQUAL
                } else {
                    glow::ALWAYS
                });
                gl.depth_mask(d.look.depth_test);
                gl.draw_arrays(glow::TRIANGLES, d.first as i32, d.count as i32);
            }

            // the translucent passes
            gl.enable(glow::BLEND);
            gl.blend_func(glow::SRC_ALPHA, glow::ONE_MINUS_SRC_ALPHA);
            gl.bind_framebuffer(glow::READ_FRAMEBUFFER, Some(main));
            for d in &runs {
                if last != Some(d.look) {
                    self.set_look(gl, &d.look);
                    last = Some(d.look);
                }
                if d.simple {
                    // triangles that cover a pixel once each: each is its pass's nearest
                    // surface, drawn in front of the opaque ones in the order they came
                    gl.bind_framebuffer(glow::DRAW_FRAMEBUFFER, Some(main));
                    gl.disable(glow::SCISSOR_TEST);
                    gl.disable(glow::STENCIL_TEST);
                    gl.depth_mask(false);
                    gl.depth_func(if d.look.depth_test {
                        glow::GEQUAL
                    } else {
                        glow::ALWAYS
                    });
                    gl.draw_arrays(glow::TRIANGLES, d.first as i32, d.count as i32);
                    continue;
                }
                // the pass's box in the target's pixels (GL's, from the bottom)
                let vs = &vertices[d.first..d.first + d.count];
                let (mut x0, mut y0, mut x1, mut y1) = (f32::MAX, f32::MAX, f32::MIN, f32::MIN);
                for v in vs {
                    x0 = x0.min(v.x);
                    x1 = x1.max(v.x);
                    y0 = y0.min(v.y);
                    y1 = y1.max(v.y);
                }
                let bx0 = ((x0 * sx).floor() as i32 - 1).clamp(0, w);
                let bx1 = ((x1 * sx).ceil() as i32 + 1).clamp(0, w);
                let by0 = (h - (y1 * sy).ceil() as i32 - 1).clamp(0, h);
                let by1 = (h - (y0 * sy).floor() as i32 + 1).clamp(0, h);
                if bx1 <= bx0 || by1 <= by0 {
                    continue;
                }
                gl.bind_framebuffer(glow::DRAW_FRAMEBUFFER, Some(pass));
                gl.enable(glow::SCISSOR_TEST);
                gl.enable(glow::STENCIL_TEST);
                gl.scissor(bx0, by0, bx1 - bx0, by1 - by0);
                // the opaque depth (and a clear stencil) into the pass's copy
                gl.blit_framebuffer(
                    bx0,
                    by0,
                    bx1,
                    by1,
                    bx0,
                    by0,
                    bx1,
                    by1,
                    glow::DEPTH_BUFFER_BIT | glow::STENCIL_BUFFER_BIT,
                    glow::NEAREST,
                );
                if d.look.depth_test {
                    // the pass's nearest surface in front of the opaque ones
                    gl.color_mask(false, false, false, false);
                    gl.depth_mask(true);
                    gl.depth_func(glow::GEQUAL);
                    gl.stencil_func(glow::ALWAYS, 0, 0xff);
                    gl.stencil_op(glow::KEEP, glow::KEEP, glow::KEEP);
                    gl.uniform_1_i32(depth_only.as_ref(), 1);
                    gl.draw_arrays(glow::TRIANGLES, d.first as i32, d.count as i32);
                    gl.uniform_1_i32(depth_only.as_ref(), 0);
                    gl.depth_func(glow::EQUAL);
                } else {
                    gl.depth_func(glow::ALWAYS);
                }
                // its colour there, once a sample
                gl.color_mask(true, true, true, true);
                gl.depth_mask(false);
                gl.stencil_func(glow::EQUAL, 0, 0xff);
                gl.stencil_op(glow::KEEP, glow::KEEP, glow::INCR);
                gl.draw_arrays(glow::TRIANGLES, d.first as i32, d.count as i32);
            }
            gl.disable(glow::STENCIL_TEST);
            gl.disable(glow::SCISSOR_TEST);
            gl.disable(glow::BLEND);
            gl.disable(glow::CULL_FACE);
            gl.depth_mask(true);

            // the multisampled picture into the texture shown
            if t.ms_color.is_some() {
                gl.bind_framebuffer(glow::READ_FRAMEBUFFER, Some(main));
                gl.bind_framebuffer(glow::DRAW_FRAMEBUFFER, Some(l.resolve));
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
            }
            gl.bind_framebuffer(glow::FRAMEBUFFER, None);
            gl.bind_vertex_array(None);
            self.vertices = vertices;
        }
    }
}

unsafe fn make_target(gl: &glow::Context, size: (u32, u32), samples: u32) -> Target {
    unsafe {
        let color = super::gl::texture(gl, true);
        gl.tex_image_2d(
            glow::TEXTURE_2D,
            0,
            glow::RGBA8 as i32,
            size.0 as i32,
            size.1 as i32,
            0,
            glow::RGBA,
            glow::UNSIGNED_BYTE,
            glow::PixelUnpackData::Slice(None),
        );
        let rb = |format: u32| {
            let r = gl.create_renderbuffer().expect("GL renderbuffer");
            gl.bind_renderbuffer(glow::RENDERBUFFER, Some(r));
            if samples > 0 {
                gl.renderbuffer_storage_multisample(
                    glow::RENDERBUFFER,
                    samples as i32,
                    format,
                    size.0 as i32,
                    size.1 as i32,
                );
            } else {
                gl.renderbuffer_storage(glow::RENDERBUFFER, format, size.0 as i32, size.1 as i32);
            }
            r
        };
        let ms_color = (samples > 0).then(|| rb(glow::RGBA8));
        let depth = rb(glow::DEPTH32F_STENCIL8);
        let pass_depth = rb(glow::DEPTH32F_STENCIL8);
        gl.bind_renderbuffer(glow::RENDERBUFFER, None);
        log!("pvr: target {}x{}, {} samples", size.0, size.1, samples);
        Target {
            size,
            samples,
            color,
            ms_color,
            depth,
            pass_depth,
        }
    }
}

unsafe fn delete_target(gl: &glow::Context, t: Target) {
    unsafe {
        gl.delete_texture(t.color);
        if let Some(r) = t.ms_color {
            gl.delete_renderbuffer(r);
        }
        gl.delete_renderbuffer(t.depth);
        gl.delete_renderbuffer(t.pass_depth);
    }
}

unsafe fn make_local(
    gl: &glow::Context,
    t: &Target,
    vbo: glow::Buffer,
    made: (u32, u32, u32),
) -> Local {
    unsafe {
        let vao = gl.create_vertex_array().expect("GL vertex array");
        gl.bind_vertex_array(Some(vao));
        gl.bind_buffer(glow::ARRAY_BUFFER, Some(vbo));
        for (loc, n, off) in [(0, 2, 0), (1, 3, 8), (2, 1, 20), (3, 1, 24), (4, 1, 28)] {
            gl.enable_vertex_attrib_array(loc);
            gl.vertex_attrib_pointer_f32(loc, n, glow::FLOAT, false, STRIDE, off);
        }
        for (loc, off) in [(5, 32), (6, 36)] {
            gl.enable_vertex_attrib_array(loc);
            gl.vertex_attrib_pointer_i32(loc, 4, glow::UNSIGNED_BYTE, STRIDE, off);
        }
        gl.bind_vertex_array(None);
        let fbo = |depth: glow::Renderbuffer| {
            let f = gl.create_framebuffer().expect("GL framebuffer");
            gl.bind_framebuffer(glow::FRAMEBUFFER, Some(f));
            match t.ms_color {
                Some(rb) => gl.framebuffer_renderbuffer(
                    glow::FRAMEBUFFER,
                    glow::COLOR_ATTACHMENT0,
                    glow::RENDERBUFFER,
                    Some(rb),
                ),
                None => gl.framebuffer_texture_2d(
                    glow::FRAMEBUFFER,
                    glow::COLOR_ATTACHMENT0,
                    glow::TEXTURE_2D,
                    Some(t.color),
                    0,
                ),
            }
            gl.framebuffer_renderbuffer(
                glow::FRAMEBUFFER,
                glow::DEPTH_STENCIL_ATTACHMENT,
                glow::RENDERBUFFER,
                Some(depth),
            );
            let status = gl.check_framebuffer_status(glow::FRAMEBUFFER);
            if status != glow::FRAMEBUFFER_COMPLETE {
                log!("pvr: framebuffer incomplete {status:#x}");
            }
            f
        };
        let main = fbo(t.depth);
        let pass = fbo(t.pass_depth);
        let resolve = gl.create_framebuffer().expect("GL framebuffer");
        gl.bind_framebuffer(glow::FRAMEBUFFER, Some(resolve));
        gl.framebuffer_texture_2d(
            glow::FRAMEBUFFER,
            glow::COLOR_ATTACHMENT0,
            glow::TEXTURE_2D,
            Some(t.color),
            0,
        );
        gl.bind_framebuffer(glow::FRAMEBUFFER, None);
        Local {
            thread: std::thread::current().id(),
            vao,
            main,
            pass,
            resolve,
            made,
        }
    }
}

/// sgl_create_screen_device: the device's screen (`w` x `h` pixels: the vertices' space).
pub fn open(w: u32, h: u32) {
    super::window::set_screen(Some((w, h)));
}

/// sgl_delete_device.
pub fn close() {
    super::window::set_screen(None);
}

/// A texture's texels (made or changed).
pub fn upload_texture(name: i32, texels: &Texels) {
    with(|p, gl| p.upload(gl, name, texels));
}

pub fn delete_texture(name: i32) {
    with(|p, gl| {
        if let Some((t, _)) = p.textures.remove(&name) {
            unsafe { gl.delete_texture(t) };
        }
    });
}

/// sgltri_render: the frame drawn and shown.
pub fn render(screen: (u32, u32), frame: &Frame) {
    super::sample::start();
    // the window's size before the context is taken (asking takes the window)
    let (_, rh) = super::display::render_size();
    let shown = with(|p, gl| {
        p.render(gl, screen, rh, frame);
        p.target.as_ref().map(|t| (t.color, t.size))
    })
    .flatten();
    if let Some((tex, (w, h))) = shown {
        super::window::show_texture(tex, w, h, 1.0);
    }
}
