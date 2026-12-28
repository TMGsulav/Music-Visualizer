//! GPU beam visualizer on Wayland: an xdg-shell window ("musicvisualizer window") or a
//! transparent wlr layer-shell strip on the desktop ("musicvisualizer desktop").
//!
//! Rendering follows bradleybauer/music_visualizer (GPL-3.0) pass by pass:
//!
//! 1. **beams** (its buffer A): every segment of the spectrum / waveform lines is a quad
//!    whose fragment shader integrates a gaussian along the segment (erf), so the lines
//!    look like the glowing trace of an analogue oscilloscope;
//! 2. **persistence** (its buffer B): `mix(old, 4 * mix(bg, fg, beam), lag)`, i.e. phosphor
//!    that fades out over a few frames (ping-pong between two textures);
//! 3. **present**: the persistence texture on screen (opaque window, or premultiplied
//!    alpha on the desktop so only the beams show over the wallpaper).
//!
//! Plain wayland-client + EGL + OpenGL ES 3.0 (Mesa or the NVIDIA driver); frames are
//! paced by the compositor's frame callbacks, so a hidden surface costs nothing.

use std::ffi::c_void;
use std::sync::Arc;
use std::time::{Duration, Instant};

use glow::HasContext;
use khronos_egl as egl;
use wayland_client::globals::{registry_queue_init, GlobalListContents};
use wayland_client::protocol::{
    wl_callback::{self, WlCallback},
    wl_compositor::WlCompositor,
    wl_keyboard::{self, WlKeyboard},
    wl_region::WlRegion,
    wl_registry::WlRegistry,
    wl_seat::{self, WlSeat},
    wl_surface::WlSurface,
};
use wayland_client::{delegate_noop, Connection, Dispatch, Proxy, QueueHandle, WEnum};
use wayland_egl::WlEglSurface;
use wayland_protocols::xdg::shell::client::{
    xdg_surface::{self, XdgSurface},
    xdg_toplevel::{self, XdgToplevel},
    xdg_wm_base::{self, XdgWmBase},
};
use wayland_protocols_wlr::layer_shell::v1::client::{
    zwlr_layer_shell_v1::{Layer, ZwlrLayerShellV1},
    zwlr_layer_surface_v1::{self, Anchor, ZwlrLayerSurfaceV1},
};

use crate::beam::{
    beam_width, persistence, polylines, segment_quads, AudioProcessor, Layout, INPUT_LEN,
};
use crate::capture::{Capture, CaptureCommand, SampleBuffer};
use crate::config::Config;
use crate::error::VisualizerError;
use crate::theme::{default_palette_path, Rgb, ThemeWatcher};

/// Where the visualizer is shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Surface {
    /// A normal window (Alt+V): m / Tab next layout, f fullscreen, q / Esc quit.
    Window,
    /// A click-through strip of this height (px) along the bottom of the desktop,
    /// under the windows (the automatic visualizer while music plays).
    Desktop(u32),
}

/// Options for [`run`].
#[derive(Debug, Clone)]
pub struct GpuOptions {
    /// Window or desktop strip.
    pub surface: Surface,
    /// First layout.
    pub layout: Layout,
    /// Configuration (capture backend, sample rate).
    pub config: Config,
    /// Palette file (default: the theme engine's).
    pub theme: Option<std::path::PathBuf>,
    /// Read raw f32le stereo audio from stdin instead of capturing.
    pub stdin: bool,
    /// Stop after this many frames (tests).
    pub frames: Option<u64>,
}

fn err(msg: impl std::fmt::Display) -> VisualizerError {
    VisualizerError::Backend(msg.to_string())
}

// ------------------------------------------------------------------ Wayland state

#[derive(Default)]
struct State {
    configured: bool,
    size: (i32, i32),
    resized: bool,
    closed: bool,
    frame_done: bool,
    keys: Vec<u32>,
    keyboard: Option<WlKeyboard>,
    xdg_surface: Option<XdgSurface>,
}

impl Dispatch<WlRegistry, GlobalListContents> for State {
    fn event(
        _: &mut Self,
        _: &WlRegistry,
        _: <WlRegistry as Proxy>::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}
delegate_noop!(State: ignore WlCompositor);
delegate_noop!(State: ignore WlSurface);
delegate_noop!(State: ignore WlRegion);
delegate_noop!(State: ignore ZwlrLayerShellV1);

impl Dispatch<XdgWmBase, ()> for State {
    fn event(
        _: &mut Self,
        base: &XdgWmBase,
        event: xdg_wm_base::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_wm_base::Event::Ping { serial } = event {
            base.pong(serial);
        }
    }
}

impl Dispatch<XdgSurface, ()> for State {
    fn event(
        state: &mut Self,
        surface: &XdgSurface,
        event: xdg_surface::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_surface::Event::Configure { serial } = event {
            surface.ack_configure(serial);
            state.configured = true;
        }
    }
}

impl Dispatch<XdgToplevel, ()> for State {
    fn event(
        state: &mut Self,
        _: &XdgToplevel,
        event: xdg_toplevel::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            xdg_toplevel::Event::Configure { width, height, .. } => {
                // 0 x 0: the window size is ours to choose
                let size = if width > 0 && height > 0 {
                    (width, height)
                } else {
                    (1100, 620)
                };
                if size != state.size {
                    state.size = size;
                    state.resized = true;
                }
            }
            xdg_toplevel::Event::Close => state.closed = true,
            _ => {}
        }
    }
}

impl Dispatch<ZwlrLayerSurfaceV1, ()> for State {
    fn event(
        state: &mut Self,
        surface: &ZwlrLayerSurfaceV1,
        event: zwlr_layer_surface_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_layer_surface_v1::Event::Configure {
                serial,
                width,
                height,
            } => {
                surface.ack_configure(serial);
                let size = (width.max(1) as i32, height.max(1) as i32);
                if size != state.size {
                    state.size = size;
                    state.resized = true;
                }
                state.configured = true;
            }
            zwlr_layer_surface_v1::Event::Closed => state.closed = true,
            _ => {}
        }
    }
}

impl Dispatch<WlCallback, ()> for State {
    fn event(
        state: &mut Self,
        _: &WlCallback,
        event: wl_callback::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_callback::Event::Done { .. } = event {
            state.frame_done = true;
        }
    }
}

impl Dispatch<WlSeat, ()> for State {
    fn event(
        state: &mut Self,
        seat: &WlSeat,
        event: wl_seat::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_seat::Event::Capabilities {
            capabilities: WEnum::Value(caps),
        } = event
        {
            if caps.contains(wl_seat::Capability::Keyboard) && state.keyboard.is_none() {
                state.keyboard = Some(seat.get_keyboard(qh, ()));
            }
        }
    }
}

impl Dispatch<WlKeyboard, ()> for State {
    fn event(
        state: &mut Self,
        _: &WlKeyboard,
        event: wl_keyboard::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        // Raw evdev key codes are enough for q / Esc / m / Tab / f (no keymap needed;
        // the keymap fd of the Keymap event is closed when the event is dropped).
        if let wl_keyboard::Event::Key {
            key,
            state: WEnum::Value(wl_keyboard::KeyState::Pressed),
            ..
        } = event
        {
            state.keys.push(key);
        }
    }
}

const KEY_ESC: u32 = 1;
const KEY_Q: u32 = 16;
const KEY_TAB: u32 = 15;
const KEY_M: u32 = 50;
const KEY_F: u32 = 33;

// ------------------------------------------------------------------ GL renderer

const BEAM_VS: &str = r#"#version 300 es
precision highp float;
layout(location = 0) in vec2 a_pos;
layout(location = 1) in vec3 a_uvl;
uniform vec2 u_res;
out vec3 uvl;
void main() {
    uvl = a_uvl;
    gl_Position = vec4(a_pos / u_res * 2.0 - 1.0, 0.0, 1.0);
}
"#;

// bradleybauer/music_visualizer shaders/A.frag (GPL-3.0)
const BEAM_FS: &str = r#"#version 300 es
precision highp float;
const float SQRT2 = 1.4142135623730951;
in vec3 uvl;
uniform float u_width;
uniform float u_intensity;
out vec4 C;
float erf(float x) {
    float s = sign(x), a = abs(x);
    x = 1.0 + (0.278393 + (0.230389 + (0.000972 + 0.078108 * a) * a) * a) * a;
    x *= x;
    return s - s / (x * x);
}
void main() {
    float len = uvl.z;
    vec2 xy = uvl.xy;
    float sigma = u_width / (2.0 + 2000.0 * u_width / 50.0 / 540.0);
    float alpha = erf(xy.x / SQRT2 / sigma) - erf((xy.x - len) / SQRT2 / sigma);
    alpha *= exp(-xy.y * xy.y / (2.0 * sigma * sigma)) / 2.0 / len * u_width;
    alpha = alpha * (0.01 + min(0.99, u_intensity * 3.0));
    C = vec4(vec3(1.0), clamp(alpha, 0.0, 1.0));
}
"#;

const QUAD_VS: &str = r#"#version 300 es
precision highp float;
out vec2 uv;
void main() {
    vec2 p = vec2(float((gl_VertexID << 1) & 2), float(gl_VertexID & 2));
    uv = p;
    gl_Position = vec4(p * 2.0 - 1.0, 0.0, 1.0);
}
"#;

// bradleybauer/music_visualizer shaders/B.frag (GPL-3.0): phosphor persistence
const PERSIST_FS: &str = r#"#version 300 es
precision highp float;
in vec2 uv;
uniform sampler2D u_beams;
uniform sampler2D u_old;
uniform vec4 u_fg;
uniform float u_lag;
uniform float u_split;   // waveform half (y above this) a bit brighter, as in the original
out vec4 c;
void main() {
    float al = texture(u_beams, uv).r;
    if (uv.y > u_split) al *= 1.3;
    vec4 new_color = 4.0 * mix(vec4(0.0), u_fg, al);
    c = mix(texture(u_old, uv), new_color, u_lag);
    c.a = 1.0;
}
"#;

const PRESENT_FS: &str = r#"#version 300 es
precision highp float;
in vec2 uv;
uniform sampler2D u_tex;
uniform vec3 u_bg;
uniform float u_desktop;
uniform float u_fade;
out vec4 c;
void main() {
    vec3 col = clamp(texture(u_tex, uv).rgb, 0.0, 1.0) * u_fade;
    if (u_desktop > 0.5) {
        // premultiplied alpha: only the beams cover the wallpaper
        float a = max(col.r, max(col.g, col.b));
        c = vec4(col, a);
    } else {
        c = vec4(clamp(u_bg + col, 0.0, 1.0), 1.0);
    }
}
"#;

struct Target {
    tex: glow::Texture,
    fbo: glow::Framebuffer,
}

struct Renderer {
    gl: glow::Context,
    beam: glow::Program,
    persist: glow::Program,
    present: glow::Program,
    vao: glow::VertexArray,
    empty_vao: glow::VertexArray,
    vbo: glow::Buffer,
    beams: Option<Target>,
    trail: Vec<Target>,
    trail_float: bool,
    size: (i32, i32),
    current: usize,
    vertices: Vec<f32>,
}

unsafe fn program(
    gl: &glow::Context,
    vs: &str,
    fs: &str,
) -> Result<glow::Program, VisualizerError> {
    let prog = gl.create_program().map_err(err)?;
    let mut shaders = Vec::new();
    for (kind, src) in [(glow::VERTEX_SHADER, vs), (glow::FRAGMENT_SHADER, fs)] {
        let sh = gl.create_shader(kind).map_err(err)?;
        gl.shader_source(sh, src);
        gl.compile_shader(sh);
        if !gl.get_shader_compile_status(sh) {
            return Err(err(format!("shader: {}", gl.get_shader_info_log(sh))));
        }
        gl.attach_shader(prog, sh);
        shaders.push(sh);
    }
    gl.link_program(prog);
    if !gl.get_program_link_status(prog) {
        return Err(err(format!("program: {}", gl.get_program_info_log(prog))));
    }
    for sh in shaders {
        gl.detach_shader(prog, sh);
        gl.delete_shader(sh);
    }
    Ok(prog)
}

impl Renderer {
    unsafe fn new(gl: glow::Context) -> Result<Self, VisualizerError> {
        let beam = program(&gl, BEAM_VS, BEAM_FS)?;
        let persist = program(&gl, QUAD_VS, PERSIST_FS)?;
        let present = program(&gl, QUAD_VS, PRESENT_FS)?;
        let vao = gl.create_vertex_array().map_err(err)?;
        let empty_vao = gl.create_vertex_array().map_err(err)?;
        let vbo = gl.create_buffer().map_err(err)?;
        gl.bind_vertex_array(Some(vao));
        gl.bind_buffer(glow::ARRAY_BUFFER, Some(vbo));
        let stride = (crate::beam::VERTEX_FLOATS * 4) as i32;
        gl.enable_vertex_attrib_array(0);
        gl.vertex_attrib_pointer_f32(0, 2, glow::FLOAT, false, stride, 0);
        gl.enable_vertex_attrib_array(1);
        gl.vertex_attrib_pointer_f32(1, 3, glow::FLOAT, false, stride, 8);
        gl.bind_vertex_array(None);
        Ok(Self {
            gl,
            beam,
            persist,
            present,
            vao,
            empty_vao,
            vbo,
            beams: None,
            trail: Vec::new(),
            trail_float: true,
            size: (0, 0),
            current: 0,
            vertices: Vec::new(),
        })
    }

    unsafe fn target(&self, w: i32, h: i32, float: bool) -> Result<Target, VisualizerError> {
        let gl = &self.gl;
        let tex = gl.create_texture().map_err(err)?;
        gl.bind_texture(glow::TEXTURE_2D, Some(tex));
        let (internal, ty) = if float {
            (glow::RGBA16F, glow::HALF_FLOAT)
        } else {
            (glow::RGBA8, glow::UNSIGNED_BYTE)
        };
        gl.tex_image_2d(
            glow::TEXTURE_2D,
            0,
            internal as i32,
            w,
            h,
            0,
            glow::RGBA,
            ty,
            glow::PixelUnpackData::Slice(None),
        );
        for (k, v) in [
            (glow::TEXTURE_MIN_FILTER, glow::LINEAR),
            (glow::TEXTURE_MAG_FILTER, glow::LINEAR),
            (glow::TEXTURE_WRAP_S, glow::CLAMP_TO_EDGE),
            (glow::TEXTURE_WRAP_T, glow::CLAMP_TO_EDGE),
        ] {
            gl.tex_parameter_i32(glow::TEXTURE_2D, k, v as i32);
        }
        let fbo = gl.create_framebuffer().map_err(err)?;
        gl.bind_framebuffer(glow::FRAMEBUFFER, Some(fbo));
        gl.framebuffer_texture_2d(
            glow::FRAMEBUFFER,
            glow::COLOR_ATTACHMENT0,
            glow::TEXTURE_2D,
            Some(tex),
            0,
        );
        let status = gl.check_framebuffer_status(glow::FRAMEBUFFER);
        gl.viewport(0, 0, w, h);
        gl.clear_color(0.0, 0.0, 0.0, 0.0);
        gl.clear(glow::COLOR_BUFFER_BIT);
        gl.bind_framebuffer(glow::FRAMEBUFFER, None);
        if status != glow::FRAMEBUFFER_COMPLETE {
            gl.delete_framebuffer(fbo);
            gl.delete_texture(tex);
            return Err(err(format!("framebuffer incomplete ({status:#x})")));
        }
        Ok(Target { tex, fbo })
    }

    unsafe fn drop_targets(&mut self) {
        for t in self.beams.take().into_iter().chain(self.trail.drain(..)) {
            self.gl.delete_framebuffer(t.fbo);
            self.gl.delete_texture(t.tex);
        }
    }

    unsafe fn resize(&mut self, w: i32, h: i32) -> Result<(), VisualizerError> {
        self.drop_targets();
        self.beams = Some(self.target(w, h, false)?);
        // Half floats keep the slow phosphor fade smooth; 8-bit targets as a fallback.
        let mut trail = Vec::new();
        for _ in 0..2 {
            let t = match self.target(w, h, self.trail_float) {
                Ok(t) => t,
                Err(_) if self.trail_float => {
                    self.trail_float = false;
                    self.target(w, h, false)?
                }
                Err(e) => return Err(e),
            };
            trail.push(t);
        }
        self.trail = trail;
        self.size = (w, h);
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    unsafe fn draw(
        &mut self,
        lines: &[Vec<[f32; 2]>],
        width: f32,
        fg: [f32; 4],
        bg: [f32; 3],
        lag: f32,
        split: f32,
        desktop: bool,
        fade: f32,
    ) {
        let gl = &self.gl;
        let (w, h) = self.size;
        let (Some(beams), [t0, t1]) = (&self.beams, self.trail.as_slice()) else {
            return;
        };

        // 1. beams
        self.vertices.clear();
        for line in lines {
            segment_quads(line, width, &mut self.vertices);
        }
        gl.bind_framebuffer(glow::FRAMEBUFFER, Some(beams.fbo));
        gl.viewport(0, 0, w, h);
        gl.clear_color(0.0, 0.0, 0.0, 0.0);
        gl.clear(glow::COLOR_BUFFER_BIT);
        gl.enable(glow::BLEND);
        gl.blend_func(glow::SRC_ALPHA, glow::ONE_MINUS_SRC_ALPHA);
        gl.use_program(Some(self.beam));
        gl.uniform_2_f32(
            gl.get_uniform_location(self.beam, "u_res").as_ref(),
            w as f32,
            h as f32,
        );
        gl.uniform_1_f32(
            gl.get_uniform_location(self.beam, "u_width").as_ref(),
            width,
        );
        gl.uniform_1_f32(
            gl.get_uniform_location(self.beam, "u_intensity").as_ref(),
            0.15,
        );
        gl.bind_vertex_array(Some(self.vao));
        gl.bind_buffer(glow::ARRAY_BUFFER, Some(self.vbo));
        let bytes = std::slice::from_raw_parts(
            self.vertices.as_ptr() as *const u8,
            self.vertices.len() * 4,
        );
        gl.buffer_data_u8_slice(glow::ARRAY_BUFFER, bytes, glow::STREAM_DRAW);
        gl.draw_arrays(
            glow::TRIANGLES,
            0,
            (self.vertices.len() / crate::beam::VERTEX_FLOATS) as i32,
        );
        gl.disable(glow::BLEND);

        // 2. persistence: old trail + new beams -> the other trail texture
        let (old, new) = if self.current == 0 {
            (t0, t1)
        } else {
            (t1, t0)
        };
        gl.bind_framebuffer(glow::FRAMEBUFFER, Some(new.fbo));
        gl.use_program(Some(self.persist));
        gl.active_texture(glow::TEXTURE0);
        gl.bind_texture(glow::TEXTURE_2D, Some(beams.tex));
        gl.active_texture(glow::TEXTURE1);
        gl.bind_texture(glow::TEXTURE_2D, Some(old.tex));
        gl.uniform_1_i32(gl.get_uniform_location(self.persist, "u_beams").as_ref(), 0);
        gl.uniform_1_i32(gl.get_uniform_location(self.persist, "u_old").as_ref(), 1);
        gl.uniform_4_f32(
            gl.get_uniform_location(self.persist, "u_fg").as_ref(),
            fg[0],
            fg[1],
            fg[2],
            fg[3],
        );
        gl.uniform_1_f32(gl.get_uniform_location(self.persist, "u_lag").as_ref(), lag);
        gl.uniform_1_f32(
            gl.get_uniform_location(self.persist, "u_split").as_ref(),
            split,
        );
        gl.bind_vertex_array(Some(self.empty_vao));
        gl.draw_arrays(glow::TRIANGLES, 0, 3);

        // 3. present
        gl.bind_framebuffer(glow::FRAMEBUFFER, None);
        gl.viewport(0, 0, w, h);
        gl.use_program(Some(self.present));
        gl.active_texture(glow::TEXTURE0);
        gl.bind_texture(glow::TEXTURE_2D, Some(new.tex));
        gl.uniform_1_i32(gl.get_uniform_location(self.present, "u_tex").as_ref(), 0);
        gl.uniform_3_f32(
            gl.get_uniform_location(self.present, "u_bg").as_ref(),
            bg[0],
            bg[1],
            bg[2],
        );
        gl.uniform_1_f32(
            gl.get_uniform_location(self.present, "u_desktop").as_ref(),
            if desktop { 1.0 } else { 0.0 },
        );
        gl.uniform_1_f32(
            gl.get_uniform_location(self.present, "u_fade").as_ref(),
            fade,
        );
        gl.draw_arrays(glow::TRIANGLES, 0, 3);
        self.current ^= 1;
    }
}

fn rgb(c: Rgb) -> [f32; 3] {
    [c.0 as f32 / 255.0, c.1 as f32 / 255.0, c.2 as f32 / 255.0]
}

/// Beam colour: the theme accent, pushed towards white where the beam is brightest
/// (the original's fg = (1, 2, 3) does the same for its blue).
fn beam_colour(c: Rgb) -> [f32; 4] {
    let [r, g, b] = rgb(c);
    [r * 2.6 + 0.35, g * 2.6 + 0.35, b * 2.6 + 0.35, 1.0]
}

// ------------------------------------------------------------------ main loop

/// Connect to the compositor: $WAYLAND_DISPLAY (or $WAYLAND_SOCKET), else "wayland-0" in
/// $XDG_RUNTIME_DIR, the same default as libwayland.
fn connect() -> Result<Connection, VisualizerError> {
    match Connection::connect_to_env() {
        Ok(c) => Ok(c),
        Err(e) => {
            let dir = std::env::var_os("XDG_RUNTIME_DIR")
                .ok_or_else(|| err(format!("no Wayland display: {e}")))?;
            let path = std::path::Path::new(&dir).join("wayland-0");
            let stream = std::os::unix::net::UnixStream::connect(&path)
                .map_err(|_| err(format!("no Wayland display: {e}")))?;
            Connection::from_socket(stream).map_err(|e| err(format!("no Wayland display: {e}")))
        }
    }
}

/// Run the GPU visualizer until it is closed (or for `frames` frames). Returns frames drawn.
pub fn run(opts: GpuOptions) -> Result<u64, VisualizerError> {
    let conn = connect()?;
    let (globals, mut queue) = registry_queue_init::<State>(&conn).map_err(err)?;
    let qh = queue.handle();
    let compositor: WlCompositor = globals
        .bind(&qh, 4..=6, ())
        .map_err(|e| err(format!("wl_compositor: {e}")))?;
    let surface = compositor.create_surface(&qh, ());
    let mut state = State::default();

    let mut toplevel: Option<XdgToplevel> = None;
    let mut _layer: Option<ZwlrLayerSurfaceV1> = None;
    let desktop = matches!(opts.surface, Surface::Desktop(_));
    match opts.surface {
        Surface::Window => {
            let base: XdgWmBase = globals
                .bind(&qh, 1..=5, ())
                .map_err(|e| err(format!("xdg_wm_base: {e}")))?;
            let xs = base.get_xdg_surface(&surface, &qh, ());
            let top = xs.get_toplevel(&qh, ());
            top.set_title("Music Visualizer".into());
            top.set_app_id("musicvisualizer".into());
            state.xdg_surface = Some(xs);
            toplevel = Some(top);
            if let Ok(seat) = globals.bind::<WlSeat, _, _>(&qh, 1..=7, ()) {
                let _ = seat;
            }
        }
        Surface::Desktop(height) => {
            let shell: ZwlrLayerShellV1 = globals
                .bind(&qh, 1..=4, ())
                .map_err(|e| err(format!("layer shell: {e}")))?;
            let layer = shell.get_layer_surface(
                &surface,
                None,
                Layer::Bottom,
                "musicvisualizer-desktop".into(),
                &qh,
                (),
            );
            layer.set_anchor(Anchor::Left | Anchor::Right | Anchor::Bottom);
            layer.set_size(0, height.max(40));
            layer.set_exclusive_zone(-1);
            // click-through: an empty input region
            let region = compositor.create_region(&qh, ());
            surface.set_input_region(Some(&region));
            region.destroy();
            _layer = Some(layer);
        }
    }
    surface.commit();
    while !state.configured && !state.closed {
        queue.blocking_dispatch(&mut state).map_err(err)?;
    }
    if state.closed {
        return Ok(0);
    }

    // ---- EGL + GLES 3
    let egl = egl::Instance::new(egl::Static);
    let display_ptr = conn.backend().display_ptr() as *mut c_void;
    const PLATFORM_WAYLAND_KHR: egl::Enum = 0x31D8;
    let display =
        unsafe { egl.get_platform_display(PLATFORM_WAYLAND_KHR, display_ptr, &[egl::ATTRIB_NONE]) }
            .ok()
            .or_else(|| unsafe { egl.get_display(display_ptr) })
            .ok_or_else(|| err("no EGL display"))?;
    egl.initialize(display)
        .map_err(|e| err(format!("EGL: {e}")))?;
    egl.bind_api(egl::OPENGL_ES_API).map_err(err)?;
    let attrs = [
        egl::RED_SIZE,
        8,
        egl::GREEN_SIZE,
        8,
        egl::BLUE_SIZE,
        8,
        egl::ALPHA_SIZE,
        8,
        egl::SURFACE_TYPE,
        egl::WINDOW_BIT,
        egl::RENDERABLE_TYPE,
        egl::OPENGL_ES3_BIT,
        egl::NONE,
    ];
    let config = egl
        .choose_first_config(display, &attrs)
        .map_err(err)?
        .ok_or_else(|| err("no EGL config for OpenGL ES 3"))?;
    let context = egl
        .create_context(
            display,
            config,
            None,
            &[egl::CONTEXT_MAJOR_VERSION, 3, egl::NONE],
        )
        .map_err(|e| err(format!("OpenGL ES 3 context: {e}")))?;
    let (mut w, mut h) = state.size;
    state.resized = false;
    let wl_egl = WlEglSurface::new(surface.id(), w, h).map_err(err)?;
    let egl_surface = unsafe {
        egl.create_window_surface(display, config, wl_egl.ptr() as egl::NativeWindowType, None)
    }
    .map_err(err)?;
    egl.make_current(display, Some(egl_surface), Some(egl_surface), Some(context))
        .map_err(err)?;
    let _ = egl.swap_interval(display, 0); // paced by frame callbacks instead
    let gl = unsafe {
        glow::Context::from_loader_function(|s| {
            egl.get_proc_address(s)
                .map_or(std::ptr::null(), |p| p as *const c_void)
        })
    };
    let mut renderer = unsafe { Renderer::new(gl)? };
    unsafe { renderer.resize(w, h)? };

    // ---- audio
    let buffer = Arc::new(SampleBuffer::new(INPUT_LEN * 2));
    let mut capture = if opts.stdin {
        Capture::from_reader(std::io::stdin(), buffer.clone(), "stdin")?
    } else {
        Capture::start(
            CaptureCommand::for_backend(opts.config.capture, opts.config.sample_rate),
            buffer.clone(),
        )?
    };
    let mut audio = AudioProcessor::new();
    let mut theme = ThemeWatcher::new(opts.theme.clone().or_else(default_palette_path));
    let mut layout = opts.layout;
    let mut fullscreen = false;
    let mut last = Instant::now();
    let mut drawn = 0u64;
    let mut fade = if desktop { 0.0f32 } else { 1.0 };

    let result = loop {
        // keys (window)
        for key in std::mem::take(&mut state.keys) {
            match key {
                KEY_ESC | KEY_Q => state.closed = true,
                KEY_M | KEY_TAB => layout = layout.next(),
                KEY_F => {
                    if let Some(top) = &toplevel {
                        if fullscreen {
                            top.unset_fullscreen()
                        } else {
                            top.set_fullscreen(None)
                        }
                        fullscreen = !fullscreen;
                    }
                }
                _ => {}
            }
        }
        if state.closed {
            break Ok(drawn);
        }
        if state.resized {
            state.resized = false;
            (w, h) = state.size;
            wl_egl.resize(w, h, 0, 0);
            if let Err(e) = unsafe { renderer.resize(w, h) } {
                break Err(e);
            }
        }
        theme.poll();
        let pal = theme.palette();

        if let Some(samples) = buffer
            .latest(INPUT_LEN)
            .or_else(|| Some(vec![0.0; INPUT_LEN]))
        {
            audio.process(&samples);
        }
        let now = Instant::now();
        let dt = now.duration_since(last).as_secs_f32().clamp(0.001, 0.25);
        last = now;
        // Desktop: the beams fade in with the music and out in silence.
        if desktop {
            let target = audio.level.min(1.0);
            fade += (target - fade) * (dt * 4.0).min(1.0);
        }
        let lines = polylines(&audio, layout, w as f32, h as f32);
        let split = if layout == Layout::Beams { 0.5 } else { 2.0 };
        unsafe {
            renderer.draw(
                &lines,
                beam_width(w as f32, h as f32),
                beam_colour(pal.primary),
                rgb(pal.background),
                persistence(dt),
                split,
                desktop,
                fade,
            );
        }
        surface.frame(&qh, ());
        if let Err(e) = egl.swap_buffers(display, egl_surface) {
            break Err(err(format!("swap: {e}")));
        }
        drawn += 1;
        if opts.frames.is_some_and(|n| drawn >= n) {
            break Ok(drawn);
        }
        state.frame_done = false;
        let wait_start = Instant::now();
        while !state.frame_done && !state.closed {
            if let Err(e) = queue.blocking_dispatch(&mut state) {
                return Err(err(e));
            }
            // a frame callback can be late (or never come for a hidden surface): fine
            if wait_start.elapsed() > Duration::from_secs(3600) {
                break;
            }
        }
    };
    capture.stop();
    let _ = egl.make_current(display, None, None, None);
    let _ = egl.destroy_surface(display, egl_surface);
    let _ = egl.destroy_context(display, context);
    drop(wl_egl);
    result
}
