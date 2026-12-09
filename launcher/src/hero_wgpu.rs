//! Native wgpu WGSL render pipelines embedded inside the Yellowstone Launcher:
//! 1. Animated Vice sunset skyline + glowing sun + shimmering water reflections
//!    + swaying palm silhouettes + obsidian scrim for the Overview hero banner.
//! 2. Warm copper top radial glow backdrop for the Shader Precompiler screen.

use bytemuck::{Pod, Zeroable};
use egui_wgpu::{Callback, CallbackResources, CallbackTrait, ScreenDescriptor};
use wgpu::util::DeviceExt;

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct Uniforms {
    time: f32,
    aspect: f32,
    mode: f32, // 0.0 = Hero sunset banner, 1.0 = Precompiler top radial copper glow
    _pad: f32,
}

const HERO_WGSL: &str = r#"
struct Uniforms {
    time: f32,
    aspect: f32,
    mode: f32,
    _pad: f32,
};

@group(0) @binding(0)
var<uniform> u: Uniforms;

struct VsOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

@vertex
fn vs_main(@builtin(vertex_index) vid: u32) -> VsOut {
    var out: VsOut;
    let x = f32((vid << 1u) & 2u);
    let y = f32(vid & 2u);
    out.pos = vec4<f32>(x * 2.0 - 1.0, 1.0 - y * 2.0, 0.0, 1.0);
    out.uv = vec2<f32>(x, y);
    return out;
}

fn hash11(p: f32) -> f32 {
    return fract(sin(p * 127.1 + 311.7) * 43758.5453123);
}

fn sd_quad_bezier(p: vec2<f32>, a: vec2<f32>, b: vec2<f32>, c: vec2<f32>) -> f32 {
    var best = 1e9;
    var prev = a;
    for (var i = 1; i <= 6; i++) {
        let t = f32(i) / 6.0;
        let q = (1.0 - t) * (1.0 - t) * a + 2.0 * (1.0 - t) * t * b + t * t * c;
        let pa = p - prev;
        let ba = q - prev;
        let h = clamp(dot(pa, ba) / max(dot(ba, ba), 1e-6), 0.0, 1.0);
        best = min(best, length(pa - ba * h));
        prev = q;
    }
    return best;
}

fn palm_mask(p_px: vec2<f32>, base_x: f32, scale: f32, sway: f32) -> f32 {
    let local = (p_px - vec2<f32>(base_x, 300.0)) / scale;
    let a = vec2<f32>(0.0, 0.0);
    let b = vec2<f32>(-23.0 + sway * 0.4, -86.0);
    let top = vec2<f32>(8.0 + sway, -155.0);

    let d_trunk = sd_quad_bezier(local, a, b, top);
    var m = smoothstep(5.0, 3.2, d_trunk);

    let rel = local - top;
    for (var j = 0; j < 7; j++) {
        let ang = f32(j) * (51.0 * 3.14159265 / 180.0) + sway * 0.008;
        let cs = cos(-ang);
        let sn = sin(-ang);
        let r = vec2<f32>(rel.x * cs - rel.y * sn, rel.x * sn + rel.y * cs);
        if (r.x >= -2.0 && r.x <= 82.0) {
            let t = clamp(r.x / 80.0, 0.0, 1.0);
            let arch = -sin(t * 3.14159265) * 18.0 + t * t * 14.0;
            let half_w = sin(t * 3.14159265) * 9.5 * (1.0 - 0.35 * t);
            let dist = abs(r.y - arch);
            m = max(m, smoothstep(half_w + 1.5, half_w - 0.5, dist));
        }
    }
    return m;
}

@fragment
fn fs_main(in: VsOut) -> @location(0) vec4<f32> {
    if (u.mode > 0.5) {
        let base = vec3<f32>(0.047, 0.051, 0.063);
        let glow_col = vec3<f32>(0.345, 0.188, 0.122);
        let d = length(vec2<f32>((in.uv.x - 0.5) * 1.35, in.uv.y * 1.55));
        let radial = exp(-d * d * 4.2) * 0.32;
        return vec4<f32>(base + glow_col * radial, 1.0);
    }

    let p = vec2<f32>(in.uv.x * 800.0, in.uv.y * 300.0);
    let horizon = 205.0;

    let sky_t = clamp(p.y / horizon, 0.0, 1.0);
    let c_top = vec3<f32>(0.082, 0.067, 0.129);
    let c_mid = vec3<f32>(0.541, 0.255, 0.271);
    let c_bot = vec3<f32>(0.863, 0.525, 0.318);
    var col = select(
        mix(c_mid, c_bot, (sky_t - 0.65) / 0.35),
        mix(c_top, c_mid, sky_t / 0.65),
        sky_t < 0.65
    );

    let sun_center = vec2<f32>(570.0, 125.0);
    let sun_d = length(p - sun_center);
    let sun_col = vec3<f32>(0.949, 0.627, 0.416);
    let sun_halo = exp(-sun_d * 0.0095) * 0.36;
    col += sun_col * sun_halo;
    let sun_disc = smoothstep(63.0, 61.0, sun_d);
    col = mix(col, sun_col, sun_disc * 0.84);

    let wisp = sin(p.x * 0.012 + u.time * 0.12) * sin(p.y * 0.045 - 0.5);
    col += vec3<f32>(0.95, 0.58, 0.38) * max(wisp, 0.0) * (1.0 - sky_t) * 0.045;

    if (p.y <= horizon) {
        let idx = floor(p.x / 21.0);
        let local_x = p.x - idx * 21.0;
        let w = 15.0 + (idx - floor(idx / 6.0) * 6.0);
        let h = 15.0 + (idx * 41.0 - floor((idx * 41.0) / 90.0) * 90.0);
        if (idx >= 0.0 && idx < 40.0 && local_x <= w && p.y >= horizon - h) {
            col = vec3<f32>(0.137, 0.102, 0.149);
            let wx = floor(local_x / 3.0);
            let wy = floor((horizon - p.y) / 5.0);
            let win_seed = hash11(idx * 37.0 + wx * 13.0 + wy * 7.0);
            let in_win = step(0.4, fract(local_x / 3.0)) * step(0.45, fract((horizon - p.y) / 5.0));
            if (win_seed > 0.84 && in_win > 0.5 && p.y < horizon - 4.0) {
                col = mix(col, vec3<f32>(0.94, 0.65, 0.42), 0.35);
            }
        }
    } else {
        let wt = clamp((p.y - horizon) / (300.0 - horizon), 0.0, 1.0);
        let w_top = vec3<f32>(0.384, 0.220, 0.251);
        let w_bot = vec3<f32>(0.051, 0.067, 0.098);
        col = mix(w_top, w_bot, wt);

        let refl_w = 56.0 + wt * 78.0;
        let refl_x = abs(p.x - 570.0 + sin(p.y * 0.28 + u.time * 1.4) * (3.0 + wt * 8.0));
        let sun_refl = exp(-pow(refl_x / refl_w, 2.0)) * (1.0 - wt * 0.72) * 0.35;
        col += vec3<f32>(0.95, 0.60, 0.42) * sun_refl;

        let row = floor((p.y - horizon) / 2.0);
        let speed = 8.0 + hash11(row) * 14.0;
        let sx = p.x + u.time * speed * (select(-1.0, 1.0, fract(row * 0.5) > 0.25));
        let wave = sin(sx * (0.04 + hash11(row + 3.0) * 0.05) + row * 1.7);
        let ripple = smoothstep(0.82, 0.98, wave) * (1.0 - wt * 0.55);
        col += vec3<f32>(0.890, 0.592, 0.467) * ripple * 0.24;
    }

    let palm_col = vec3<f32>(0.063, 0.063, 0.094);
    let sway1 = sin(u.time * 0.85) * 3.5;
    let sway2 = sin(u.time * 0.72 + 1.2) * 4.2;
    let sway3 = sin(u.time * 0.95 + 2.4) * 2.8;
    var pm = palm_mask(p, 690.0, 1.0, sway1);
    pm = max(pm, palm_mask(p, 780.0, 1.3, sway2));
    pm = max(pm, palm_mask(p, 95.0, 1.0, sway3));
    col = mix(col, palm_col, pm);

    let scrim_col = vec3<f32>(0.031, 0.035, 0.063);
    let scrim_a = select(
        mix(0.21, 0.0, clamp((in.uv.x - 0.70) / 0.30, 0.0, 1.0)),
        mix(0.93, 0.21, clamp(in.uv.x / 0.70, 0.0, 1.0)),
        in.uv.x < 0.70
    );
    col = mix(col, scrim_col, scrim_a);

    return vec4<f32>(col, 1.0);
}
"#;

struct GpuResources {
    pipeline: wgpu::RenderPipeline,
    bind_group: wgpu::BindGroup,
    uniform_buf: wgpu::Buffer,
}

pub struct WgpuBackdropCallback {
    pub time: f32,
    pub aspect: f32,
    pub mode: f32,
    pub target_format: wgpu::TextureFormat,
}

impl WgpuBackdropCallback {
    pub fn hero(rect: egui::Rect, time: f32, target_format: wgpu::TextureFormat) -> egui::PaintCallback {
        Callback::new_paint_callback(
            rect,
            Self {
                time,
                aspect: (rect.width() / rect.height().max(1.0)).max(0.1),
                mode: 0.0,
                target_format,
            },
        )
    }
}

impl CallbackTrait for WgpuBackdropCallback {
    fn prepare(
        &self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        _screen_descriptor: &ScreenDescriptor,
        _egui_encoder: &mut wgpu::CommandEncoder,
        callback_resources: &mut CallbackResources,
    ) -> Vec<wgpu::CommandBuffer> {
        let uniforms = Uniforms {
            time: self.time,
            aspect: self.aspect,
            mode: self.mode,
            _pad: 0.0,
        };

        let res = callback_resources.entry::<GpuResources>().or_insert_with(|| {
            let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some("yellowstone_launcher_hero_wgsl"),
                source: wgpu::ShaderSource::Wgsl(HERO_WGSL.into()),
            });

            let uniform_buf = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: Some("yellowstone_launcher_hero_uniforms"),
                contents: bytemuck::bytes_of(&uniforms),
                usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            });

            let bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: Some("yellowstone_launcher_hero_bgl"),
                entries: &[wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                }],
            });

            let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("yellowstone_launcher_hero_bg"),
                layout: &bgl,
                entries: &[wgpu::BindGroupEntry {
                    binding: 0,
                    resource: uniform_buf.as_entire_binding(),
                }],
            });

            let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some("yellowstone_launcher_hero_layout"),
                bind_group_layouts: &[&bgl],
                push_constant_ranges: &[],
            });

            let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some("yellowstone_launcher_hero_pipeline"),
                layout: Some(&layout),
                vertex: wgpu::VertexState {
                    module: &shader,
                    entry_point: Some("vs_main"),
                    buffers: &[],
                    compilation_options: Default::default(),
                },
                fragment: Some(wgpu::FragmentState {
                    module: &shader,
                    entry_point: Some("fs_main"),
                    targets: &[Some(wgpu::ColorTargetState {
                        format: self.target_format,
                        blend: Some(wgpu::BlendState::REPLACE),
                        write_mask: wgpu::ColorWrites::ALL,
                    })],
                    compilation_options: Default::default(),
                }),
                primitive: wgpu::PrimitiveState::default(),
                depth_stencil: None,
                multisample: wgpu::MultisampleState::default(),
                multiview: None,
                cache: None,
            });

            GpuResources {
                pipeline,
                bind_group,
                uniform_buf,
            }
        });

        queue.write_buffer(&res.uniform_buf, 0, bytemuck::bytes_of(&uniforms));
        Vec::new()
    }

    fn paint(
        &self,
        _info: egui::PaintCallbackInfo,
        render_pass: &mut wgpu::RenderPass<'static>,
        callback_resources: &CallbackResources,
    ) {
        if let Some(res) = callback_resources.get::<GpuResources>() {
            render_pass.set_pipeline(&res.pipeline);
            render_pass.set_bind_group(0, &res.bind_group, &[]);
            render_pass.draw(0..3, 0..1);
        }
    }
}
