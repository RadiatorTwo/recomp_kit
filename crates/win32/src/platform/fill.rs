//! Filling the gaps: where a 3D view left pixels uncovered (a face the level lacks, a crack
//! between polygons), the clear colour showed through. A game calls `glide::fill_holes` once a
//! view is drawn and before its HUD; inside the view's clip window each pixel no primitive
//! covered takes the colour around it.
//!
//! Glide's mask (`Glide::cover_mask`) holds each pixel's coverage: 1 where a
//! primitive drew, 0 where only the clear did, its alpha where it was blended. Pull-push: the
//! picture premultiplied by its coverage, and the coverage, into a texture with mipmaps (each
//! level the coverage-weighted mean of the one above); a pixel not covered takes the colour of
//! the first level whose coverage is enough there, one half covered keeps its own (soft edges
//! drawn over nothing yet are no gap; their colour is not the clear colour's mix either).

use super::gl::compile;
use glow::HasContext;

/// One triangle over the whole target.
const VS: &str = r#"
void main() {
    vec2 p = vec2(float((gl_VertexID << 1) & 2), float(gl_VertexID & 2));
    gl_Position = vec4(p * 2.0 - 1.0, 0.0, 1.0);
}
"#;

/// The picture premultiplied by its coverage, inside the box only (outside 0: another view's
/// pixels do not bleed in).
const PRE_FS: &str = r#"
uniform sampler2D picture;
uniform sampler2D mask;
uniform ivec4 box;      // x0 y0 x1 y1
out vec4 o;
void main() {
    ivec2 p = ivec2(gl_FragCoord.xy);
    if (any(lessThan(p, box.xy)) || any(greaterThanEqual(p, box.zw))) {
        o = vec4(0.0);
        return;
    }
    float c = clamp(texelFetch(mask, p, 0).r, 0.0, 1.0);
    o = vec4(texelFetch(picture, p, 0).rgb * c, c);
}
"#;

/// Over the picture (blended by alpha): the colour around an uncovered pixel.
const FILL_FS: &str = r#"
uniform sampler2D pre;
uniform int levels;
out vec4 o;
void main() {
    ivec2 p = ivec2(gl_FragCoord.xy);
    float c = texelFetch(pre, p, 0).a;
    float k = 1.0 - smoothstep(0.0, 0.5, c);
    if (k <= 0.0) discard;
    vec2 uv = (gl_FragCoord.xy) / vec2(textureSize(pre, 0));
    vec4 s = vec4(0.0);
    for (int l = 1; l < levels; l++) {
        s = textureLod(pre, uv, float(l));
        if (s.a > 0.05) break;
    }
    if (s.a <= 0.0) discard;
    o = vec4(s.rgb / s.a, k);
}
"#;

/// The passes' programs and textures.
pub struct Fill {
    pre: glow::Program,
    fill: glow::Program,
    vao: glow::VertexArray,
    /// for the target's size: the picture's copy, the premultiplied texture (with mipmaps) and
    /// their framebuffers, the levels
    targets: Option<Targets>,
}

struct Targets {
    size: (u32, u32),
    copy: (glow::Texture, glow::Framebuffer),
    pre: (glow::Texture, glow::Framebuffer),
    levels: i32,
}

impl Fill {
    pub fn new(gl: &glow::Context) -> Fill {
        Fill {
            pre: compile(gl, VS, PRE_FS),
            fill: compile(gl, VS, FILL_FS),
            vao: unsafe { gl.create_vertex_array().expect("GL vertex array") },
            targets: None,
        }
    }

    fn drop_targets(&mut self, gl: &glow::Context) {
        if let Some(t) = self.targets.take() {
            unsafe {
                for (tex, f) in [t.copy, t.pre] {
                    gl.delete_framebuffer(f);
                    gl.delete_texture(tex);
                }
            }
        }
    }

    fn make_targets(&mut self, gl: &glow::Context, size: (u32, u32)) {
        if self.targets.as_ref().is_some_and(|t| t.size == size) {
            return;
        }
        self.drop_targets(gl);
        let (w, h) = (size.0 as i32, size.1 as i32);
        let levels = 32 - (w.max(h).max(1) as u32).leading_zeros() as i32;
        unsafe {
            let fbo = |t: glow::Texture| {
                let f = gl.create_framebuffer().expect("GL framebuffer");
                gl.bind_framebuffer(glow::FRAMEBUFFER, Some(f));
                gl.framebuffer_texture_2d(
                    glow::FRAMEBUFFER,
                    glow::COLOR_ATTACHMENT0,
                    glow::TEXTURE_2D,
                    Some(t),
                    0,
                );
                f
            };
            let copy = super::gl::texture(gl, false);
            gl.tex_image_2d(
                glow::TEXTURE_2D,
                0,
                glow::RGBA8 as i32,
                w,
                h,
                0,
                glow::RGBA,
                glow::UNSIGNED_BYTE,
                glow::PixelUnpackData::Slice(None),
            );
            let pre = super::gl::texture(gl, true);
            gl.tex_image_2d(
                glow::TEXTURE_2D,
                0,
                glow::RGBA16F as i32,
                w,
                h,
                0,
                glow::RGBA,
                glow::HALF_FLOAT,
                glow::PixelUnpackData::Slice(None),
            );
            gl.tex_parameter_i32(
                glow::TEXTURE_2D,
                glow::TEXTURE_MIN_FILTER,
                glow::LINEAR_MIPMAP_NEAREST as i32,
            );
            self.targets = Some(Targets {
                size,
                copy: (copy, fbo(copy)),
                pre: (pre, fbo(pre)),
                levels,
            });
            gl.bind_framebuffer(glow::FRAMEBUFFER, None);
            gl.bind_texture(glow::TEXTURE_2D, None);
        }
    }

    pub fn delete(&mut self, gl: &glow::Context) {
        self.drop_targets(gl);
        unsafe {
            super::gl::delete_program(gl, self.pre);
            super::gl::delete_program(gl, self.fill);
            gl.delete_vertex_array(self.vao);
        }
    }

    /// The picture in `out` (`size` its size) filled inside `clip` (x y w h, GL's: from the lower left) where `mask` (the coverage,
    /// resolved) is not set.
    pub fn run(
        &mut self,
        gl: &glow::Context,
        out: glow::Framebuffer,
        mask: glow::Texture,
        size: (u32, u32),
        [x, y, cw, ch]: [i32; 4],
    ) {
        self.make_targets(gl, size);
        let Some(t) = &self.targets else {
            return;
        };
        let (w, h) = (size.0 as i32, size.1 as i32);
        let u = |p: glow::Program, n: &'static str| super::gl::uniform(gl, p, n);
        unsafe {
            gl.disable(glow::SCISSOR_TEST);
            gl.disable(glow::BLEND);
            gl.disable(glow::DEPTH_TEST);
            gl.bind_vertex_array(Some(self.vao));
            // the box's part of the picture, resolved
            gl.bind_framebuffer(glow::READ_FRAMEBUFFER, Some(out));
            gl.read_buffer(glow::COLOR_ATTACHMENT0);
            gl.bind_framebuffer(glow::DRAW_FRAMEBUFFER, Some(t.copy.1));
            gl.blit_framebuffer(
                x,
                y,
                x + cw,
                y + ch,
                x,
                y,
                x + cw,
                y + ch,
                glow::COLOR_BUFFER_BIT,
                glow::NEAREST,
            );
            // premultiplied, then its levels
            gl.bind_framebuffer(glow::FRAMEBUFFER, Some(t.pre.1));
            gl.viewport(0, 0, w, h);
            gl.use_program(Some(self.pre));
            gl.active_texture(glow::TEXTURE1);
            gl.bind_texture(glow::TEXTURE_2D, Some(mask));
            gl.active_texture(glow::TEXTURE0);
            gl.bind_texture(glow::TEXTURE_2D, Some(t.copy.0));
            gl.uniform_1_i32(u(self.pre, "picture").as_ref(), 0);
            gl.uniform_1_i32(u(self.pre, "mask").as_ref(), 1);
            gl.uniform_4_i32(u(self.pre, "box").as_ref(), x, y, x + cw, y + ch);
            gl.draw_arrays(glow::TRIANGLES, 0, 3);
            gl.active_texture(glow::TEXTURE1);
            gl.bind_texture(glow::TEXTURE_2D, None);
            gl.active_texture(glow::TEXTURE0);
            gl.bind_texture(glow::TEXTURE_2D, Some(t.pre.0));
            gl.generate_mipmap(glow::TEXTURE_2D);
            // over the picture, inside the box, its alpha left as it is
            gl.bind_framebuffer(glow::FRAMEBUFFER, Some(out));
            gl.draw_buffers(&[glow::COLOR_ATTACHMENT0]);
            gl.viewport(0, 0, w, h);
            gl.enable(glow::SCISSOR_TEST);
            gl.scissor(x, y, cw, ch);
            gl.enable(glow::BLEND);
            gl.blend_func(glow::SRC_ALPHA, glow::ONE_MINUS_SRC_ALPHA);
            gl.color_mask(true, true, true, false);
            gl.use_program(Some(self.fill));
            gl.uniform_1_i32(u(self.fill, "pre").as_ref(), 0);
            gl.uniform_1_i32(u(self.fill, "levels").as_ref(), t.levels);
            gl.draw_arrays(glow::TRIANGLES, 0, 3);
            gl.color_mask(true, true, true, true);
            gl.disable(glow::SCISSOR_TEST);
            gl.disable(glow::BLEND);
            gl.bind_texture(glow::TEXTURE_2D, None);
            gl.bind_framebuffer(glow::FRAMEBUFFER, None);
        }
    }
}
