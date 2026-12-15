//! A background put together from small tiles, filtered as one picture. Each tile is a texture
//! of its own, so the texture filter stops at its edge: every tile's border shows as a hard
//! line. A game draws such a background point sampled (`glide::tiles(true)`) and calls
//! `glide::smooth_tiles` before anything is drawn over it: the texels now lie on the screen in
//! one even grid, and each pixel is mixed from the middles of the four texels around it,
//! whichever tiles they are of.

use super::gl::compile;
use glow::HasContext;

/// One triangle over the whole target.
const VS: &str = r#"
void main() {
    vec2 p = vec2(float((gl_VertexID << 1) & 2), float(gl_VertexID & 2));
    gl_Position = vec4(p * 2.0 - 1.0, 0.0, 1.0);
}
"#;

const FS: &str = r#"
uniform sampler2D picture;
uniform vec2 origin;    // a texel's corner, in pixels (GL's, from the lower left)
uniform vec2 texel;     // a texel's size in pixels
uniform vec2 shift;     // how far the picture is moved, in pixels
uniform ivec4 box;      // x0 y0 x1 y1: the pixels read
out vec4 o;
vec3 at(vec2 i) {
    ivec2 p = ivec2(floor(origin + (i + 0.5) * texel));
    return texelFetch(picture, clamp(p, box.xy, box.zw - 1), 0).rgb;
}
void main() {
    vec2 t = (gl_FragCoord.xy - shift - origin) / texel - 0.5;
    vec2 i = floor(t), f = t - i;
    o = vec4(mix(mix(at(i), at(i + vec2(1.0, 0.0)), f.x),
                 mix(at(i + vec2(0.0, 1.0)), at(i + vec2(1.0, 1.0)), f.x), f.y), 1.0);
}
"#;

/// The texels' grid on the target, in pixels from the lower left.
pub struct Grid {
    pub origin: (f32, f32),
    pub texel: (f32, f32),
    pub shift: (f32, f32),
}

/// The pass's program and the picture's copy.
pub struct Smooth {
    prog: glow::Program,
    vao: glow::VertexArray,
    copy: glow::Texture,
    size: (u32, u32),
}

impl Smooth {
    pub fn new(gl: &glow::Context) -> Smooth {
        Smooth {
            prog: compile(gl, VS, FS),
            vao: unsafe { gl.create_vertex_array().expect("GL vertex array") },
            copy: super::gl::texture(gl, false),
            size: (0, 0),
        }
    }

    pub fn delete(&mut self, gl: &glow::Context) {
        unsafe {
            super::gl::delete_program(gl, self.prog);
            gl.delete_vertex_array(self.vao);
            gl.delete_texture(self.copy);
        }
    }

    /// The picture in `out` (`size` its size) filtered inside `clip` (x y w h, GL's).
    pub fn run(
        &mut self,
        gl: &glow::Context,
        out: glow::Framebuffer,
        size: (u32, u32),
        [x, y, w, h]: [i32; 4],
        grid: &Grid,
    ) {
        let u = |n: &'static str| super::gl::uniform(gl, self.prog, n);
        unsafe {
            gl.active_texture(glow::TEXTURE0);
            gl.bind_texture(glow::TEXTURE_2D, Some(self.copy));
            if self.size != size {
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
                self.size = size;
            }
            gl.disable(glow::SCISSOR_TEST);
            gl.disable(glow::BLEND);
            gl.disable(glow::DEPTH_TEST);
            // a framebuffer of this thread's context for the copy (contexts do not share them)
            let to = gl.create_framebuffer().expect("GL framebuffer");
            gl.bind_framebuffer(glow::READ_FRAMEBUFFER, Some(out));
            gl.read_buffer(glow::COLOR_ATTACHMENT0);
            gl.bind_framebuffer(glow::DRAW_FRAMEBUFFER, Some(to));
            gl.framebuffer_texture_2d(
                glow::DRAW_FRAMEBUFFER,
                glow::COLOR_ATTACHMENT0,
                glow::TEXTURE_2D,
                Some(self.copy),
                0,
            );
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
            gl.bind_framebuffer(glow::FRAMEBUFFER, Some(out));
            gl.delete_framebuffer(to);
            gl.draw_buffers(&[glow::COLOR_ATTACHMENT0]);
            gl.viewport(0, 0, size.0 as i32, size.1 as i32);
            gl.enable(glow::SCISSOR_TEST);
            gl.scissor(x, y, w, h);
            // (the picture's alpha stays)
            gl.color_mask(true, true, true, false);
            gl.use_program(Some(self.prog));
            gl.bind_vertex_array(Some(self.vao));
            gl.uniform_1_i32(u("picture").as_ref(), 0);
            gl.uniform_2_f32(u("origin").as_ref(), grid.origin.0, grid.origin.1);
            gl.uniform_2_f32(u("texel").as_ref(), grid.texel.0, grid.texel.1);
            gl.uniform_2_f32(u("shift").as_ref(), grid.shift.0, grid.shift.1);
            gl.uniform_4_i32(u("box").as_ref(), x, y, x1, y1);
            gl.draw_arrays(glow::TRIANGLES, 0, 3);
            gl.color_mask(true, true, true, true);
            gl.disable(glow::SCISSOR_TEST);
            gl.bind_texture(glow::TEXTURE_2D, None);
            gl.bind_framebuffer(glow::FRAMEBUFFER, None);
        }
    }
}
