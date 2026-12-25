use std::ffi::{CStr, CString};
use std::os::raw::c_void;
use std::ptr;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use clap::ValueEnum;
use gtk::prelude::*;
use gtk4 as gtk;

use fft_plug::dsp::DEFAULT_MIN_DB;
use fft_plug::pipeline::{ActivityState, Pipeline};

mod color;

const FLOATS_PER_VERTEX: usize = 6;
const FADE_EPSILON: f32 = 0.002;
const MIN_VISUAL_INTERPOLATION_SECONDS: f32 = 0.008;
const MAX_VISUAL_INTERPOLATION_SECONDS: f32 = 0.05;
const INTERPOLATION_INTERVAL_FRACTION: f32 = 0.9;
const SLEEP_FADE_SECONDS: f32 = 0.12;
const RAINBOW_DECAY_RATE: f32 = 0.35;
const HIGHLIGHT_HEIGHT: f32 = 0.018;
// AI Fix - 2026-12-01 13:43 - 限制满幅柱体高度为屏幕高度的 80%
const BAR_MAX_HEIGHT_FRACTION: f32 = 0.8;
// Debug: 2026-12-12 19:43 - 每对频段中心之间细分为 12 段
const AREA_STEPS: usize = 12;
const MAX_EXPECTED_BANDS: usize = 128;
// Debug: 2026-12-12 19:40 - 仅用于面积图的频率与视觉增益（Hz, dB）
const AREA_EQ: &[(f32, f32)] = &[
    // Debug: 2026-12-12 19:43 - 低音和低中音视觉补偿减半，300 Hz 处归零
    (20.0, 1.5),
    (60.0, 2.5),
    (150.0, 1.5),
    (300.0, 0.0),
    (2000.0, 0.0),
    (4000.0, 4.0),
    (8000.0, 8.0),
    (12000.0, 10.0),
    (16000.0, 12.0),
    (20000.0, 10.0),
];

fn smooth_fraction(t: f32) -> f32 {
    let t = finite_level(t);
    t * t * (3.0 - 2.0 * t)
}

fn area_response(hz: f32, level: f32) -> (f32, f32) {
    let level = finite_level(level);
    if !hz.is_finite() || hz <= 0.0 {
        return (level, 0.0);
    }
    let i = AREA_EQ
        .partition_point(|&(f, _)| f < hz)
        .clamp(1, AREA_EQ.len() - 1);
    let (lo, a) = AREA_EQ[i - 1];
    let (hi, b) = AREA_EQ[i];
    let gain = a + (b - a) * smooth_fraction((hz / lo).log2() / (hi / lo).log2());
    // -54 dB 以下不补偿，-42 dB 以上全量补偿。
    let gate = smooth_fraction((level - 0.1) / 0.2);
    let boosted = finite_level(level + gain * gate / -DEFAULT_MIN_DB);
    // 2–16 kHz 逐渐增加原始峰值占比，保留部分五点平滑。
    let detail = 0.55 * smooth_fraction((hz / 2000.0).log2() / 3.0);
    (boosted, detail)
}

const VERTEX_SHADER: &str = "#version 330 core\nlayout(location = 0) in vec2 a_position;\nlayout(location = 1) in vec4 a_color;\nout vec4 v_color;\nvoid main() {\n    gl_Position = vec4(a_position, 0.0, 1.0);\n    v_color = a_color;\n}\n";
// Debug: 2026-12-12 19:17 - 按物理像素计算轮廓法向距离，合并渐变与抗锯齿高光
const FRAGMENT_SHADER: &str = r#"#version 330 core
in vec4 v_color;
out vec4 color;
// Debug: 2026-12-12 19:21 - 内侧光晕随低频轻微增强
uniform vec4 area; // viewport height, logical pixel scale, lifecycle alpha, bass pulse
void main() {
    if (area.x == 0.0) {
        color = vec4(v_color.rgb * v_color.a, v_color.a);
        return;
    }
    // Both vertices of a column carry its normalized height in the alpha slot.
    // Debug: 2026-12-25 16:53 - 负视口高度标记 Curve，复用轮廓法向距离
    float top = v_color.a * abs(area.x);
    float dy = top - gl_FragCoord.y;
    float distanceIn = dy / length(vec2(dFdx(top), 1.0));
    if (area.x < 0.0) {
        float radius = 1.5 * area.y;
        float a = area.z * (1.0 - smoothstep(radius - 0.5, radius + 0.5, abs(distanceIn)));
        color = vec4(v_color.rgb * a, a);
        return;
    }
    float coverage = smoothstep(-0.5, 0.5, distanceIn);
    float rim = 1.0 - smoothstep(2.0 * area.y - 0.5, 2.0 * area.y + 0.5, distanceIn);
    float t = clamp(gl_FragCoord.y / max(top, 0.5), 0.0, 1.0);
    float opacity = mix(0.03 + 0.52 * t * t, 0.84, rim);
    vec3 rgb = mix(v_color.rgb * mix(0.72, 1.0, t), mix(v_color.rgb, vec3(1.0), 0.22), rim);
    float glow = 1.0 - smoothstep(0.0, 14.0 * area.y, distanceIn);
    rgb = mix(rgb, vec3(1.0), glow * 0.12 + area.w * 0.06);
    opacity += (1.0 - opacity) * glow * (0.18 + 0.08 * area.w);
    float a = opacity * coverage * area.z;
    color = vec4(rgb * a, a);
}
"#;

/// GL 后端标识，用于区分驱动层与 GTK/EGL 层问题。
#[derive(Clone, Debug, Default)]
pub struct GlInfo {
    pub vendor: String,
    pub renderer: String,
    pub version: String,
}

/// 读取一个 GL 字符串；上下文未 current 或驱动返回 NULL 时得到空串。
fn gl_string(name: gl::types::GLenum) -> String {
    // SAFETY: `name` is one of the GL string enums and the caller has made the GLArea context
    // current; GetString returns a driver-owned NUL-terminated string or NULL.
    unsafe {
        let value = gl::GetString(name);
        if value.is_null() {
            return String::new();
        }
        CStr::from_ptr(value.cast()).to_string_lossy().into_owned()
    }
}

#[derive(Clone, Copy, Debug, ValueEnum)]
pub enum RenderMode {
    Area,
    Bars,
    Curve,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RenderStats {
    pub frames: u64,
    pub logical_width: i32,
    pub logical_height: i32,
    pub scale_factor: i32,
    /// Age of the most recent frame drawn since the last realize; `None` before the first frame
    /// and after `unrealize`, so a stalled renderer is distinguishable from a cold one.
    pub frame_age_ms: Option<u64>,
}

// Debug: 2026-12-25 16:53 - 保留旧配色与固定 EQ 的独立对照
#[derive(Clone, Copy)]
pub struct VisualOptions {
    pub classic: bool,
    pub area_eq: bool,
}

pub struct GlRenderer {
    visual: VisualOptions,
    onset_flux: f32,
    program: u32,
    area_uniform: i32,
    vao: u32,
    vbo: u32,
    vertex_count: i32,
    vertex_data: Vec<f32>,
    displayed_levels: Vec<f32>,
    // Debug: 2026-12-12 19:21 - 仅保留一帧后层高度和低频包络
    trail_levels: Vec<f32>,
    area_detail: Vec<f32>,
    bass_bands: usize,
    bass_pulse: f32,
    previous_levels: Vec<f32>,
    current_levels: Vec<f32>,
    snapshot_age: f32,
    // AI Fix - 2026-11-16 10:43 - 按 Renderer 实际观察到的 snapshot 节奏平滑柱高
    interpolation_seconds: f32,
    last_snapshot_at: Option<Instant>,
    last_frame: Option<Instant>,
    last_snapshot: u64,
    last_activity: ActivityState,
    lifecycle_alpha: f32,
    rainbow_phase: f32,
    ready: bool,
    render_frames: u64,
    logical_width: i32,
    logical_height: i32,
    scale_factor: i32,
}

impl GlRenderer {
    pub fn new() -> Self {
        Self::with_options(VisualOptions {
            classic: false,
            area_eq: true,
        })
    }

    pub fn with_options(visual: VisualOptions) -> Self {
        Self {
            visual,
            onset_flux: 0.0,
            program: 0,
            area_uniform: -1,
            vao: 0,
            vbo: 0,
            vertex_count: 0,
            vertex_data: Vec::with_capacity(
                (3 + AREA_STEPS * MAX_EXPECTED_BANDS) * 4 * FLOATS_PER_VERTEX,
            ),
            displayed_levels: Vec::with_capacity(64),
            trail_levels: Vec::with_capacity(64),
            area_detail: Vec::with_capacity(64),
            bass_bands: 0,
            bass_pulse: 0.0,
            previous_levels: Vec::with_capacity(64),
            current_levels: Vec::with_capacity(64),
            snapshot_age: 0.0,
            interpolation_seconds: MIN_VISUAL_INTERPOLATION_SECONDS,
            last_snapshot_at: None,
            last_frame: None,
            last_snapshot: 0,
            last_activity: ActivityState::Sleeping,
            lifecycle_alpha: 0.0,
            rainbow_phase: 0.0,
            ready: false,
            render_frames: 0,
            logical_width: 0,
            logical_height: 0,
            scale_factor: 1,
        }
    }

    pub fn realize(&mut self, area: &gtk::GLArea) -> Result<(), String> {
        area.make_current();
        // AI Fix - 2026-11-20 10:36 - 保留 GtkGLArea 的原始 GError 并给出可操作提示，避免丢失 EGL/驱动层症状
        if let Some(error) = area.error() {
            return Err(format!(
                "GtkGLArea could not create an OpenGL context: {error}\n\
                 hint: the GPU/driver must provide OpenGL 3.3 and a usable EGL config; \
                 `GDK_DEBUG=opengl` prints GDK's EGL diagnostics"
            ));
        }
        gl::load_with(load_gl_symbol);

        let program = create_program()?;
        let mut vao = 0;
        let mut vbo = 0;
        // SAFETY: GTK has made the GLArea context current and the generated handles are owned by
        // this renderer until unrealize. All pointers reference the local scalar values required by GL.
        unsafe {
            self.area_uniform = gl::GetUniformLocation(program, c"area".as_ptr());
            gl::GenVertexArrays(1, &mut vao);
            gl::GenBuffers(1, &mut vbo);
            gl::BindVertexArray(vao);
            gl::BindBuffer(gl::ARRAY_BUFFER, vbo);
            gl::BufferData(gl::ARRAY_BUFFER, 0, ptr::null(), gl::DYNAMIC_DRAW);
            let stride = (FLOATS_PER_VERTEX * std::mem::size_of::<f32>()) as i32;
            gl::EnableVertexAttribArray(0);
            gl::VertexAttribPointer(0, 2, gl::FLOAT, gl::FALSE, stride, ptr::null());
            gl::EnableVertexAttribArray(1);
            gl::VertexAttribPointer(
                1,
                4,
                gl::FLOAT,
                gl::FALSE,
                stride,
                (2 * std::mem::size_of::<f32>()) as *const c_void,
            );
            gl::BindVertexArray(0);
        }
        self.program = program;
        self.vao = vao;
        self.vbo = vbo;
        self.ready = vao != 0 && vbo != 0;
        if !self.ready {
            self.delete_resources();
            return Err("OpenGL vertex array or buffer could not be created".to_string());
        }
        Ok(())
    }

    /// 读取当前 GL 上下文的 vendor/renderer/version；仅在真正初始化出上下文后调用。
    pub fn gl_info(&self, area: &gtk::GLArea) -> GlInfo {
        area.make_current();
        GlInfo {
            vendor: gl_string(gl::VENDOR),
            renderer: gl_string(gl::RENDERER),
            version: gl_string(gl::VERSION),
        }
    }

    pub fn unrealize(&mut self, area: &gtk::GLArea) {
        area.make_current();
        self.delete_resources();
        self.last_frame = None;
        self.lifecycle_alpha = 0.0;
        self.snapshot_age = 0.0;
        self.interpolation_seconds = MIN_VISUAL_INTERPOLATION_SECONDS;
        self.last_snapshot_at = None;
        self.last_activity = ActivityState::Sleeping;
        self.logical_width = 0;
        self.logical_height = 0;
        self.scale_factor = 1;
    }

    pub fn render(&mut self, area: &gtk::GLArea, pipeline: &Pipeline, mode: RenderMode) -> bool {
        if !self.ready {
            return false;
        }

        self.render_frames = self.render_frames.saturating_add(1);
        let now = Instant::now();
        let elapsed = self
            .last_frame
            .replace(now)
            .map(|last| now.saturating_duration_since(last))
            .unwrap_or(Duration::from_millis(16))
            .min(Duration::from_millis(100));
        let activity = pipeline.activity_state();
        self.update_target(pipeline, now, mode);
        self.advance_levels(elapsed.as_secs_f32(), activity);

        self.logical_width = area.width();
        self.logical_height = area.height();
        self.scale_factor = area.scale_factor();
        let width = self.logical_width.saturating_mul(self.scale_factor);
        let height = self.logical_height.saturating_mul(self.scale_factor);
        if width <= 0 || height <= 0 {
            return activity != ActivityState::Sleeping || !self.fade_is_complete();
        }

        self.vertex_data.clear();
        let lifecycle_alpha = self.lifecycle_alpha;
        match mode {
            RenderMode::Area => {
                self.advance_area(elapsed.as_secs_f32(), activity);
                self.build_area(true);
                self.build_area(false);
            }
            RenderMode::Bars => self.build_bars(lifecycle_alpha),
            RenderMode::Curve => self.build_strip(false, true),
        }

        // SAFETY: render is called by GtkGLArea while its context is current. The vertex slice is
        // immutable for the duration of BufferData and its byte length fits in GL's pointer-sized API.
        unsafe {
            gl::Viewport(0, 0, width, height);
            gl::ClearColor(0.0, 0.0, 0.0, 0.0);
            gl::Clear(gl::COLOR_BUFFER_BIT);
            gl::Enable(gl::BLEND);
            // Premultiplied-alpha blend to match the fragment shader output.
            gl::BlendFunc(gl::ONE, gl::ONE_MINUS_SRC_ALPHA);
            gl::UseProgram(self.program);
            gl::BindVertexArray(self.vao);
            gl::BindBuffer(gl::ARRAY_BUFFER, self.vbo);
            gl::BufferData(
                gl::ARRAY_BUFFER,
                (self.vertex_data.len() * std::mem::size_of::<f32>()) as isize,
                self.vertex_data.as_ptr().cast(),
                gl::STREAM_DRAW,
            );
            // Debug: 2026-12-12 19:21 - 同一缓冲区内先画淡色后层，再覆盖主波
            if self.vertex_count > 0 {
                match mode {
                    RenderMode::Area => {
                        let strip = self.vertex_count / 2;
                        for (start, opacity) in [(0, 0.36), (strip, 1.0)] {
                            gl::Uniform4f(
                                self.area_uniform,
                                height as f32,
                                self.scale_factor as f32,
                                lifecycle_alpha * opacity,
                                self.bass_pulse,
                            );
                            gl::DrawArrays(gl::TRIANGLE_STRIP, start, strip);
                        }
                    }
                    // Debug: 2026-12-25 16:53 - Curve 用独立抗锯齿条带，透明度跟随生命周期
                    RenderMode::Curve => {
                        gl::Uniform4f(
                            self.area_uniform,
                            -(height as f32),
                            self.scale_factor as f32,
                            lifecycle_alpha,
                            0.0,
                        );
                        gl::DrawArrays(gl::TRIANGLE_STRIP, 0, self.vertex_count);
                    }
                    RenderMode::Bars => {
                        gl::Uniform4f(self.area_uniform, 0.0, 0.0, 0.0, 0.0);
                        gl::DrawArrays(gl::TRIANGLES, 0, self.vertex_count);
                    }
                }
            }
            gl::BindVertexArray(0);
            gl::UseProgram(0);
        }

        activity != ActivityState::Sleeping || !self.fade_is_complete()
    }

    pub fn stats(&self) -> RenderStats {
        RenderStats {
            frames: self.render_frames,
            logical_width: self.logical_width,
            logical_height: self.logical_height,
            scale_factor: self.scale_factor,
            frame_age_ms: self
                .last_frame
                .map(|last| u64::try_from(last.elapsed().as_millis()).unwrap_or(u64::MAX)),
        }
    }

    fn update_target(&mut self, pipeline: &Pipeline, now: Instant, mode: RenderMode) {
        let Some(snapshot) = pipeline.latest_snapshot() else {
            return;
        };
        if snapshot.frame_index == self.last_snapshot {
            return;
        }
        // Debug: 2026-12-25 16:53 - 只消费最新瞬态包络，不重复触发
        self.onset_flux = finite_level(snapshot.onset_flux);
        self.last_snapshot = snapshot.frame_index;
        self.note_snapshot_arrival(now);
        self.bass_bands = snapshot
            .bands
            .partition_point(|band| band.center_hz <= 160.0);
        self.displayed_levels.resize(snapshot.bands.len(), 0.0);
        self.previous_levels.resize(snapshot.bands.len(), 0.0);
        self.previous_levels.copy_from_slice(&self.displayed_levels);
        self.current_levels.clear();
        // Debug: 2026-12-12 19:40 - 每份快照只计算一次，两层共用显示补偿
        self.area_detail.clear();
        for band in &snapshot.bands {
            let mut level = finite_level(band.normalized_level);
            if matches!(mode, RenderMode::Area) {
                let (boosted, detail) = area_response(band.center_hz, level);
                if self.visual.area_eq {
                    level = boosted;
                }
                self.area_detail.push(detail);
            }
            self.current_levels.push(level);
        }
        self.snapshot_age = 0.0;
    }

    fn note_snapshot_arrival(&mut self, now: Instant) {
        if let Some(previous) = self.last_snapshot_at.replace(now) {
            let interval = now.saturating_duration_since(previous).as_secs_f32();
            self.interpolation_seconds = adaptive_interpolation_seconds(interval);
        }
    }

    fn advance_levels(&mut self, elapsed_seconds: f32, activity: ActivityState) {
        let elapsed_seconds = elapsed_seconds.max(0.0);
        let phase_elapsed = match activity {
            ActivityState::Active => elapsed_seconds,
            ActivityState::Decaying => elapsed_seconds * RAINBOW_DECAY_RATE,
            ActivityState::Sleeping => 0.0,
        };
        self.rainbow_phase = color::advance_phase(
            self.rainbow_phase,
            phase_elapsed,
            color::RAINBOW_CYCLE_SECONDS,
        );
        if self.last_activity == ActivityState::Sleeping && activity == ActivityState::Active {
            self.previous_levels.clone_from(&self.displayed_levels);
            self.snapshot_age = 0.0;
        }

        if activity == ActivityState::Sleeping {
            let alpha = response_alpha(elapsed_seconds, SLEEP_FADE_SECONDS);
            for displayed in &mut self.displayed_levels {
                *displayed = (*displayed + (0.0 - *displayed) * alpha).clamp(0.0, 1.0);
            }
        } else {
            self.snapshot_age =
                (self.snapshot_age + elapsed_seconds).min(self.interpolation_seconds);
            let interpolation = (self.snapshot_age / self.interpolation_seconds).clamp(0.0, 1.0);
            for (index, displayed) in self.displayed_levels.iter_mut().enumerate() {
                let previous = self.previous_levels.get(index).copied().unwrap_or(0.0);
                let current = self.current_levels.get(index).copied().unwrap_or(0.0);
                *displayed = (previous + (current - previous) * interpolation).clamp(0.0, 1.0);
            }
        }

        let target_alpha = if activity == ActivityState::Active {
            0.92
        } else {
            0.0
        };
        let alpha_time = if target_alpha > self.lifecycle_alpha {
            MIN_VISUAL_INTERPOLATION_SECONDS
        } else {
            SLEEP_FADE_SECONDS
        };
        let alpha = response_alpha(elapsed_seconds, alpha_time);
        self.lifecycle_alpha = (self.lifecycle_alpha
            + (target_alpha - self.lifecycle_alpha) * alpha.clamp(0.0, 1.0))
        .clamp(0.0, 1.0);
        self.last_activity = activity;
    }

    fn fade_is_complete(&self) -> bool {
        self.lifecycle_alpha <= FADE_EPSILON
            && self
                .displayed_levels
                .iter()
                .all(|level| *level <= FADE_EPSILON)
    }

    // Debug: 2026-12-12 19:17 - 柱状图保留原有三点平滑
    fn smoothed_level(&self, index: usize) -> f32 {
        let levels = &self.displayed_levels;
        let current = finite_level(levels[index]);
        let previous = finite_level(levels[index.saturating_sub(1)]);
        let next = finite_level(levels[(index + 1).min(levels.len() - 1)]);
        (previous + 12.0 * current + next) / 14.0
    }

    // Debug: 2026-12-12 19:21 - 独立于帧率的拖尾与低频响应，不改变主波高度
    fn advance_area(&mut self, dt: f32, activity: ActivityState) {
        if self.trail_levels.len() != self.displayed_levels.len() {
            self.trail_levels.clear();
            self.trail_levels.resize(self.displayed_levels.len(), 0.0);
            self.bass_pulse = 0.0;
        }
        if activity == ActivityState::Sleeping && self.fade_is_complete() {
            self.onset_flux = 0.0;
            self.trail_levels.fill(0.0);
            self.bass_pulse = 0.0;
            return;
        }
        let follow = response_alpha(dt, 0.14);
        for (trail, level) in self.trail_levels.iter_mut().zip(&self.displayed_levels) {
            *trail += (0.9 * finite_level(*level) - *trail) * follow;
        }
        let bass = self
            .displayed_levels
            .iter()
            .take(self.bass_bands)
            .copied()
            .map(finite_level)
            .fold(0.0_f32, f32::max);
        let target = if activity == ActivityState::Active {
            // Debug: 2026-12-25 16:53 - 光晕与流速共同响应低音和谱通量
            let strength = ((bass - 0.25) / 0.55).clamp(0.0, 1.0);
            if self.visual.classic {
                strength
            } else {
                0.5 * (strength + self.onset_flux)
            }
        } else {
            0.0
        };
        let time = if target > self.bass_pulse {
            0.045
        } else {
            0.22
        };
        self.bass_pulse += (target - self.bass_pulse) * response_alpha(dt, time);
        if activity == ActivityState::Active {
            self.rainbow_phase = color::advance_phase(
                self.rainbow_phase,
                dt * 0.35 * self.bass_pulse,
                color::RAINBOW_CYCLE_SECONDS,
            );
        }
    }

    // Debug: 2026-12-12 19:17 - 五点二项式平滑，边缘复制首尾频段
    fn area_level(levels: &[f32], i: usize) -> f32 {
        let at = |j: usize| finite_level(levels[j.min(levels.len() - 1)]);
        (at(i.saturating_sub(2))
            + 4.0 * at(i.saturating_sub(1))
            + 6.0 * at(i)
            + 4.0 * at(i + 1)
            + at(i + 2))
            / 16.0
    }

    // Debug: 2026-12-25 16:53 - 三种几何共用同一色环
    fn rgb(&self, x: f32, phase: f32) -> [f32; 3] {
        let position = (x + 1.0) * 0.5;
        if self.visual.classic {
            color::hue_to_rgb(
                color::hue_at(position, phase),
                color::RAINBOW_SATURATION + 0.09 * self.bass_pulse,
                color::RAINBOW_LIGHTNESS,
            )
        } else {
            color::rainbow_rgb(position, phase)
        }
    }

    fn area_column(&mut self, x: f32, level: f32, phase: f32) {
        let rgb = self.rgb(x, phase);
        let height = BAR_MAX_HEIGHT_FRACTION * finite_level(level);
        let data = [rgb[0], rgb[1], rgb[2], height];
        self.push_vertex(x, -1.0, data);
        self.push_vertex(x, -1.0 + 2.0 * height, data);
    }

    // 单调 Hermite 插值，首尾半个频段延伸到屏幕边缘
    fn build_area(&mut self, trail: bool) {
        self.build_strip(trail, false);
    }

    // Debug: 2026-12-25 16:53 - 共享 Hermite 轮廓，Curve 在两侧保留抗锯齿覆盖
    fn build_strip(&mut self, trail: bool, curve: bool) {
        let start = self.vertex_data.len();
        let phase = self.rainbow_phase + if trail { 15.0 / 360.0 } else { 0.0 };
        // Debug: 2026-12-12 19:40 - 高频保留窄峰，低频和中频沿用五点平滑
        let level = |r: &Self, i: usize| {
            let levels = if trail {
                &r.trail_levels
            } else {
                &r.displayed_levels
            };
            let smooth = Self::area_level(levels, i);
            let detail = r.area_detail.get(i).copied().unwrap_or_default();
            smooth + (finite_level(levels[i]) - smooth) * detail
        };
        let count = self.displayed_levels.len();
        if count == 0 {
            self.vertex_count = 0;
            return;
        }
        let width = 2.0 / count as f32;
        let mut left = level(self, 0);
        let mut slope = 0.0;
        self.area_column(-1.0, left, phase);
        self.area_column(-1.0 + 0.5 * width, left, phase);
        for i in 1..count {
            let right = level(self, i);
            let delta = right - left;
            let next = level(self, (i + 1).min(count - 1)) - right;
            // 同向斜率取调和平均，局部极值处切线水平。
            let end_slope = if delta * next > 0.0 {
                2.0 * delta * next / (delta + next)
            } else {
                0.0
            };
            for step in 1..=AREA_STEPS {
                let t = step as f32 / AREA_STEPS as f32;
                let x = -1.0 + (i as f32 - 0.5 + t) * width;
                let y = left
                    + t * t * (3.0 - 2.0 * t) * delta
                    + t * (1.0 - t) * ((1.0 - t) * slope - t * end_slope);
                self.area_column(x, y.clamp(left.min(right), left.max(right)), phase);
            }
            left = right;
            slope = end_slope;
        }
        self.area_column(1.0, left, phase);

        // Debug: 2026-12-12 19:17 - 为外侧半像素覆盖留空间，陡坡按屏幕斜率扩展
        let stride = FLOATS_PER_VERTEX;
        let w = (self.logical_width * self.scale_factor).max(1) as f32;
        let h = (self.logical_height * self.scale_factor).max(1) as f32;
        if curve {
            for column in self.vertex_data[start..].chunks_exact_mut(2 * stride) {
                column[1] = column[stride + 1];
            }
        }
        for i in (start + stride..self.vertex_data.len() - 2 * stride).step_by(2 * stride) {
            let j = i + 2 * stride;
            let dx = (self.vertex_data[j] - self.vertex_data[i]) * w;
            let dy = self.vertex_data[j + 5] - self.vertex_data[i + 5];
            let pad = 1.0 / h + 2.0 * dy.abs() / dx.max(f32::EPSILON);
            let pad = if curve {
                pad * (3.0 * self.scale_factor as f32 + 1.0)
            } else {
                pad
            };
            for k in [i, j] {
                let top = -1.0 + 2.0 * self.vertex_data[k + 5];
                if curve {
                    let bottom = k + 1 - stride;
                    self.vertex_data[bottom] = self.vertex_data[bottom].min((top - pad).max(-1.0));
                }
                self.vertex_data[k + 1] = self.vertex_data[k + 1].max((top + pad).min(1.0));
            }
        }
        self.vertex_count = (self.vertex_data.len() / stride) as i32;
    }

    fn build_bars(&mut self, lifecycle_alpha: f32) {
        let count = self.displayed_levels.len();
        if count == 0 {
            self.vertex_count = 0;
            return;
        }
        let lifecycle_alpha = finite_level(lifecycle_alpha);
        let width = 2.0 / count as f32;
        let gap = (width * 0.18).min(0.025);
        for index in 0..self.displayed_levels.len() {
            let level = self.smoothed_level(index);
            // AI Fix - 2026-12-01 11:05 - 每根柱子围绕自身中心收窄 5%
            let color_left = -1.0 + index as f32 * width + gap * 0.5;
            let color_right = -1.0 + (index + 1) as f32 * width - gap * 0.5;
            let inset = (color_right - color_left) * 0.025;
            let left = color_left + inset;
            let right = color_right - inset;
            let bottom = -1.0;
            let top = bottom + 2.0 * BAR_MAX_HEIGHT_FRACTION * finite_level(level);

            let left_rgb = self.rgb(color_left, self.rainbow_phase);
            let right_rgb = self.rgb(color_right, self.rainbow_phase);
            let left_bottom =
                material_color(left_rgb, 0.72, color::MATERIAL_ALPHA * lifecycle_alpha);
            let right_bottom =
                material_color(right_rgb, 0.72, color::MATERIAL_ALPHA * lifecycle_alpha);
            let left_top = material_color(left_rgb, 1.0, color::MATERIAL_ALPHA * lifecycle_alpha);
            let right_top = material_color(right_rgb, 1.0, color::MATERIAL_ALPHA * lifecycle_alpha);
            self.push_vertex(left, bottom, left_bottom);
            self.push_vertex(right, bottom, right_bottom);
            self.push_vertex(right, top, right_top);
            self.push_vertex(left, bottom, left_bottom);
            self.push_vertex(right, top, right_top);
            self.push_vertex(left, top, left_top);

            if top > bottom {
                let highlight_bottom = (top - HIGHLIGHT_HEIGHT).max(bottom);
                let left_highlight =
                    material_color(left_rgb, 1.0, color::HIGHLIGHT_ALPHA * lifecycle_alpha);
                let right_highlight =
                    material_color(right_rgb, 1.0, color::HIGHLIGHT_ALPHA * lifecycle_alpha);
                self.push_vertex(left, highlight_bottom, left_highlight);
                self.push_vertex(right, highlight_bottom, right_highlight);
                self.push_vertex(right, top, right_highlight);
                self.push_vertex(left, highlight_bottom, left_highlight);
                self.push_vertex(right, top, right_highlight);
                self.push_vertex(left, top, left_highlight);
            }
        }
        self.vertex_count = (self.vertex_data.len() / FLOATS_PER_VERTEX) as i32;
    }

    fn push_vertex(&mut self, x: f32, y: f32, color: [f32; 4]) {
        self.vertex_data.extend_from_slice(&[
            finite_coordinate(x),
            finite_coordinate(y),
            finite_level(color[0]),
            finite_level(color[1]),
            finite_level(color[2]),
            finite_level(color[3]),
        ]);
    }

    fn delete_resources(&mut self) {
        // SAFETY: delete calls are made only while the GLArea context is current; zero handles are
        // skipped because they are the sentinel used before realization.
        unsafe {
            if self.vbo != 0 {
                gl::DeleteBuffers(1, &self.vbo);
            }
            if self.vao != 0 {
                gl::DeleteVertexArrays(1, &self.vao);
            }
            if self.program != 0 {
                gl::DeleteProgram(self.program);
            }
        }
        self.program = 0;
        self.vao = 0;
        self.vbo = 0;
        self.vertex_count = 0;
        self.ready = false;
    }
}

impl Default for GlRenderer {
    fn default() -> Self {
        Self::new()
    }
}

fn create_program() -> Result<u32, String> {
    let vertex = compile_shader(gl::VERTEX_SHADER, VERTEX_SHADER)
        .map_err(|error| format!("vertex shader compilation failed: {error}"))?;
    let fragment = match compile_shader(gl::FRAGMENT_SHADER, FRAGMENT_SHADER) {
        Ok(fragment) => fragment,
        Err(error) => {
            // SAFETY: vertex is a valid shader handle in the current context.
            unsafe { gl::DeleteShader(vertex) };
            return Err(format!("fragment shader compilation failed: {error}"));
        }
    };
    // SAFETY: shader handles came from successful compilation and are valid in the current context.
    let program = unsafe { gl::CreateProgram() };
    if program == 0 {
        // SAFETY: both handles are owned locally and can be released in the current context.
        unsafe {
            gl::DeleteShader(vertex);
            gl::DeleteShader(fragment);
        }
        return Err("OpenGL program object could not be created".to_string());
    }
    // SAFETY: all handles are valid and the program is current-context state.
    unsafe {
        gl::AttachShader(program, vertex);
        gl::AttachShader(program, fragment);
        gl::LinkProgram(program);
        gl::DeleteShader(vertex);
        gl::DeleteShader(fragment);
    }
    let mut linked = 0;
    // SAFETY: linked is a valid output pointer for the program query.
    unsafe { gl::GetProgramiv(program, gl::LINK_STATUS, &mut linked) };
    if linked == 0 {
        let log = program_info_log(program);
        // SAFETY: program is a valid handle in the current context.
        unsafe { gl::DeleteProgram(program) };
        Err(format!("program link failed: {log}"))
    } else {
        Ok(program)
    }
}

fn compile_shader(kind: u32, source: &str) -> Result<u32, String> {
    let source = CString::new(source).map_err(|error| error.to_string())?;
    // SAFETY: shader creation and source pointers are valid for the current GL context and call.
    let shader = unsafe { gl::CreateShader(kind) };
    if shader == 0 {
        return Err("shader object could not be created".to_string());
    }
    let source_pointer = source.as_ptr();
    // SAFETY: source_pointer points to a NUL-terminated string that remains alive through the call.
    unsafe {
        gl::ShaderSource(shader, 1, &source_pointer, ptr::null());
        gl::CompileShader(shader);
    }
    let mut compiled = 0;
    // SAFETY: compiled is a valid output pointer for the shader query.
    unsafe { gl::GetShaderiv(shader, gl::COMPILE_STATUS, &mut compiled) };
    if compiled == 0 {
        let log = shader_info_log(shader);
        // SAFETY: shader is a valid handle in the current context.
        unsafe { gl::DeleteShader(shader) };
        Err(log)
    } else {
        Ok(shader)
    }
}

fn shader_info_log(shader: u32) -> String {
    let mut length = 0;
    // SAFETY: shader is a valid handle and length is a valid output pointer.
    unsafe { gl::GetShaderiv(shader, gl::INFO_LOG_LENGTH, &mut length) };
    let Ok(length) = usize::try_from(length) else {
        return "invalid shader info-log length".to_string();
    };
    if length == 0 {
        return "no shader info log available".to_string();
    }
    let mut buffer = vec![0_u8; length];
    // SAFETY: buffer is writable for the requested length and shader is a valid handle.
    unsafe {
        gl::GetShaderInfoLog(
            shader,
            i32::try_from(buffer.len()).unwrap_or(i32::MAX),
            ptr::null_mut(),
            buffer.as_mut_ptr().cast(),
        )
    };
    trim_gl_log(&buffer)
}

fn program_info_log(program: u32) -> String {
    let mut length = 0;
    // SAFETY: program is a valid handle and length is a valid output pointer.
    unsafe { gl::GetProgramiv(program, gl::INFO_LOG_LENGTH, &mut length) };
    let Ok(length) = usize::try_from(length) else {
        return "invalid program info-log length".to_string();
    };
    if length == 0 {
        return "no program info log available".to_string();
    }
    let mut buffer = vec![0_u8; length];
    // SAFETY: buffer is writable for the requested length and program is a valid handle.
    unsafe {
        gl::GetProgramInfoLog(
            program,
            i32::try_from(buffer.len()).unwrap_or(i32::MAX),
            ptr::null_mut(),
            buffer.as_mut_ptr().cast(),
        )
    };
    trim_gl_log(&buffer)
}

fn trim_gl_log(buffer: &[u8]) -> String {
    let length = buffer
        .iter()
        .position(|byte| *byte == 0)
        .unwrap_or(buffer.len());
    let message = String::from_utf8_lossy(&buffer[..length])
        .trim()
        .to_string();
    if message.is_empty() {
        "empty OpenGL info log".to_string()
    } else {
        message
    }
}

fn material_color(rgb: [f32; 3], brightness: f32, alpha: f32) -> [f32; 4] {
    [
        finite_level(rgb[0] * brightness),
        finite_level(rgb[1] * brightness),
        finite_level(rgb[2] * brightness),
        finite_level(alpha),
    ]
}

static GL_LIBRARIES: OnceLock<[usize; 2]> = OnceLock::new();

fn load_gl_symbol(name: &str) -> *const c_void {
    let Ok(name) = CString::new(name) else {
        return ptr::null();
    };
    // SAFETY: dlsym reads the NUL-terminated symbol name and returns an opaque function pointer;
    // the returned address is only passed to gl::load_with.
    unsafe {
        let symbol = libc::dlsym(libc::RTLD_DEFAULT, name.as_ptr());
        if !symbol.is_null() {
            return symbol.cast_const();
        }
        let libraries = GL_LIBRARIES.get_or_init(|| {
            [
                libc::dlopen(
                    c"libGL.so.1".as_ptr().cast(),
                    libc::RTLD_LAZY | libc::RTLD_LOCAL,
                ) as usize,
                libc::dlopen(
                    c"libGLESv2.so.2".as_ptr().cast(),
                    libc::RTLD_LAZY | libc::RTLD_LOCAL,
                ) as usize,
            ]
        });
        for handle in libraries.iter().copied().filter(|handle| *handle != 0) {
            let symbol = libc::dlsym(handle as *mut c_void, name.as_ptr());
            if !symbol.is_null() {
                return symbol.cast_const();
            }
        }
    }
    ptr::null()
}

fn finite_level(level: f32) -> f32 {
    if level.is_finite() {
        level.clamp(0.0, 1.0)
    } else {
        0.0
    }
}

fn response_alpha(elapsed_seconds: f32, time_constant: f32) -> f32 {
    if !elapsed_seconds.is_finite() || !time_constant.is_finite() || time_constant <= 0.0 {
        return 1.0;
    }
    (1.0 - (-elapsed_seconds.max(0.0) / time_constant).exp()).clamp(0.0, 1.0)
}

// AI Fix - 2026-11-16 10:43 - 根据真实 snapshot 间隔预留少量到达抖动余量
fn adaptive_interpolation_seconds(snapshot_interval_seconds: f32) -> f32 {
    if !snapshot_interval_seconds.is_finite() || snapshot_interval_seconds <= 0.0 {
        return MIN_VISUAL_INTERPOLATION_SECONDS;
    }
    (snapshot_interval_seconds * INTERPOLATION_INTERVAL_FRACTION).clamp(
        MIN_VISUAL_INTERPOLATION_SECONDS,
        MAX_VISUAL_INTERPOLATION_SECONDS,
    )
}

fn finite_coordinate(value: f32) -> f32 {
    if value.is_finite() {
        value.clamp(-1.0, 1.0)
    } else {
        0.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn renderer_with_levels(levels: &[f32]) -> GlRenderer {
        let mut renderer = GlRenderer::new();
        renderer.displayed_levels.extend_from_slice(levels);
        renderer.rainbow_phase = 0.25;
        renderer
    }

    #[test]
    fn renderer_stats_reports_none_before_first_frame_and_age_after_frame() {
        let mut renderer = GlRenderer::new();
        assert!(renderer.stats().frame_age_ms.is_none());

        renderer.last_frame = Some(Instant::now());
        let age = renderer.stats().frame_age_ms.expect("age after a frame");
        assert!(age <= 1_000);
    }

    // Debug: 2026-12-12 19:40 - 验证安静频段、中频基准与高频窄峰
    #[test]
    fn area_eq_preserves_silence_and_midrange_and_limits_peaks() {
        for &(hz, _) in AREA_EQ {
            assert_eq!(area_response(hz, 0.0).0, 0.0);
            assert_eq!(area_response(hz, 0.08).0, 0.08);
            assert_eq!(area_response(hz, 1.0).0, 1.0);
        }
        assert_eq!(area_response(1000.0, 0.5), (0.5, 0.0));
        // Debug: 2026-12-12 19:43 - 校验低频峰值补偿为 2.5 dB
        assert!((area_response(60.0, 0.5).0 - 0.541_666_7).abs() < 1e-5);
        let (high, detail) = area_response(16000.0, 0.5);
        assert!((high - 0.7).abs() < 1e-5);
        let mut r = renderer_with_levels(&[0.0, 0.0, high, 0.0, 0.0]);
        r.area_detail = vec![detail; 5];
        r.build_area(false);
        let peak = r
            .vertex_data
            .chunks_exact(FLOATS_PER_VERTEX)
            .map(|v| v[5])
            .fold(0.0_f32, f32::max);
        assert!((0.39..0.42).contains(&peak));
    }

    // Debug: 2026-12-12 19:21 - 检查拖尾跨帧率一致性、低频隔离、休眠和绘制范围
    #[test]
    fn area_trail_tracks_time_and_clears_after_fade() {
        let mut slow = renderer_with_levels(&[0.0, 1.0]);
        let mut fast = renderer_with_levels(&[0.0, 1.0]);
        for (r, fps) in [(&mut slow, 60), (&mut fast, 160)] {
            r.bass_bands = 1;
            for _ in 0..fps / 10 {
                r.advance_area(1.0 / fps as f32, ActivityState::Active);
            }
            assert_eq!(r.bass_pulse, 0.0);
            assert!((0.45..0.47).contains(&r.trail_levels[1]));
        }
        assert!((slow.trail_levels[1] - fast.trail_levels[1]).abs() < 1e-5);
        slow.displayed_levels = vec![1.0, 0.0];
        slow.advance_area(0.01, ActivityState::Active);
        assert!(slow.bass_pulse > 0.0 && slow.trail_levels[1] > 0.0);
        slow.build_area(true);
        let trail = slow.vertex_data.clone();
        slow.build_area(false);
        assert_eq!(slow.vertex_data.len(), 2 * trail.len());
        assert_eq!(&slow.vertex_data[..trail.len()], trail.as_slice());
        slow.displayed_levels.fill(0.0);
        slow.advance_area(0.01, ActivityState::Sleeping);
        assert_eq!(slow.trail_levels, [0.0, 0.0]);
        assert_eq!(slow.bass_pulse, 0.0);
    }

    // Debug: 2026-12-12 19:17 - 检查平滑、无过冲、边缘和抗锯齿覆盖
    #[test]
    fn area_preserves_flat_bands_and_smooths_an_isolated_peak() {
        let flat = renderer_with_levels(&[0.5; 5]);
        for i in 0..5 {
            assert_eq!(GlRenderer::area_level(&flat.displayed_levels, i), 0.5);
        }
        let peak = renderer_with_levels(&[0.0, 0.0, 1.0, 0.0, 0.0]);
        assert_eq!(
            [0, 1, 2, 3, 4].map(|i| GlRenderer::area_level(&peak.displayed_levels, i)),
            [0.0625, 0.25, 0.375, 0.25, 0.0625]
        );
    }

    #[test]
    fn area_strip_covers_smoothed_curve_without_overshoot() {
        let mut renderer = renderer_with_levels(&[0.2, 1.0, 0.2]);
        renderer.logical_height = 1080;
        renderer.logical_width = 1920;
        renderer.scale_factor = 2;
        renderer.build_area(false);
        let mut previous = 0.0;
        let mut peak = 0.0_f32;
        for pair in renderer.vertex_data.chunks_exact(2 * FLOATS_PER_VERTEX) {
            let (x, y) = (pair[6], pair[11]);
            assert_eq!(pair[1], -1.0);
            assert_eq!(pair[5], y);
            assert!(pair[7] > 2.0 * y - 1.0);
            assert!((0.31999..=0.40001).contains(&y));
            if x <= 0.0 {
                assert!(y >= previous);
            } else {
                assert!(y <= previous);
            }
            peak = peak.max(y);
            previous = y;
        }
        assert!((peak - 0.4).abs() < 0.00001);
        assert_eq!(renderer.vertex_data[0], -1.0);
        assert_eq!(renderer.vertex_data[renderer.vertex_data.len() - 6], 1.0);
    }

    // AI Fix - 2026-12-10 08:35 - 同步当前 1:12:1 平滑的几何预期
    #[test]
    fn bars_smooth_adjacent_levels_without_changing_snapshot() {
        let mut renderer = renderer_with_levels(&[0.2, 1.0, 0.2]);
        renderer.build_bars(1.0);
        let top = |bar: usize| renderer.vertex_data[(bar * 12 + 2) * FLOATS_PER_VERTEX + 1];
        assert!((top(0) - (-0.588_571_4)).abs() < 0.000_01);
        assert!((top(1) - 0.417_142_9).abs() < 0.000_01);
        assert!((top(2) - (-0.588_571_4)).abs() < 0.000_01);
        assert_eq!(renderer.displayed_levels, [0.2, 1.0, 0.2]);
    }

    #[test]
    fn bars_keep_vertex_data_finite_and_add_only_expected_geometry() {
        let mut renderer = renderer_with_levels(&[0.0, 0.25, 1.0, f32::NAN]);
        renderer.build_bars(0.92);

        // AI Fix - 2026-12-02 10:48 - 相邻平滑使这组输入的四根柱均有正高度
        // One body and highlight per band; the gaps stay transparent over the wallpaper.
        let expected_vertices = (4 + 4) * 6;
        assert_eq!(renderer.vertex_count as usize, expected_vertices);
        assert_eq!(
            renderer.vertex_data.len(),
            expected_vertices * FLOATS_PER_VERTEX
        );
        for vertex in renderer.vertex_data.chunks_exact(FLOATS_PER_VERTEX) {
            assert!(vertex.iter().all(|value| value.is_finite()));
            assert!((-1.0..=1.0).contains(&vertex[0]));
            assert!((-1.0..=1.0).contains(&vertex[1]));
            assert!(vertex[2..].iter().all(|value| (0.0..=1.0).contains(value)));
        }
    }

    // AI Fix - 2026-12-01 13:43 - 验证柱宽居中收窄且满幅时高度限制为屏幕的 80%
    #[test]
    fn bars_use_centered_width_and_eighty_percent_height() {
        let mut renderer = renderer_with_levels(&[1.0]);
        renderer.build_bars(1.0);
        let vertices: Vec<_> = renderer
            .vertex_data
            .chunks_exact(FLOATS_PER_VERTEX)
            .collect();
        let min_x = vertices.iter().map(|v| v[0]).fold(f32::INFINITY, f32::min);
        let max_x = vertices
            .iter()
            .map(|v| v[0])
            .fold(f32::NEG_INFINITY, f32::max);
        let min_y = vertices.iter().map(|v| v[1]).fold(f32::INFINITY, f32::min);
        let max_y = vertices
            .iter()
            .map(|v| v[1])
            .fold(f32::NEG_INFINITY, f32::max);

        assert!((min_x + 0.938125).abs() < 0.000_01);
        assert!((max_x - 0.938125).abs() < 0.000_01);
        assert_eq!(min_y, -1.0);
        assert!((max_y - 0.6).abs() < 0.000_01);

        let mut two_bars = renderer_with_levels(&[0.0, 0.0]);
        two_bars.build_bars(1.0);
        let first_left = two_bars.vertex_data[0];
        let first_right = two_bars.vertex_data[FLOATS_PER_VERTEX];
        let second_left = two_bars.vertex_data[6 * FLOATS_PER_VERTEX];
        let second_right = two_bars.vertex_data[7 * FLOATS_PER_VERTEX];
        assert!((first_left + 0.963125).abs() < 0.000_01);
        assert!((first_right + 0.036875).abs() < 0.000_01);
        assert!((second_left - 0.036875).abs() < 0.000_01);
        assert!((second_right - 0.963125).abs() < 0.000_01);
    }

    #[test]
    fn bars_keep_material_alpha_separate_from_lifecycle_alpha() {
        let mut active = renderer_with_levels(&[0.5]);
        active.build_bars(1.0);
        let active_body_alpha = active.vertex_data[5];

        let mut fading = renderer_with_levels(&[0.5]);
        fading.build_bars(0.5);
        let fading_body_alpha = fading.vertex_data[5];

        assert!((active_body_alpha - color::MATERIAL_ALPHA).abs() <= f32::EPSILON);
        assert!((fading_body_alpha - active_body_alpha * 0.5).abs() <= f32::EPSILON);
    }

    #[test]
    fn bars_do_not_add_a_full_surface_overlay() {
        let mut renderer = renderer_with_levels(&[0.5]);
        renderer.build_bars(1.0);

        assert!(
            renderer
                .vertex_data
                .chunks_exact(FLOATS_PER_VERTEX)
                .all(|vertex| vertex[0] > -1.0 && vertex[0] < 1.0)
        );
    }

    #[test]
    fn sleeping_freezes_phase_and_decay_moves_more_slowly_than_active() {
        let mut renderer = GlRenderer::new();
        renderer.rainbow_phase = 0.25;
        renderer.advance_levels(1.0, ActivityState::Sleeping);
        assert!((renderer.rainbow_phase - 0.25).abs() <= f32::EPSILON);

        renderer.rainbow_phase = 0.25;
        renderer.advance_levels(1.0, ActivityState::Active);
        let active_delta = renderer.rainbow_phase - 0.25;

        renderer.rainbow_phase = 0.25;
        renderer.advance_levels(1.0, ActivityState::Decaying);
        let decaying_delta = renderer.rainbow_phase - 0.25;

        assert!(active_delta > decaying_delta);
        assert!(decaying_delta > 0.0);
    }

    // AI Fix - 2026-11-16 10:43 - 覆盖频谱快照节奏驱动的自适应插值时长
    #[test]
    fn interpolation_duration_tracks_snapshot_cadence() {
        let low_cadence = adaptive_interpolation_seconds(1.0 / 24.0);
        let high_cadence = adaptive_interpolation_seconds(1.0 / 94.0);

        assert!((low_cadence - 0.0375).abs() < 0.000_001);
        assert!((high_cadence - 0.009_574_468).abs() < 0.000_001);
    }

    #[test]
    fn interpolation_duration_bounds_invalid_and_stalled_cadence() {
        assert_eq!(adaptive_interpolation_seconds(0.0), 0.008);
        assert_eq!(adaptive_interpolation_seconds(f32::NAN), 0.008);
        assert_eq!(adaptive_interpolation_seconds(1.0), 0.05);
    }

    #[test]
    fn renderer_spreads_motion_across_measured_snapshot_interval() {
        let mut renderer = renderer_with_levels(&[0.0]);
        renderer.previous_levels.push(0.0);
        renderer.current_levels.push(1.0);
        let first = Instant::now();
        renderer.note_snapshot_arrival(first);
        renderer.note_snapshot_arrival(first + Duration::from_millis(42));

        renderer.advance_levels(0.008, ActivityState::Active);

        assert!((0.20..0.23).contains(&renderer.displayed_levels[0]));
    }

    // Debug: 2026-12-25 16:54 - 验证条带覆盖与瞬态联动
    #[test]
    fn curve_straddles_contour_at_eighty_percent() {
        let mut r = renderer_with_levels(&[1.0, 1.0, 1.0]);
        r.logical_width = 1280;
        r.logical_height = 720;
        r.scale_factor = 2;
        r.build_strip(false, true);
        assert!(r.vertex_count > 6);
        for pair in r.vertex_data.chunks_exact(2 * FLOATS_PER_VERTEX) {
            assert_eq!(pair[5], 0.8);
            assert!(pair[1] < 0.6 && pair[FLOATS_PER_VERTEX + 1] > 0.6);
            assert!(pair.iter().all(|v| v.is_finite()));
        }
    }

    #[test]
    fn non_bass_onset_drives_only_new_area_effect() {
        for classic in [true, false] {
            let mut r = renderer_with_levels(&[0.0, 0.8]);
            r.visual.classic = classic;
            r.onset_flux = 1.0;
            r.advance_area(0.02, ActivityState::Active);
            assert_eq!(r.bass_pulse > 0.0, !classic);
        }
    }
}
