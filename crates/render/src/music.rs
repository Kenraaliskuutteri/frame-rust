//! Native, ultra-low-power `wgpu` Now Playing / Music wallpaper renderer inspired by
//! Apple Music Live Artwork, Apple TV+, and minimal hardware aesthetics.
//!
//! Zero WebView2, zero external network calls, zero per-frame heap allocations, zero full-res blur.

use std::collections::HashMap;
use std::mem::size_of;
use std::time::{Duration, Instant};

#[cfg(not(target_os = "linux"))]
use fontdue::layout::{
    CoordinateSystem, HorizontalAlign, Layout, LayoutSettings, TextStyle, VerticalAlign, WrapStyle,
};
use fontdue::{Font, FontSettings};
use frame_audio::{
    AudioSpectrumSnapshot, MediaMetadataSnapshot, MediaPlaybackState, without_player_frame,
};
use image::GenericImageView;
use image::imageops::FilterType;
use wgpu::util::DeviceExt;

use crate::context::GpuContext;
pub use crate::music_palette::MusicControlButton;
use crate::music_palette::{
    DEFAULT_PALETTE, GRAIN_SIZE, MusicPalette, StageLayout, box_blur_rgba_inplace,
    compute_stage_layout, extract_palette, generate_film_grain_rgba,
};
use crate::text::load_system_font_candidates;

const BACKDROP_BLUR_SIZE: u32 = 64;
const PALETTE_SAMPLE_SIZE: u32 = 32;
const MAX_ART_TEXTURE_SIZE: u32 = 512;
const BLUR_RADIUS: usize = 4;
const BLUR_PASSES: usize = 2;
const BG_CROSSFADE_SEC: f32 = 1.40;
const ART_CROSSFADE_SEC: f32 = 0.45;
const PALETTE_LERP_SEC: f32 = 1.40;

const MUSIC_STAGE_WGSL: &str = include_str!("music_shader.wgsl");

const MUSIC_OVERLAY_WGSL: &str = r#"
struct OverlayUniforms {
    rect_res: vec4<f32>,
    viewport: vec4<f32>,
};
@group(0) @binding(0) var<uniform> u: OverlayUniforms;
@group(0) @binding(1) var t_tex: texture_2d<f32>;
@group(0) @binding(2) var s_tex: sampler;

struct VsOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

@vertex
fn vs_main(@builtin(vertex_index) idx: u32) -> VsOut {
    var corners = array<vec2<f32>, 6>(
        vec2<f32>(0.0, 0.0), vec2<f32>(1.0, 0.0), vec2<f32>(0.0, 1.0),
        vec2<f32>(0.0, 1.0), vec2<f32>(1.0, 0.0), vec2<f32>(1.0, 1.0),
    );
    let c = corners[idx];
    let px = u.rect_res.xy + c * u.rect_res.zw;
    var out: VsOut;
    out.pos = vec4<f32>(
        (px.x / max(u.viewport.x, 1.0)) * 2.0 - 1.0,
        1.0 - (px.y / max(u.viewport.y, 1.0)) * 2.0,
        0.0,
        1.0,
    );
    out.uv = c;
    return out;
}

@fragment
fn fs_main(in: VsOut) -> @location(0) vec4<f32> {
    let s = textureSample(t_tex, s_tex, in.uv);
    return vec4<f32>(s.rgb * u.viewport.z, s.a * u.viewport.z);
}
"#;

/// Backdrop style for the native Music wallpaper.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MusicBackdropStyle {
    /// Pre-blurred SMTC artwork layered with drifting liquid-mesh blooms.
    #[default]
    Blur,
    /// Pure procedural living liquid-mesh gradient driven by the 4-color palette.
    Gradient,
    /// Deep matte obsidian backdrop with a subtle accent halo.
    Minimal,
}

impl MusicBackdropStyle {
    /// Parses a config or CLI backdrop identifier.
    #[must_use]
    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "gradient" | "mesh" => Self::Gradient,
            "minimal" | "dark" => Self::Minimal,
            _ => Self::Blur,
        }
    }

    const fn as_f32(self) -> f32 {
        match self {
            Self::Blur => 0.0,
            Self::Gradient => 1.0,
            Self::Minimal => 2.0,
        }
    }
}

/// Audio visualizer style for the native Music wallpaper.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MusicVisualizerStyle {
    /// Studio Capsules: rounded symmetrical bars with warm bloom, peak embers, and soft reflection.
    #[default]
    Bars,
    /// Center Pulse: symmetrical mirrored capsules with spine and dual peak dots.
    Mirror,
    /// Silk Ribbon: 3 layered translucent audio-reactive organic waveforms.
    Wave,
}

impl MusicVisualizerStyle {
    /// Parses a config or CLI visualizer style identifier.
    #[must_use]
    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "mirror" | "mirrored" => Self::Mirror,
            "wave" | "waveform" | "silk" => Self::Wave,
            _ => Self::Bars,
        }
    }

    const fn as_f32(self) -> f32 {
        match self {
            Self::Bars => 0.0,
            Self::Mirror => 1.0,
            Self::Wave => 2.0,
        }
    }
}

/// Toggleable visual configuration for [`MusicRenderer`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MusicRenderConfig {
    /// Backdrop rendering mode.
    pub backdrop: MusicBackdropStyle,
    /// Show the audio visualizer pass (`false` skips spectrum uploads and WASAPI capture).
    pub visualizer_enabled: bool,
    /// Visualizer visual style.
    pub visualizer_style: MusicVisualizerStyle,
    /// Show the rounded album art card (or procedural vinyl disc placeholder).
    pub show_album_art: bool,
    /// Show track title, artist, album, and eyebrow status row.
    pub show_track_info: bool,
    /// Show timeline progress bar and tabular-numeral timestamps.
    pub show_progress: bool,
    /// Show minimalist clickable Prev / Play-Pause / Next desktop controls.
    pub show_controls: bool,
}

impl Default for MusicRenderConfig {
    fn default() -> Self {
        Self {
            backdrop: MusicBackdropStyle::Blur,
            visualizer_enabled: true,
            visualizer_style: MusicVisualizerStyle::Bars,
            show_album_art: true,
            show_track_info: true,
            show_progress: true,
            show_controls: true,
        }
    }
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct MusicUniforms {
    custom: [f32; 4],
    res_time_fade: [f32; 4],
    art_rect: [f32; 4],
    prog_rect: [f32; 4],
    ctrl_rect: [f32; 4],
    viz_rect: [f32; 4],
    flags_a: [f32; 4],
    flags_b: [f32; 4],
    flags_c: [f32; 4],
    flags_d: [f32; 4],
    color_base: [f32; 4],
    color_mid: [f32; 4],
    color_accent: [f32; 4],
    color_highlight: [f32; 4],
    spectrum_l: [[f32; 4]; 16],
    spectrum_r: [[f32; 4]; 16],
    peaks: [[f32; 4]; 16],
}

impl MusicUniforms {
    fn as_bytes(&self) -> &[u8] {
        // SAFETY: `MusicUniforms` is `#[repr(C)]` containing strictly `[f32; 4]` arrays.
        unsafe {
            std::slice::from_raw_parts(std::ptr::from_ref(self).cast::<u8>(), size_of::<Self>())
        }
    }
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct OverlayUniforms {
    rect_res: [f32; 4],
    viewport: [f32; 4],
}

impl OverlayUniforms {
    fn as_bytes(&self) -> &[u8] {
        // SAFETY: `OverlayUniforms` is `#[repr(C)]` containing strictly `[f32; 4]` arrays.
        unsafe {
            std::slice::from_raw_parts(std::ptr::from_ref(self).cast::<u8>(), size_of::<Self>())
        }
    }
}

struct OwnedTexture {
    _texture: wgpu::Texture,
    view: wgpu::TextureView,
    width: u32,
    height: u32,
}

struct OverlayLayer {
    texture: Option<OwnedTexture>,
    uniform_buffer: wgpu::Buffer,
    bind_group: Option<wgpu::BindGroup>,
    cache_key: String,
    scratch: Vec<u8>,
}

impl OverlayLayer {
    fn new(device: &wgpu::Device, label: &str) -> Self {
        let init = OverlayUniforms {
            rect_res: [0.0; 4],
            viewport: [1.0, 1.0, 1.0, 0.0],
        };
        let uniform_buffer = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some(label),
            contents: init.as_bytes(),
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
        });
        Self {
            texture: None,
            uniform_buffer,
            bind_group: None,
            cache_key: String::new(),
            scratch: Vec::new(),
        }
    }

    fn upload_scratch_rgba(
        &mut self,
        gpu: &GpuContext,
        bgl: &wgpu::BindGroupLayout,
        sampler: &wgpu::Sampler,
        width: u32,
        height: u32,
        label: &str,
    ) {
        let needs_alloc = self
            .texture
            .as_ref()
            .is_none_or(|t| t.width != width || t.height != height);
        if needs_alloc {
            let tex = create_rgba_texture(gpu.device(), width, height, label);
            let bg = gpu.device().create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some(label),
                layout: bgl,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: self.uniform_buffer.as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: wgpu::BindingResource::TextureView(&tex.view),
                    },
                    wgpu::BindGroupEntry {
                        binding: 2,
                        resource: wgpu::BindingResource::Sampler(sampler),
                    },
                ],
            });
            self.texture = Some(tex);
            self.bind_group = Some(bg);
        }
        if let Some(ref tex) = self.texture {
            write_rgba_texture(gpu.queue(), &tex._texture, width, height, &self.scratch);
        }
    }
}

/// Pre-allocated visualizer physics state (zero per-frame heap allocations).
struct VizPhysics {
    smooth_l: [f32; 64],
    smooth_r: [f32; 64],
    tmp_l: [f32; 64],
    tmp_r: [f32; 64],
    peaks: [f32; 64],
    peak_vel: [f32; 64],
    sub_bass: f32,
    peak_max: f32,
}

impl Default for VizPhysics {
    fn default() -> Self {
        Self {
            smooth_l: [0.0; 64],
            smooth_r: [0.0; 64],
            tmp_l: [0.0; 64],
            tmp_r: [0.0; 64],
            peaks: [0.0; 64],
            peak_vel: [0.0; 64],
            sub_bass: 0.0,
            peak_max: 0.0,
        }
    }
}

impl VizPhysics {
    fn step(&mut self, snap: &AudioSpectrumSnapshot, active: bool, dt: f32) {
        let dt_scale = (dt * 60.0).clamp(0.25, 2.5);
        let attack = 1.0 - (1.0 - 0.35_f32).powf(dt_scale);
        let decay = 1.0 - (1.0 - 0.12_f32).powf(dt_scale);

        for i in 0..64 {
            // Subtle midrange/vocal weighting so all regions stay lively across genres.
            let t = i as f32 / 63.0;
            let weight = 0.88 + 0.42 * (-(t - 0.28).powi(2) / 0.12).exp() + t * 0.25;
            let tgt_l = if active {
                (snap.left_64[i] * weight).min(1.15)
            } else {
                0.0
            };
            let tgt_r = if active {
                (snap.right_64[i] * weight).min(1.15)
            } else {
                0.0
            };
            let k_l = if tgt_l > self.smooth_l[i] {
                attack
            } else {
                decay
            };
            let k_r = if tgt_r > self.smooth_r[i] {
                attack
            } else {
                decay
            };
            self.tmp_l[i] = self.smooth_l[i] + (tgt_l - self.smooth_l[i]) * k_l;
            self.tmp_r[i] = self.smooth_r[i] + (tgt_r - self.smooth_r[i]) * k_r;
        }

        // Light 3-tap horizontal neighbor smoothing for liquid motion.
        let mut max_e = 0.0f32;
        for i in 0..64usize {
            let im = i.saturating_sub(1);
            let ip = (i + 1).min(63);
            let sl = self.tmp_l[im] * 0.20 + self.tmp_l[i] * 0.60 + self.tmp_l[ip] * 0.20;
            let sr = self.tmp_r[im] * 0.20 + self.tmp_r[i] * 0.60 + self.tmp_r[ip] * 0.20;
            self.smooth_l[i] = if sl < 0.002 { 0.0 } else { sl };
            self.smooth_r[i] = if sr < 0.002 { 0.0 } else { sr };

            let e = self.smooth_l[i].max(self.smooth_r[i]);
            max_e = max_e.max(e);
            if e >= self.peaks[i] {
                self.peaks[i] = e;
                self.peak_vel[i] = 0.0;
            } else {
                self.peak_vel[i] = (self.peak_vel[i] + 0.014 * dt_scale).min(0.16);
                self.peaks[i] = (self.peaks[i] - self.peak_vel[i] * 0.16 * dt_scale).max(e);
            }
        }

        let bass_raw = if active {
            0.25 * (snap.left_64[0] + snap.left_64[1] + snap.right_64[0] + snap.right_64[1])
        } else {
            0.0
        };
        let bk = if bass_raw > self.sub_bass {
            attack * 1.1
        } else {
            decay * 0.85
        };
        self.sub_bass = (self.sub_bass + (bass_raw.min(1.0) - self.sub_bass) * bk).clamp(0.0, 1.0);
        self.peak_max = max_e.max(self.sub_bass);
    }
}

/// Native low-power `wgpu` renderer for the built-in Now Playing / Music wallpaper mode.
pub struct MusicRenderer {
    config: MusicRenderConfig,
    stage_pipeline: wgpu::RenderPipeline,
    stage_bgl: wgpu::BindGroupLayout,
    stage_uniforms: wgpu::Buffer,
    stage_bind_group: wgpu::BindGroup,
    overlay_pipeline: wgpu::RenderPipeline,
    overlay_bgl: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
    grain_sampler: wgpu::Sampler,
    grain_tex: OwnedTexture,
    bg_prev: OwnedTexture,
    bg_curr: OwnedTexture,
    custom_view: Option<wgpu::TextureView>,
    custom_params: [f32; 4],
    art_prev: OwnedTexture,
    art_curr: OwnedTexture,
    has_art_prev: bool,
    has_art_curr: bool,
    art_aspect_prev: f32,
    art_aspect_curr: f32,
    palette_prev: MusicPalette,
    palette_curr: MusicPalette,
    transition_started: Instant,
    info_layers: HashMap<(u32, u32, bool), OverlayLayer>,
    time_layers: HashMap<(u32, u32), OverlayLayer>,
    font_regular: Option<Font>,
    #[cfg_attr(
        target_os = "linux",
        expect(dead_code, reason = "Pango draws the track")
    )]
    font_bold: Option<Font>,
    media: MediaMetadataSnapshot,
    media_synced_at: Instant,
    last_thumbnail_rev: u64,
    spectrum: AudioSpectrumSnapshot,
    physics: VizPhysics,
    play_ease: f32,
    last_step_at: Instant,
    hovered_control: Option<MusicControlButton>,
    needs_redraw: bool,
}

impl MusicRenderer {
    /// Initializes GPU pipelines, film-grain texture, placeholder textures, and system fonts.
    #[must_use]
    pub fn new(
        gpu: &GpuContext,
        target_format: wgpu::TextureFormat,
        config: MusicRenderConfig,
    ) -> Self {
        let device = gpu.device();
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("music-linear-sampler"),
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            address_mode_w: wgpu::AddressMode::ClampToEdge,
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            mipmap_filter: wgpu::MipmapFilterMode::Nearest,
            ..Default::default()
        });
        let grain_sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("music-grain-sampler"),
            address_mode_u: wgpu::AddressMode::Repeat,
            address_mode_v: wgpu::AddressMode::Repeat,
            address_mode_w: wgpu::AddressMode::Repeat,
            mag_filter: wgpu::FilterMode::Nearest,
            min_filter: wgpu::FilterMode::Nearest,
            ..Default::default()
        });

        let stage_shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("music-stage-shader"),
            source: wgpu::ShaderSource::Wgsl(MUSIC_STAGE_WGSL.into()),
        });
        let stage_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("music-stage-bgl"),
            entries: &[
                uniform_bgl_entry(0),
                texture_bgl_entry(1),
                texture_bgl_entry(2),
                texture_bgl_entry(3),
                texture_bgl_entry(4),
                texture_bgl_entry(5),
                sampler_bgl_entry(6),
                sampler_bgl_entry(7),
                texture_bgl_entry(8),
            ],
        });
        let stage_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("music-stage-layout"),
            bind_group_layouts: &[Some(&stage_bgl)],
            immediate_size: 0,
        });
        let stage_pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("music-stage-pipeline"),
            layout: Some(&stage_layout),
            vertex: wgpu::VertexState {
                module: &stage_shader,
                entry_point: Some("vs_main"),
                buffers: &[],
                compilation_options: wgpu::PipelineCompilationOptions::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &stage_shader,
                entry_point: Some("fs_main"),
                targets: &[Some(wgpu::ColorTargetState {
                    format: target_format,
                    blend: None,
                    write_mask: wgpu::ColorWrites::ALL,
                })],
                compilation_options: wgpu::PipelineCompilationOptions::default(),
            }),
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview_mask: None,
            cache: None,
        });

        let overlay_shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("music-overlay-shader"),
            source: wgpu::ShaderSource::Wgsl(MUSIC_OVERLAY_WGSL.into()),
        });
        let overlay_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("music-overlay-bgl"),
            entries: &[
                uniform_bgl_entry(0),
                texture_bgl_entry(1),
                sampler_bgl_entry(2),
            ],
        });
        let overlay_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("music-overlay-layout"),
            bind_group_layouts: &[Some(&overlay_bgl)],
            immediate_size: 0,
        });
        let overlay_pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("music-overlay-pipeline"),
            layout: Some(&overlay_layout),
            vertex: wgpu::VertexState {
                module: &overlay_shader,
                entry_point: Some("vs_main"),
                buffers: &[],
                compilation_options: wgpu::PipelineCompilationOptions::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &overlay_shader,
                entry_point: Some("fs_main"),
                targets: &[Some(wgpu::ColorTargetState {
                    format: target_format,
                    blend: Some(wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
                compilation_options: wgpu::PipelineCompilationOptions::default(),
            }),
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview_mask: None,
            cache: None,
        });

        let init_uniforms = MusicUniforms {
            custom: [0.0; 4],
            res_time_fade: [1920.0, 1080.0, 0.0, 1.0],
            art_rect: [0.0; 4],
            prog_rect: [0.0; 4],
            ctrl_rect: [0.0; 4],
            viz_rect: [0.0; 4],
            flags_a: [
                config.backdrop.as_f32(),
                0.0,
                config.visualizer_style.as_f32(),
                1.0,
            ],
            flags_b: [0.0; 4],
            flags_c: [1.0, 0.0, 1.0, 1.0],
            flags_d: [0.0, 0.0, 0.0, -1.0],
            color_base: [
                DEFAULT_PALETTE.base[0],
                DEFAULT_PALETTE.base[1],
                DEFAULT_PALETTE.base[2],
                DEFAULT_PALETTE.avg_luminance,
            ],
            color_mid: [
                DEFAULT_PALETTE.mid[0],
                DEFAULT_PALETTE.mid[1],
                DEFAULT_PALETTE.mid[2],
                0.0,
            ],
            color_accent: [
                DEFAULT_PALETTE.accent[0],
                DEFAULT_PALETTE.accent[1],
                DEFAULT_PALETTE.accent[2],
                0.0,
            ],
            color_highlight: [
                DEFAULT_PALETTE.highlight[0],
                DEFAULT_PALETTE.highlight[1],
                DEFAULT_PALETTE.highlight[2],
                0.0,
            ],
            spectrum_l: [[0.0; 4]; 16],
            spectrum_r: [[0.0; 4]; 16],
            peaks: [[0.0; 4]; 16],
        };
        let stage_uniforms = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("music-stage-uniforms"),
            contents: init_uniforms.as_bytes(),
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
        });

        let grain_rgba = generate_film_grain_rgba();
        let grain_tex = create_rgba_texture(device, GRAIN_SIZE, GRAIN_SIZE, "music-film-grain");
        write_rgba_texture(
            gpu.queue(),
            &grain_tex._texture,
            GRAIN_SIZE,
            GRAIN_SIZE,
            &grain_rgba,
        );

        let bg_prev = create_solid_texture(device, gpu.queue(), 12, 16, 26, "music-bg-prev");
        let bg_curr = create_solid_texture(device, gpu.queue(), 12, 16, 26, "music-bg-curr");
        let art_prev = create_solid_texture(device, gpu.queue(), 24, 28, 38, "music-art-prev");
        let art_curr = create_solid_texture(device, gpu.queue(), 24, 28, 38, "music-art-curr");

        let stage_bind_group = build_stage_bind_group(
            device,
            &stage_bgl,
            &stage_uniforms,
            &bg_prev,
            &bg_curr,
            &art_prev,
            &art_curr,
            &grain_tex,
            &grain_tex.view,
            &sampler,
            &grain_sampler,
        );

        let (font_regular, font_bold) = load_music_fonts();
        let now = Instant::now();
        let transition_started = now - Duration::from_secs(10);

        Self {
            config,
            stage_pipeline,
            stage_bgl,
            stage_uniforms,
            stage_bind_group,
            overlay_pipeline,
            overlay_bgl,
            sampler,
            grain_sampler,
            grain_tex,
            bg_prev,
            bg_curr,
            custom_view: None,
            custom_params: [0.0; 4],
            art_prev,
            art_curr,
            has_art_prev: false,
            has_art_curr: false,
            art_aspect_prev: 1.0,
            art_aspect_curr: 1.0,
            palette_prev: MusicPalette::default(),
            palette_curr: MusicPalette::default(),
            transition_started,
            info_layers: HashMap::new(),
            time_layers: HashMap::new(),
            font_regular,
            font_bold,
            media: MediaMetadataSnapshot::default(),
            media_synced_at: now,
            last_thumbnail_rev: 0,
            spectrum: AudioSpectrumSnapshot::SILENT,
            physics: VizPhysics::default(),
            play_ease: 0.0,
            last_step_at: now,
            hovered_control: None,
            needs_redraw: true,
        }
    }

    /// Loads the user's background picture, once per worker. `screen_side` is the longer side of
    /// the largest display: no more of the picture than that is kept.
    pub fn load_background(
        &mut self,
        gpu: &GpuContext,
        settings: &frame_scene::MusicWallpaperConfig,
        screen_side: u32,
    ) -> Result<(), String> {
        let Some(path) = settings.background_path.as_deref() else {
            return Ok(());
        };
        let image = background_picture(
            std::path::Path::new(path),
            screen_side,
            settings.background_blur,
        )?;
        let (w, h) = image.dimensions();
        let tex = create_rgba_texture(gpu.device(), w, h, "music-image");
        write_rgba_texture(gpu.queue(), &tex._texture, w, h, &image);
        self.custom_view = Some(tex.view);
        self.custom_params = [
            1.0,
            0.0,
            f32::from(settings.background_brightness) / 100.0,
            f32::from(settings.background_opacity) / 100.0,
        ];
        self.refresh_stage_bindings(gpu);
        Ok(())
    }

    /// Updates active media metadata and swaps/blurs SMTC artwork strictly on `thumbnail_rev`.
    pub fn update_media(&mut self, gpu: &GpuContext, snap: MediaMetadataSnapshot) {
        let now = Instant::now();
        let meta_changed = snap.metadata_or_state_differs(&self.media);
        let pos_jumped = self.config.show_progress
            && ((snap.position_sec - self.extrapolated_position()).abs() >= 0.75
                || (snap.duration_sec - self.media.duration_sec).abs() >= 0.5);
        let thumb_changed = snap.thumbnail_rev != self.last_thumbnail_rev;
        if thumb_changed {
            self.last_thumbnail_rev = snap.thumbnail_rev;
            self.apply_thumbnail(gpu, snap.thumbnail_bytes.as_deref(), &snap.source_app_id);
        }
        self.media = snap;
        self.media_synced_at = now;
        if meta_changed || pos_jumped || thumb_changed {
            self.needs_redraw = true;
        }
    }

    /// Updates the current stereo FFT audio spectrum snapshot.
    pub fn update_spectrum(&mut self, snap: AudioSpectrumSnapshot) {
        if !self.config.visualizer_enabled {
            return;
        }
        // Only a change between silence and sound asks for a frame at once. While sound goes
        // on, `needs_continuous_redraw` paces the frames; asking here too would ignore the
        // frame rate limit.
        if snap.is_silent() != self.spectrum.is_silent() {
            self.needs_redraw = true;
        }
        self.spectrum = snap;
    }

    /// Hit-tests the desktop transport control buttons at physical coordinate `(px, py)`.
    #[must_use]
    pub fn hit_test_control(
        &self,
        width: u32,
        height: u32,
        px: f32,
        py: f32,
    ) -> Option<MusicControlButton> {
        let layout = compute_stage_layout(width.max(1), height.max(1), &self.config);
        layout.hit_test_control(px, py, self.config.show_controls)
    }

    /// Updates which desktop transport button is hovered (triggers redraw only on change).
    pub fn set_hovered_control(&mut self, hovered: Option<MusicControlButton>) {
        if self.hovered_control != hovered {
            self.hovered_control = hovered;
            self.needs_redraw = true;
        }
    }

    /// Returns `true` when crossfades, ease-outs, living liquid-mesh, or active visualizer need
    /// smooth frame pacing.
    #[must_use]
    pub fn needs_continuous_redraw(&self) -> bool {
        let trans_active = self.transition_started.elapsed().as_secs_f32() < BG_CROSSFADE_SEC + 0.1;
        let play_target = if self.media.state == MediaPlaybackState::Playing {
            1.0
        } else {
            0.0
        };
        let ease_moving = (self.play_ease - play_target).abs() > 0.008;
        // The bars follow the sound only while the track plays; other programs' sound must not
        // keep a paused or idle wallpaper drawing.
        let viz_active = self.config.visualizer_enabled
            && ((self.is_playing() && !self.spectrum.is_silent()) || self.physics.peak_max > 0.005);
        // Only breathe continuously when the visualizer is enabled; with visualizer OFF, drop to
        // 1 Hz (for progress bar) or 0 FPS (paused/no progress) for minimal background GPU load.
        let mesh_breathing = self.config.visualizer_enabled
            && self.media.state == MediaPlaybackState::Playing
            && matches!(
                self.config.backdrop,
                MusicBackdropStyle::Blur | MusicBackdropStyle::Gradient
            );
        trans_active || ease_moving || viz_active || mesh_breathing
    }

    /// Returns `true` when playback is actively running.
    #[must_use]
    pub fn is_playing(&self) -> bool {
        self.media.state == MediaPlaybackState::Playing
    }

    /// Returns `true` when a metadata, artwork, hover, or spectrum change requires an immediate redraw.
    #[must_use]
    pub fn take_needs_redraw(&mut self) -> bool {
        std::mem::replace(&mut self.needs_redraw, false)
    }

    /// Advances visualizer physics and play/pause ease once per frame (shared across all monitors).
    pub fn step_simulation(&mut self) {
        let now = Instant::now();
        let dt = now
            .duration_since(self.last_step_at)
            .as_secs_f32()
            .clamp(0.001, 0.1);
        self.last_step_at = now;

        let is_playing = self.media.state == MediaPlaybackState::Playing;
        let play_target = if is_playing { 1.0 } else { 0.0 };
        let ease_rate = 1.0 - (1.0 - 0.11_f32).powf((dt * 60.0).clamp(0.25, 2.5));
        self.play_ease += (play_target - self.play_ease) * ease_rate;
        if (self.play_ease - play_target).abs() <= 0.004 {
            self.play_ease = play_target;
        }

        if self.config.visualizer_enabled {
            self.physics.step(&self.spectrum, is_playing, dt);
        }
    }

    /// Renders one frame into `target_view` at `(width, height)` physical pixels.
    pub fn render_to_view(
        &mut self,
        gpu: &GpuContext,
        target_view: &wgpu::TextureView,
        width: u32,
        height: u32,
        time_sec: f32,
    ) {
        let is_playing = self.media.state == MediaPlaybackState::Playing;
        let w = width.max(1);
        let h = height.max(1);
        let layout = compute_stage_layout(w, h, &self.config);
        let pos_sec = self.extrapolated_position();
        let dur_sec = self.media.duration_sec.max(0.0);
        let progress_01 = if dur_sec > 0.01 {
            (pos_sec / dur_sec).clamp(0.0, 1.0) as f32
        } else {
            0.0
        };

        let trans_sec = self.transition_started.elapsed().as_secs_f32();
        let bg_fade = smoothstep01(trans_sec / BG_CROSSFADE_SEC);
        let art_fade = smoothstep01(trans_sec / ART_CROSSFADE_SEC);
        let pal_fade = smoothstep01(trans_sec / PALETTE_LERP_SEC);
        let pal = self.palette_prev.lerp(self.palette_curr, pal_fade);

        let has_track = self.media.has_track_info();
        let show_progress = self.config.show_progress && has_track && dur_sec > 0.5;
        let motion_active = if self.needs_continuous_redraw() && is_playing {
            1.0
        } else {
            0.0
        };

        let mut spec_l = [[0.0f32; 4]; 16];
        let mut spec_r = [[0.0f32; 4]; 16];
        let mut peaks = [[0.0f32; 4]; 16];
        if self.config.visualizer_enabled {
            for i in 0..16 {
                let b = i * 4;
                spec_l[i] = [
                    self.physics.smooth_l[b],
                    self.physics.smooth_l[b + 1],
                    self.physics.smooth_l[b + 2],
                    self.physics.smooth_l[b + 3],
                ];
                spec_r[i] = [
                    self.physics.smooth_r[b],
                    self.physics.smooth_r[b + 1],
                    self.physics.smooth_r[b + 2],
                    self.physics.smooth_r[b + 3],
                ];
                peaks[i] = [
                    self.physics.peaks[b],
                    self.physics.peaks[b + 1],
                    self.physics.peaks[b + 2],
                    self.physics.peaks[b + 3],
                ];
            }
        }

        let hovered_id = match self.hovered_control {
            Some(MusicControlButton::Previous) => 0.0,
            Some(MusicControlButton::PlayPause) => 1.0,
            Some(MusicControlButton::Next) => 2.0,
            None => -1.0,
        };

        let uniforms = MusicUniforms {
            custom: self.custom_params,
            res_time_fade: [w as f32, h as f32, time_sec, bg_fade],
            art_rect: layout.art,
            prog_rect: layout.progress,
            ctrl_rect: layout.controls,
            viz_rect: layout.viz,
            flags_a: [
                self.config.backdrop.as_f32(),
                if self.config.visualizer_enabled {
                    1.0
                } else {
                    0.0
                },
                self.config.visualizer_style.as_f32(),
                if self.config.show_album_art { 1.0 } else { 0.0 },
            ],
            flags_b: [
                if show_progress { 1.0 } else { 0.0 },
                progress_01,
                if self.has_art_curr { 1.0 } else { 0.0 },
                if self.has_art_prev { 1.0 } else { 0.0 },
            ],
            flags_c: [
                art_fade,
                motion_active,
                self.art_aspect_curr,
                self.art_aspect_prev,
            ],
            flags_d: [
                self.play_ease,
                self.physics.sub_bass,
                if self.config.show_controls { 1.0 } else { 0.0 },
                hovered_id,
            ],
            color_base: [pal.base[0], pal.base[1], pal.base[2], pal.avg_luminance],
            color_mid: [
                pal.mid[0],
                pal.mid[1],
                pal.mid[2],
                if has_track { 1.0 } else { 0.0 },
            ],
            color_accent: [
                pal.accent[0],
                pal.accent[1],
                pal.accent[2],
                if is_playing { 1.0 } else { 0.0 },
            ],
            color_highlight: [pal.highlight[0], pal.highlight[1], pal.highlight[2], 0.0],
            spectrum_l: spec_l,
            spectrum_r: spec_r,
            peaks,
        };
        gpu.queue()
            .write_buffer(&self.stage_uniforms, 0, uniforms.as_bytes());

        let info_key = (
            (layout.info[2].round() as u32).max(32),
            (layout.info[3].round() as u32).max(32),
            layout.centered_text,
        );
        let time_key = (
            (layout.time[2].round() as u32).max(64),
            (layout.time[3].round() as u32).max(20),
        );
        if self.config.show_track_info {
            // Use the target track accent (not per-frame lerped accent) so text rasterizes once
            // per track change instead of every frame during the 1.4s palette transition.
            self.sync_info_texture(gpu, &layout, info_key, self.palette_curr.accent, w, h);
        }
        if show_progress {
            self.sync_time_texture(gpu, &layout, time_key, w, h, pos_sec, dur_sec);
        }

        let mut encoder = gpu
            .device()
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("music-frame-encoder"),
            });
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("music-frame-pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: target_view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                occlusion_query_set: None,
                timestamp_writes: None,
                multiview_mask: None,
            });
            pass.set_pipeline(&self.stage_pipeline);
            pass.set_bind_group(0, &self.stage_bind_group, &[]);
            pass.draw(0..3, 0..1);

            if self.config.show_track_info
                && let Some(layer) = self.info_layers.get(&info_key)
                && let Some(ref bg) = layer.bind_group
            {
                pass.set_pipeline(&self.overlay_pipeline);
                pass.set_bind_group(0, bg, &[]);
                pass.draw(0..6, 0..1);
            }
            if show_progress
                && let Some(layer) = self.time_layers.get(&time_key)
                && let Some(ref bg) = layer.bind_group
            {
                pass.set_pipeline(&self.overlay_pipeline);
                pass.set_bind_group(0, bg, &[]);
                pass.draw(0..6, 0..1);
            }
        }
        gpu.queue().submit(std::iter::once(encoder.finish()));
    }

    fn extrapolated_position(&self) -> f64 {
        let mut pos = self.media.position_sec.max(0.0);
        if self.media.state == MediaPlaybackState::Playing {
            pos += self.media_synced_at.elapsed().as_secs_f64();
        }
        if self.media.duration_sec > 0.0 {
            pos = pos.min(self.media.duration_sec);
        }
        pos
    }

    fn apply_thumbnail(&mut self, gpu: &GpuContext, bytes: Option<&[u8]>, source: &str) {
        std::mem::swap(&mut self.bg_prev, &mut self.bg_curr);
        std::mem::swap(&mut self.art_prev, &mut self.art_curr);
        self.has_art_prev = self.has_art_curr;
        self.art_aspect_prev = self.art_aspect_curr;
        self.palette_prev = self.palette_curr;

        let cover = bytes
            .and_then(decode_thumbnail_bounded)
            .map(|img| without_player_frame(img, source));
        if let Some(img) = cover {
            let (src_w, src_h) = img.dimensions();
            self.art_aspect_curr = (src_w.max(1) as f32 / src_h.max(1) as f32).clamp(0.4, 2.5);

            // Crisp cover card texture capped at 512x512 (<=1 MiB VRAM).
            let card_rgba = if src_w.max(src_h) > MAX_ART_TEXTURE_SIZE {
                img.resize(
                    MAX_ART_TEXTURE_SIZE,
                    MAX_ART_TEXTURE_SIZE,
                    FilterType::Triangle,
                )
                .to_rgba8()
            } else {
                img.to_rgba8()
            };
            self.art_curr = create_rgba_texture(
                gpu.device(),
                card_rgba.width(),
                card_rgba.height(),
                "music-art-curr",
            );
            write_rgba_texture(
                gpu.queue(),
                &self.art_curr._texture,
                card_rgba.width(),
                card_rgba.height(),
                card_rgba.as_raw(),
            );

            // Extract 4-color palette + adaptive luminance from a tiny 32x32 sample.
            let sample_32 = img
                .resize_exact(
                    PALETTE_SAMPLE_SIZE,
                    PALETTE_SAMPLE_SIZE,
                    FilterType::Triangle,
                )
                .to_rgba8();
            self.palette_curr = extract_palette(sample_32.as_raw());

            // Pre-blur artwork once on CPU into a 64x64 bokeh texture (~16 KB VRAM) with gentle
            // radius so distinct top/bottom/side hues stay separated instead of muddying.
            let mut blurred = img
                .resize_exact(BACKDROP_BLUR_SIZE, BACKDROP_BLUR_SIZE, FilterType::Triangle)
                .to_rgba8()
                .into_raw();
            box_blur_rgba_inplace(
                &mut blurred,
                BACKDROP_BLUR_SIZE as usize,
                BACKDROP_BLUR_SIZE as usize,
                BLUR_RADIUS,
                BLUR_PASSES,
            );
            self.bg_curr = create_rgba_texture(
                gpu.device(),
                BACKDROP_BLUR_SIZE,
                BACKDROP_BLUR_SIZE,
                "music-bg-curr",
            );
            write_rgba_texture(
                gpu.queue(),
                &self.bg_curr._texture,
                BACKDROP_BLUR_SIZE,
                BACKDROP_BLUR_SIZE,
                &blurred,
            );
            self.has_art_curr = true;
        } else {
            self.has_art_curr = false;
            self.art_aspect_curr = 1.0;
            self.palette_curr = MusicPalette::default();
            self.bg_curr =
                create_solid_texture(gpu.device(), gpu.queue(), 12, 16, 26, "music-bg-curr");
            self.art_curr =
                create_solid_texture(gpu.device(), gpu.queue(), 24, 28, 38, "music-art-curr");
        }

        self.refresh_stage_bindings(gpu);
        self.transition_started = Instant::now();
    }

    fn refresh_stage_bindings(&mut self, gpu: &GpuContext) {
        self.stage_bind_group = build_stage_bind_group(
            gpu.device(),
            &self.stage_bgl,
            &self.stage_uniforms,
            &self.bg_prev,
            &self.bg_curr,
            &self.art_prev,
            &self.art_curr,
            &self.grain_tex,
            self.custom_view.as_ref().unwrap_or(&self.grain_tex.view),
            &self.sampler,
            &self.grain_sampler,
        );
    }

    fn sync_info_texture(
        &mut self,
        gpu: &GpuContext,
        layout: &StageLayout,
        cache_slot: (u32, u32, bool),
        accent_rgb: [f32; 3],
        vw: u32,
        vh: u32,
    ) {
        let (tw, th, centered) = cache_slot;
        if self.info_layers.len() > 8 && !self.info_layers.contains_key(&cache_slot) {
            self.info_layers.clear();
        }
        let layer = self
            .info_layers
            .entry(cache_slot)
            .or_insert_with(|| OverlayLayer::new(gpu.device(), "music-info-uniforms"));
        let (title, artist, badge) = format_track_lines(&self.media);
        let acc_u8 = [
            (accent_rgb[0] * 255.0).round() as u8,
            (accent_rgb[1] * 255.0).round() as u8,
            (accent_rgb[2] * 255.0).round() as u8,
        ];
        let key = format!("{title}|{artist}|{badge}|{acc_u8:?}");
        if layer.cache_key != key {
            layer.cache_key = key;
            layer.scratch.resize((tw as usize) * (th as usize) * 4, 0);
            layer.scratch.fill(0);
            #[cfg(target_os = "linux")]
            {
                let block = crate::music_text::InfoBlock {
                    title: &title,
                    artist: &artist,
                    badge: &badge,
                    centered,
                };
                match crate::music_text::rasterize_info_block(&block, tw, th, &mut layer.scratch) {
                    Ok((x, y, r)) => {
                        draw_status_dot(x, y, r, acc_u8, tw, th, &mut layer.scratch);
                    }
                    Err(error) => tracing::warn!(%error, "track text not drawn"),
                }
            }
            #[cfg(not(target_os = "linux"))]
            rasterize_info_block(
                self.font_bold.as_ref().or(self.font_regular.as_ref()),
                self.font_regular.as_ref(),
                tw,
                th,
                &title,
                &artist,
                &badge,
                acc_u8,
                centered,
                &mut layer.scratch,
            );
            layer.upload_scratch_rgba(
                gpu,
                &self.overlay_bgl,
                &self.sampler,
                tw,
                th,
                "music-info-tex",
            );
        }

        let u = OverlayUniforms {
            rect_res: [layout.info[0], layout.info[1], tw as f32, th as f32],
            viewport: [vw as f32, vh as f32, 1.0, 0.0],
        };
        gpu.queue()
            .write_buffer(&layer.uniform_buffer, 0, u.as_bytes());
    }

    #[allow(clippy::too_many_arguments)]
    fn sync_time_texture(
        &mut self,
        gpu: &GpuContext,
        layout: &StageLayout,
        cache_slot: (u32, u32),
        vw: u32,
        vh: u32,
        pos_sec: f64,
        dur_sec: f64,
    ) {
        let (tw, th) = cache_slot;
        if self.time_layers.len() > 8 && !self.time_layers.contains_key(&cache_slot) {
            self.time_layers.clear();
        }
        let layer = self
            .time_layers
            .entry(cache_slot)
            .or_insert_with(|| OverlayLayer::new(gpu.device(), "music-time-uniforms"));
        let pos_label = format_duration(pos_sec);
        let dur_label = format_duration(dur_sec);
        let key = format!("{pos_label}|{dur_label}");
        if layer.cache_key != key {
            layer.cache_key = key;
            layer.scratch.resize((tw as usize) * (th as usize) * 4, 0);
            layer.scratch.fill(0);
            if let Some(ref font) = self.font_regular {
                let px = (th as f32 * 0.56).clamp(13.0, 22.0);
                draw_tabular_time(
                    font,
                    &pos_label,
                    px,
                    [245, 247, 252],
                    0.90,
                    false,
                    tw,
                    th,
                    &mut layer.scratch,
                );
                draw_tabular_time(
                    font,
                    &dur_label,
                    px,
                    [236, 240, 248],
                    0.82,
                    true,
                    tw,
                    th,
                    &mut layer.scratch,
                );
            }
            layer.upload_scratch_rgba(
                gpu,
                &self.overlay_bgl,
                &self.sampler,
                tw,
                th,
                "music-time-tex",
            );
        }

        let u = OverlayUniforms {
            rect_res: [layout.time[0], layout.time[1], tw as f32, th as f32],
            viewport: [vw as f32, vh as f32, 1.0, 0.0],
        };
        gpu.queue()
            .write_buffer(&layer.uniform_buffer, 0, u.as_bytes());
    }
}

fn format_track_lines(snap: &MediaMetadataSnapshot) -> (String, String, String) {
    if !snap.has_track_info() {
        return (
            "Waiting for music…".to_string(),
            "Play a track on Spotify or Apple Music".to_string(),
            "IDLE".to_string(),
        );
    }
    let title = if snap.title.trim().is_empty() {
        "Unknown Title".to_string()
    } else {
        snap.title.trim().to_string()
    };
    let artist = if !snap.artist.trim().is_empty() {
        snap.artist.trim().to_string()
    } else if !snap.album_artist.trim().is_empty() {
        snap.album_artist.trim().to_string()
    } else {
        String::new()
    };
    let src = snap.friendly_source_name();
    let state_word = match snap.state {
        MediaPlaybackState::Playing => "NOW PLAYING",
        MediaPlaybackState::Paused => "PAUSED",
        MediaPlaybackState::Stopped => "STOPPED",
    };
    let album_raw = snap.album_title.trim();
    // Deduplicate album name when it matches the track title (common on singles).
    let album = if !album_raw.is_empty() && !album_raw.eq_ignore_ascii_case(&title) {
        album_raw
    } else {
        ""
    };
    let badge = match (src.is_empty(), album.is_empty()) {
        (false, false) => format!(
            "{state_word}  ·  {}  ·  {}",
            src.to_ascii_uppercase(),
            album.to_ascii_uppercase()
        ),
        (false, true) => format!("{state_word}  ·  {}", src.to_ascii_uppercase()),
        (true, false) => format!("{state_word}  ·  {}", album.to_ascii_uppercase()),
        (true, true) => state_word.to_string(),
    };
    (title, artist, badge)
}

fn format_duration(secs: f64) -> String {
    let total = secs.max(0.0).floor() as u64;
    let h = total / 3600;
    let m = (total % 3600) / 60;
    let s = total % 60;
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

#[cfg(not(target_os = "linux"))]
#[allow(clippy::too_many_arguments)]
fn rasterize_info_block(
    bold_font: Option<&Font>,
    reg_font: Option<&Font>,
    width: u32,
    height: u32,
    title: &str,
    artist: &str,
    badge: &str,
    accent_rgb: [u8; 3],
    centered: bool,
    out_rgba: &mut [u8],
) {
    let Some(reg) = reg_font.or(bold_font) else {
        return;
    };
    let bold = bold_font.unwrap_or(reg);
    let h = height as f32;
    let badge_px = (h * 0.12).clamp(11.5, 16.5);
    let title_px = (h * 0.34).clamp(24.0, 62.0);
    let artist_px = (h * 0.19).clamp(15.0, 34.0);
    let align = if centered {
        HorizontalAlign::Center
    } else {
        HorizontalAlign::Left
    };

    // Eyebrow row: glowing accent status dot + tracked-out uppercase label (+0.12em).
    let badge_y = (h * 0.05).round();
    let dot_r = (badge_px * 0.28).max(3.2);
    let dot_gap = dot_r * 3.1;
    let badge_w = measure_tracked_text(reg, badge, badge_px, badge_px * 0.12)
        .min((width as f32 - dot_gap - 8.0).max(8.0));
    let eyebrow_x = if centered {
        ((width as f32 - (dot_gap + badge_w)) * 0.5).max(0.0)
    } else {
        0.0
    };
    draw_status_dot(
        eyebrow_x + dot_r + 1.0,
        badge_y + badge_px * 0.58,
        dot_r,
        accent_rgb,
        width,
        height,
        out_rgba,
    );
    draw_tracked_line(
        reg,
        badge,
        badge_px,
        badge_px * 0.12,
        [244, 246, 252],
        0.82,
        eyebrow_x + dot_gap,
        badge_y,
        (width as f32 - eyebrow_x - dot_gap).max(8.0),
        width,
        height,
        out_rgba,
    );

    // Song title with tight display tracking (-0.02em) and graceful ellipsis truncation.
    let title_y = (h * 0.23).round();
    draw_tracked_title(
        bold,
        title,
        title_px,
        -title_px * 0.020,
        [255, 255, 255],
        1.0,
        align,
        title_y,
        width as f32,
        width,
        height,
        out_rgba,
    );

    if !artist.is_empty() {
        let artist_y = (title_y + title_px * 1.24).round();
        draw_wrapped_line(
            reg,
            artist,
            artist_px,
            [240, 243, 250],
            0.90,
            align,
            artist_y,
            width as f32,
            width,
            height,
            out_rgba,
        );
    }
}

fn draw_status_dot(
    cx: f32,
    cy: f32,
    r: f32,
    rgb: [u8; 3],
    tex_w: u32,
    tex_h: u32,
    out_rgba: &mut [u8],
) {
    let x0 = (cx - r * 3.0).floor().max(0.0) as u32;
    let x1 = (cx + r * 3.0).ceil().min(tex_w as f32) as u32;
    let y0 = (cy - r * 3.0).floor().max(0.0) as u32;
    let y1 = (cy + r * 3.0).ceil().min(tex_h as f32) as u32;
    for y in y0..y1 {
        for x in x0..x1 {
            let d = ((x as f32 + 0.5 - cx).powi(2) + (y as f32 + 0.5 - cy).powi(2)).sqrt();
            let core = (r + 0.6 - d).clamp(0.0, 1.0);
            let glow = (-d / (r * 1.4)).exp() * 0.42;
            let a = core.max(glow).clamp(0.0, 1.0);
            if a > 0.005 {
                blend_pixel(out_rgba, tex_w as usize, x as usize, y as usize, rgb, a);
            }
        }
    }
}

#[cfg(not(target_os = "linux"))]
fn measure_tracked_text(font: &Font, text: &str, px: f32, tracking: f32) -> f32 {
    let mut w = 0.0f32;
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        w += font.metrics(ch, px).advance_width;
        if chars.peek().is_some() {
            w += tracking;
        }
    }
    w
}

#[cfg(not(target_os = "linux"))]
#[allow(clippy::too_many_arguments)]
fn draw_tracked_line(
    font: &Font,
    text: &str,
    px: f32,
    tracking: f32,
    rgb: [u8; 3],
    opacity: f32,
    start_x: f32,
    y: f32,
    max_width: f32,
    tex_w: u32,
    tex_h: u32,
    out_rgba: &mut [u8],
) {
    let lm = font.horizontal_line_metrics(px);
    let baseline_y = y + lm.map_or(px * 0.85, |m| m.ascent);
    let mut pen_x = start_x;
    let limit_x = start_x + max_width;
    for ch in text.chars() {
        let (metrics, bitmap) = font.rasterize(ch, px);
        if pen_x + metrics.advance_width > limit_x && pen_x > start_x {
            break;
        }
        blit_glyph(
            &metrics,
            &bitmap,
            (pen_x + metrics.xmin as f32).round() as i32,
            (baseline_y - metrics.height as f32 - metrics.ymin as f32).round() as i32,
            rgb,
            opacity,
            tex_w as usize,
            tex_h as usize,
            out_rgba,
        );
        pen_x += metrics.advance_width + tracking;
    }
}

#[cfg(not(target_os = "linux"))]
#[allow(clippy::too_many_arguments)]
fn draw_tracked_title(
    font: &Font,
    text: &str,
    px: f32,
    tracking: f32,
    rgb: [u8; 3],
    opacity: f32,
    align: HorizontalAlign,
    y: f32,
    max_width: f32,
    tex_w: u32,
    tex_h: u32,
    out_rgba: &mut [u8],
) {
    let full_w = measure_tracked_text(font, text, px, tracking);
    let rendered = if full_w <= max_width {
        text.to_string()
    } else {
        let ell_w = font.metrics('…', px).advance_width;
        let mut s = String::new();
        let mut acc = 0.0f32;
        for ch in text.chars() {
            let cw = font.metrics(ch, px).advance_width + tracking;
            if acc + cw + ell_w > max_width {
                break;
            }
            s.push(ch);
            acc += cw;
        }
        s.truncate(s.trim_end().len());
        s.push('…');
        s
    };
    let w = measure_tracked_text(font, &rendered, px, tracking);
    let start_x = match align {
        HorizontalAlign::Center => ((max_width - w) * 0.5).max(0.0),
        HorizontalAlign::Right => (max_width - w).max(0.0),
        HorizontalAlign::Left => 0.0,
    };
    draw_tracked_line(
        font, &rendered, px, tracking, rgb, opacity, start_x, y, max_width, tex_w, tex_h, out_rgba,
    );
}

#[allow(clippy::too_many_arguments)]
fn draw_tabular_time(
    font: &Font,
    text: &str,
    px: f32,
    rgb: [u8; 3],
    opacity: f32,
    right_align: bool,
    tex_w: u32,
    tex_h: u32,
    out_rgba: &mut [u8],
) {
    // Fixed advance width across digits 0..=9 prevents horizontal jitter on tick updates.
    let digit_adv = ('0'..='9')
        .map(|d| font.metrics(d, px).advance_width)
        .fold(0.0f32, f32::max);
    let char_adv = |ch: char| -> f32 {
        if ch.is_ascii_digit() {
            digit_adv
        } else {
            font.metrics(ch, px).advance_width
        }
    };
    let total_w: f32 = text.chars().map(char_adv).sum();
    let lm = font.horizontal_line_metrics(px);
    let baseline_y = (tex_h as f32 - px) * 0.5 + lm.map_or(px * 0.85, |m| m.ascent);
    let mut pen_x = if right_align {
        (tex_w as f32 - total_w).max(0.0)
    } else {
        0.0
    };
    for ch in text.chars() {
        let cell_w = char_adv(ch);
        let (metrics, bitmap) = font.rasterize(ch, px);
        let gx = pen_x + (cell_w - metrics.advance_width) * 0.5 + metrics.xmin as f32;
        let gy = baseline_y - metrics.height as f32 - metrics.ymin as f32;
        blit_glyph(
            &metrics,
            &bitmap,
            gx.round() as i32,
            gy.round() as i32,
            rgb,
            opacity,
            tex_w as usize,
            tex_h as usize,
            out_rgba,
        );
        pen_x += cell_w;
    }
}

#[cfg(not(target_os = "linux"))]
#[allow(clippy::too_many_arguments)]
fn draw_wrapped_line(
    font: &Font,
    text: &str,
    px_size: f32,
    rgb: [u8; 3],
    opacity: f32,
    align_h: HorizontalAlign,
    y: f32,
    max_width: f32,
    tex_w: u32,
    tex_h: u32,
    out_rgba: &mut [u8],
) {
    if text.is_empty() || max_width < 8.0 {
        return;
    }
    let fonts = [font];
    let settings = LayoutSettings {
        x: 0.0,
        y,
        max_width: Some(max_width),
        max_height: Some((px_size * 1.45).ceil()),
        horizontal_align: align_h,
        vertical_align: VerticalAlign::Top,
        line_height: 1.08,
        wrap_style: WrapStyle::Word,
        wrap_hard_breaks: true,
    };
    let mut layout = Layout::new(CoordinateSystem::PositiveYDown);
    layout.reset(&settings);
    layout.append(&fonts, &TextStyle::new(text, px_size, 0));
    if let Some(lines) = layout.lines()
        && lines.len() > 1
    {
        let mut s: String = layout
            .glyphs()
            .iter()
            .take(lines[0].glyph_end)
            .map(|g| g.parent)
            .collect();
        let trimmed = s.trim_end();
        let keep = trimmed.chars().count().saturating_sub(1);
        s = trimmed.chars().take(keep).collect();
        s.push('…');
        layout.reset(&settings);
        layout.append(&fonts, &TextStyle::new(&s, px_size, 0));
    }
    for glyph in layout.glyphs() {
        if glyph.width == 0 || glyph.height == 0 {
            continue;
        }
        let (metrics, bitmap) = font.rasterize_indexed(glyph.key.glyph_index, glyph.key.px);
        blit_glyph(
            &metrics,
            &bitmap,
            glyph.x.round() as i32,
            glyph.y.round() as i32,
            rgb,
            opacity,
            tex_w as usize,
            tex_h as usize,
            out_rgba,
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn blit_glyph(
    metrics: &fontdue::Metrics,
    bitmap: &[u8],
    gx: i32,
    gy: i32,
    rgb: [u8; 3],
    opacity: f32,
    w: usize,
    h: usize,
    out_rgba: &mut [u8],
) {
    for row in 0..metrics.height {
        let py = gy + row as i32;
        if py < 0 || py >= h as i32 {
            continue;
        }
        for col in 0..metrics.width {
            let px = gx + col as i32;
            if px < 0 || px >= w as i32 {
                continue;
            }
            let cov = bitmap[row * metrics.width + col];
            if cov == 0 {
                continue;
            }
            let a = (f32::from(cov) / 255.0).powf(0.62) * opacity;
            blend_pixel(out_rgba, w, px as usize, py as usize, rgb, a);
        }
    }
}

/// Premultiplied Porter-Duff source-over composite (eliminates dark bilinear edge halos).
fn blend_pixel(out_rgba: &mut [u8], w: usize, x: usize, y: usize, rgb: [u8; 3], a: f32) {
    let idx = (y * w + x) * 4;
    let inv = 1.0 - a;
    let pr = f32::from(rgb[0]) * a + f32::from(out_rgba[idx]) * inv;
    let pg = f32::from(rgb[1]) * a + f32::from(out_rgba[idx + 1]) * inv;
    let pb = f32::from(rgb[2]) * a + f32::from(out_rgba[idx + 2]) * inv;
    let pa = a * 255.0 + f32::from(out_rgba[idx + 3]) * inv;
    out_rgba[idx] = pr.round().clamp(0.0, 255.0) as u8;
    out_rgba[idx + 1] = pg.round().clamp(0.0, 255.0) as u8;
    out_rgba[idx + 2] = pb.round().clamp(0.0, 255.0) as u8;
    out_rgba[idx + 3] = pa.round().clamp(0.0, 255.0) as u8;
}

fn decode_thumbnail_bounded(raw: &[u8]) -> Option<image::DynamicImage> {
    let mut reader = image::ImageReader::new(std::io::Cursor::new(raw))
        .with_guessed_format()
        .ok()?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(4096);
    limits.max_image_height = Some(4096);
    limits.max_alloc = Some(64 * 1024 * 1024);
    reader.limits(limits);
    reader.decode().ok()
}

/// Reads the background picture at `path`, made no larger than `screen_side` and blurred by
/// `blur`, whose unit is a pixel of a picture 1920 wide.
fn background_picture(
    path: &std::path::Path,
    screen_side: u32,
    blur: u8,
) -> Result<image::RgbaImage, String> {
    const MAX_BYTES: u64 = 32 * 1024 * 1024;
    let meta = std::fs::metadata(path).map_err(|e| e.to_string())?;
    if !meta.is_file() || meta.len() > MAX_BYTES {
        return Err("the background is not a file of at most 32 MB".into());
    }
    let bytes = std::fs::read(path).map_err(|e| e.to_string())?;
    let mut image =
        decode_thumbnail_bounded(&bytes).ok_or("unsupported or oversized background picture")?;
    let side = screen_side.max(640);
    if image.width().max(image.height()) > side {
        image = image.resize(side, side, FilterType::Triangle);
    }
    let image = image.into_rgba8();
    Ok(if blur == 0 {
        image
    } else {
        let sigma = f32::from(blur) * image.width() as f32 / 1920.0;
        image::imageops::fast_blur(&image, sigma)
    })
}

fn load_music_fonts() -> (Option<Font>, Option<Font>) {
    // Prefer Segoe UI Semibold / Bold on Windows for crisp Apple-like editorial clarity.
    #[cfg(not(target_os = "linux"))]
    let reg_candidates = [
        r"C:\Windows\Fonts\seguisb.ttf",
        r"C:\Windows\Fonts\segoeui.ttf",
        r"C:\Windows\Fonts\arial.ttf",
    ];
    #[cfg(not(target_os = "linux"))]
    let bold_candidates = [
        r"C:\Windows\Fonts\segoeuib.ttf",
        r"C:\Windows\Fonts\seguisb.ttf",
        r"C:\Windows\Fonts\arialbd.ttf",
    ];
    #[cfg(target_os = "linux")]
    let reg_candidates = [
        "DejaVuSans.ttf",
        "LiberationSans-Regular.ttf",
        "AdwaitaSans-Regular.ttf",
        "NotoSans-Regular.ttf",
    ];
    #[cfg(target_os = "linux")]
    let bold_candidates = [
        "DejaVuSans-Bold.ttf",
        "LiberationSans-Bold.ttf",
        "NotoSans-Bold.ttf",
    ];

    let reg = load_system_font_candidates(&reg_candidates)
        .and_then(|b| Font::from_bytes(b, FontSettings::default()).ok());
    let bold = load_system_font_candidates(&bold_candidates)
        .and_then(|b| Font::from_bytes(b, FontSettings::default()).ok());
    (reg, bold)
}

fn smoothstep01(x: f32) -> f32 {
    let t = x.clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

fn create_rgba_texture(
    device: &wgpu::Device,
    width: u32,
    height: u32,
    label: &str,
) -> OwnedTexture {
    let w = width.max(1);
    let h = height.max(1);
    let tex = device.create_texture(&wgpu::TextureDescriptor {
        label: Some(label),
        size: wgpu::Extent3d {
            width: w,
            height: h,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8Unorm,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
        texture_binding_view_dimension: None,
    });
    let view = tex.create_view(&wgpu::TextureViewDescriptor::default());
    OwnedTexture {
        _texture: tex,
        view,
        width: w,
        height: h,
    }
}

fn create_solid_texture(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    r: u8,
    g: u8,
    b: u8,
    label: &str,
) -> OwnedTexture {
    let tex = create_rgba_texture(device, 1, 1, label);
    write_rgba_texture(queue, &tex._texture, 1, 1, &[r, g, b, 255]);
    tex
}

fn write_rgba_texture(
    queue: &wgpu::Queue,
    texture: &wgpu::Texture,
    width: u32,
    height: u32,
    rgba: &[u8],
) {
    queue.write_texture(
        wgpu::TexelCopyTextureInfo {
            texture,
            mip_level: 0,
            origin: wgpu::Origin3d::ZERO,
            aspect: wgpu::TextureAspect::All,
        },
        rgba,
        wgpu::TexelCopyBufferLayout {
            offset: 0,
            bytes_per_row: Some(width * 4),
            rows_per_image: Some(height),
        },
        wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
    );
}

#[allow(clippy::too_many_arguments)]
fn build_stage_bind_group(
    device: &wgpu::Device,
    bgl: &wgpu::BindGroupLayout,
    uniforms: &wgpu::Buffer,
    bg_prev: &OwnedTexture,
    bg_curr: &OwnedTexture,
    art_prev: &OwnedTexture,
    art_curr: &OwnedTexture,
    grain_tex: &OwnedTexture,
    custom_view: &wgpu::TextureView,
    sampler: &wgpu::Sampler,
    grain_sampler: &wgpu::Sampler,
) -> wgpu::BindGroup {
    device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("music-stage-bg"),
        layout: bgl,
        entries: &[
            wgpu::BindGroupEntry {
                binding: 0,
                resource: uniforms.as_entire_binding(),
            },
            wgpu::BindGroupEntry {
                binding: 1,
                resource: wgpu::BindingResource::TextureView(&bg_prev.view),
            },
            wgpu::BindGroupEntry {
                binding: 2,
                resource: wgpu::BindingResource::TextureView(&bg_curr.view),
            },
            wgpu::BindGroupEntry {
                binding: 3,
                resource: wgpu::BindingResource::TextureView(&art_prev.view),
            },
            wgpu::BindGroupEntry {
                binding: 4,
                resource: wgpu::BindingResource::TextureView(&art_curr.view),
            },
            wgpu::BindGroupEntry {
                binding: 5,
                resource: wgpu::BindingResource::TextureView(&grain_tex.view),
            },
            wgpu::BindGroupEntry {
                binding: 6,
                resource: wgpu::BindingResource::Sampler(sampler),
            },
            wgpu::BindGroupEntry {
                binding: 7,
                resource: wgpu::BindingResource::Sampler(grain_sampler),
            },
            wgpu::BindGroupEntry {
                binding: 8,
                resource: wgpu::BindingResource::TextureView(custom_view),
            },
        ],
    })
}

const fn uniform_bgl_entry(binding: u32) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
        ty: wgpu::BindingType::Buffer {
            ty: wgpu::BufferBindingType::Uniform,
            has_dynamic_offset: false,
            min_binding_size: None,
        },
        count: None,
    }
}

const fn texture_bgl_entry(binding: u32) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::FRAGMENT,
        ty: wgpu::BindingType::Texture {
            sample_type: wgpu::TextureSampleType::Float { filterable: true },
            view_dimension: wgpu::TextureViewDimension::D2,
            multisampled: false,
        },
        count: None,
    }
}

const fn sampler_bgl_entry(binding: u32) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::FRAGMENT,
        ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
        count: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_background_picture_is_cut_to_the_screen_and_blurred() {
        let path = std::env::temp_dir().join(format!("frame-rust-bg-{}.png", std::process::id()));
        // Black on the left, white on the right.
        image::RgbaImage::from_fn(2000, 1000, |x, _| {
            image::Rgba(if x < 1000 { [0, 0, 0, 255] } else { [255; 4] })
        })
        .save(&path)
        .unwrap();
        let sharp = background_picture(&path, 1280, 0).unwrap();
        assert_eq!(sharp.dimensions(), (1280, 640));
        assert_eq!(sharp.get_pixel(620, 320)[0], 0);
        let soft = background_picture(&path, 1280, 24).unwrap();
        let edge = soft.get_pixel(640, 320)[0];
        assert!((40..215).contains(&edge), "the edge is spread: {edge}");
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn parses_backdrop_and_visualizer_styles() {
        assert_eq!(
            MusicBackdropStyle::parse("gradient"),
            MusicBackdropStyle::Gradient
        );
        assert_eq!(
            MusicBackdropStyle::parse("minimal"),
            MusicBackdropStyle::Minimal
        );
        assert_eq!(MusicBackdropStyle::parse("blur"), MusicBackdropStyle::Blur);
        assert_eq!(
            MusicVisualizerStyle::parse("mirror"),
            MusicVisualizerStyle::Mirror
        );
        assert_eq!(
            MusicVisualizerStyle::parse("silk"),
            MusicVisualizerStyle::Wave
        );
        assert_eq!(
            MusicVisualizerStyle::parse("bars"),
            MusicVisualizerStyle::Bars
        );
    }

    #[test]
    fn formats_durations_and_deduplicates_single_album_name() {
        assert_eq!(format_duration(0.0), "0:00");
        assert_eq!(format_duration(65.9), "1:05");
        assert_eq!(format_duration(3723.0), "1:02:03");

        let single = MediaMetadataSnapshot {
            title: "Midnight City".into(),
            artist: "M83".into(),
            album_title: "Midnight City".into(),
            source_app_id: "Spotify.exe".into(),
            state: MediaPlaybackState::Playing,
            ..Default::default()
        };
        let (t, a, badge) = format_track_lines(&single);
        assert_eq!(t, "Midnight City");
        assert_eq!(a, "M83");
        assert_eq!(badge, "NOW PLAYING  ·  SPOTIFY");
    }

    #[test]
    fn viz_physics_applies_asymmetric_attack_decay_and_peak_hold() {
        let mut phys = VizPhysics::default();
        let mut loud = AudioSpectrumSnapshot::SILENT;
        loud.left_64[0] = 0.9;
        loud.right_64[0] = 0.9;
        loud.left_64[10] = 0.8;
        loud.peak = 0.9;
        for _ in 0..8 {
            phys.step(&loud, true, 1.0 / 60.0);
        }
        assert!(phys.sub_bass > 0.35);
        assert!(phys.peaks[10] >= phys.smooth_l[10]);

        let prev_peak = phys.peaks[10];
        phys.step(&AudioSpectrumSnapshot::SILENT, false, 1.0 / 60.0);
        // Peak decays slower than smooth energy after silence begins.
        assert!(phys.peaks[10] <= prev_peak);
        assert!(phys.peaks[10] >= phys.smooth_l[10]);
    }

    #[test]
    fn music_wgsl_shaders_parse_and_validate() {
        for (name, src) in [
            ("MUSIC_STAGE_WGSL", MUSIC_STAGE_WGSL),
            ("MUSIC_OVERLAY_WGSL", MUSIC_OVERLAY_WGSL),
        ] {
            let module = naga::front::wgsl::parse_str(src)
                .unwrap_or_else(|e| panic!("{name} failed WGSL parse:\n{}", e.emit_to_string(src)));
            let mut validator = naga::valid::Validator::new(
                naga::valid::ValidationFlags::all(),
                naga::valid::Capabilities::all(),
            );
            validator
                .validate(&module)
                .unwrap_or_else(|e| panic!("{name} failed WGSL validation: {e:?}"));
        }
    }
}
