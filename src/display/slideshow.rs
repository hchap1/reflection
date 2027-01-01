//! The photo and its transitions, drawn with a dedicated GPU pipeline.
//!
//! Each frame is one draw call: a single triangle covering the whole screen,
//! whose fragment shader fits the blurred backdrop (cover) and the photo
//! (contain) for both the outgoing and incoming slide and mixes them by the
//! crossfade's progress. Nothing is alpha-blended onto what was drawn before.
//!
//! This replaced composing the frame from iced `image` widgets, which drew
//! four overlapping translucent full-screen quads per crossfade frame through
//! iced's shared texture atlas, uploading large photos asynchronously and
//! freeing them as each fade ended. On the Raspberry Pi's tile-based V3D GPU
//! that produced a diagonal line of white tiles along the seam between each
//! quad's two triangles during transitions, worse the faster the fade. A lone
//! oversized triangle has no seam, and photos here live in their own textures,
//! uploaded once and released only when no longer drawn.

use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use iced::mouse;
use iced::wgpu;
use iced::widget::shader::{self, Viewport};
use iced::Rectangle;

use crate::backend::directories::image::ReflectionImage;

/// RGBA pixels bound for the GPU, with an identity that survives cloning.
///
/// The id is what the pipeline caches uploads by: the same photo drawn on
/// many frames is uploaded once, and a texture is freed as soon as no frame
/// refers to its id any more.
#[derive(Clone)]
pub struct Texture {
    id: u64,
    width: u32,
    height: u32,
    pixels: Arc<Vec<u8>>,
}

impl Texture {
    pub fn new(image: ReflectionImage) -> Self {
        static NEXT_ID: AtomicU64 = AtomicU64::new(1);

        // A buffer that does not match its dimensions would make the upload
        // panic; show a single black pixel instead.
        let (width, height, pixels) =
            if image.width > 0 && image.height > 0
                && image.data.len() == image.width as usize * image.height as usize * 4
            {
                (image.width, image.height, image.data)
            } else {
                (1, 1, vec![0, 0, 0, 255])
            };

        Self {
            id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
            width,
            height,
            pixels: Arc::new(pixels),
        }
    }
}

impl std::fmt::Debug for Texture {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Texture#{} ({}x{})", self.id, self.width, self.height)
    }
}

/// A photo as it is shown: the photo itself and its blurred backdrop.
#[derive(Clone, Debug)]
pub struct Slide {
    pub photo: Texture,
    pub backdrop: Texture,
}

/// The program behind the `Shader` widget: what to draw this frame.
pub struct Slideshow {
    pub current: Slide,
    // The outgoing slide while a crossfade runs, and how far it has got
    pub previous: Option<(Slide, f32)>,
    // Textures to upload now, ahead of being shown
    pub preload: Vec<Texture>,
}

impl<Message> shader::Program<Message> for Slideshow {
    type State = ();
    type Primitive = Frame;

    fn draw(&self, _state: &(), _cursor: mouse::Cursor, _bounds: Rectangle) -> Frame {
        let (previous, progress) = match &self.previous {
            Some((slide, progress)) => (slide.clone(), progress.clamp(0.0, 1.0)),
            // No fade: the current slide in both slots, fully shown
            None => (self.current.clone(), 1.0),
        };

        Frame {
            current: self.current.clone(),
            previous,
            progress,
            preload: self.preload.clone(),
        }
    }
}

#[derive(Debug)]
pub struct Frame {
    current: Slide,
    previous: Slide,
    progress: f32,
    preload: Vec<Texture>,
}

/// Matches `Uniforms` in the shader: three vec4s.
#[repr(C)]
#[derive(Clone, Copy)]
struct Uniforms {
    // screen width, screen height, progress, unused
    screen: [f32; 4],
    // photo width, photo height, backdrop width, backdrop height
    current: [f32; 4],
    previous: [f32; 4],
}

impl Uniforms {
    fn bytes(&self) -> Vec<u8> {
        [self.screen, self.current, self.previous]
            .iter()
            .flatten()
            .flat_map(|value| value.to_ne_bytes())
            .collect()
    }
}

const UNIFORMS_SIZE: u64 = 48;

pub struct Pipeline {
    pipeline: wgpu::RenderPipeline,
    layout: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
    uniforms: wgpu::Buffer,
    texture_format: wgpu::TextureFormat,
    textures: HashMap<u64, wgpu::TextureView>,
    // The textures the bind group refers to, and the bind group itself
    bound: Option<([u64; 4], wgpu::BindGroup)>,
}

impl shader::Pipeline for Pipeline {
    fn new(device: &wgpu::Device, _queue: &wgpu::Queue, format: wgpu::TextureFormat) -> Self {
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("reflection slideshow"),
            source: wgpu::ShaderSource::Wgsl(Cow::Borrowed(SHADER)),
        });

        let texture_entry = |binding| wgpu::BindGroupLayoutEntry {
            binding,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Texture {
                sample_type: wgpu::TextureSampleType::Float { filterable: true },
                view_dimension: wgpu::TextureViewDimension::D2,
                multisampled: false,
            },
            count: None,
        };

        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("reflection slideshow"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
                texture_entry(2),
                texture_entry(3),
                texture_entry(4),
                texture_entry(5),
            ],
        });

        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("reflection slideshow"),
            bind_group_layouts: &[&layout],
            push_constant_ranges: &[],
        });

        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("reflection slideshow"),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: &module,
                entry_point: Some("vs_main"),
                compilation_options: Default::default(),
                buffers: &[],
            },
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            fragment: Some(wgpu::FragmentState {
                module: &module,
                entry_point: Some("fs_main"),
                compilation_options: Default::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format,
                    // Opaque: every pixel is written outright
                    blend: None,
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            multiview: None,
            cache: None,
        });

        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("reflection slideshow"),
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });

        let uniforms = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("reflection slideshow"),
            size: UNIFORMS_SIZE,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });

        // Match how iced treats colour: with an sRGB surface, sample photos as
        // sRGB so the mix happens in linear light and is encoded on output;
        // otherwise pass the stored values straight through, as iced does.
        let texture_format = if format.is_srgb() {
            wgpu::TextureFormat::Rgba8UnormSrgb
        } else {
            wgpu::TextureFormat::Rgba8Unorm
        };

        Self {
            pipeline,
            layout,
            sampler,
            uniforms,
            texture_format,
            textures: HashMap::new(),
            bound: None,
        }
    }
}

impl Pipeline {
    fn upload(&mut self, device: &wgpu::Device, queue: &wgpu::Queue, texture: &Texture) {
        if self.textures.contains_key(&texture.id) {
            return;
        }

        let size = wgpu::Extent3d {
            width: texture.width,
            height: texture.height,
            depth_or_array_layers: 1,
        };

        let gpu_texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("reflection photo"),
            size,
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: self.texture_format,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });

        queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &gpu_texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            &texture.pixels,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(texture.width * 4),
                rows_per_image: Some(texture.height),
            },
            size,
        );

        self.textures.insert(
            texture.id,
            gpu_texture.create_view(&wgpu::TextureViewDescriptor::default()),
        );
    }
}

impl shader::Primitive for Frame {
    type Pipeline = Pipeline;

    fn prepare(
        &self,
        pipeline: &mut Pipeline,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        bounds: &Rectangle,
        _viewport: &Viewport,
    ) {
        let drawn = [
            &self.current.photo,
            &self.current.backdrop,
            &self.previous.photo,
            &self.previous.backdrop,
        ];

        for texture in drawn.iter().copied().chain(self.preload.iter()) {
            pipeline.upload(device, queue, texture);
        }

        // Free every texture this frame neither draws nor preloads. wgpu
        // keeps a texture alive until the GPU has finished with it, so this
        // cannot pull it out from under a frame still in flight.
        pipeline.textures.retain(|id, _| {
            drawn.iter().any(|texture| texture.id == *id)
                || self.preload.iter().any(|texture| texture.id == *id)
        });

        let ids = drawn.map(|texture| texture.id);
        if pipeline.bound.as_ref().map(|(bound, _)| *bound) != Some(ids) {
            let views = ids.map(|id| &pipeline.textures[&id]);
            let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("reflection slideshow"),
                layout: &pipeline.layout,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: pipeline.uniforms.as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: wgpu::BindingResource::Sampler(&pipeline.sampler),
                    },
                    wgpu::BindGroupEntry { binding: 2, resource: wgpu::BindingResource::TextureView(views[0]) },
                    wgpu::BindGroupEntry { binding: 3, resource: wgpu::BindingResource::TextureView(views[1]) },
                    wgpu::BindGroupEntry { binding: 4, resource: wgpu::BindingResource::TextureView(views[2]) },
                    wgpu::BindGroupEntry { binding: 5, resource: wgpu::BindingResource::TextureView(views[3]) },
                ],
            });
            pipeline.bound = Some((ids, bind_group));
        }

        let dimensions = |slide: &Slide| [
            slide.photo.width as f32,
            slide.photo.height as f32,
            slide.backdrop.width as f32,
            slide.backdrop.height as f32,
        ];

        let uniforms = Uniforms {
            screen: [bounds.width.max(1.0), bounds.height.max(1.0), self.progress, 0.0],
            current: dimensions(&self.current),
            previous: dimensions(&self.previous),
        };
        queue.write_buffer(&pipeline.uniforms, 0, &uniforms.bytes());
    }

    fn draw(&self, pipeline: &Pipeline, render_pass: &mut wgpu::RenderPass<'_>) -> bool {
        let Some((_, bind_group)) = &pipeline.bound else {
            return true;
        };
        render_pass.set_pipeline(&pipeline.pipeline);
        render_pass.set_bind_group(0, bind_group, &[]);
        render_pass.draw(0..3, 0..1);
        true
    }
}

const SHADER: &str = r#"
struct Uniforms {
    screen: vec4<f32>,
    current: vec4<f32>,
    previous: vec4<f32>,
};

@group(0) @binding(0) var<uniform> u: Uniforms;
@group(0) @binding(1) var smp: sampler;
@group(0) @binding(2) var current_photo: texture_2d<f32>;
@group(0) @binding(3) var current_backdrop: texture_2d<f32>;
@group(0) @binding(4) var previous_photo: texture_2d<f32>;
@group(0) @binding(5) var previous_backdrop: texture_2d<f32>;

struct VertexOut {
    @builtin(position) position: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

// One triangle large enough to cover the whole viewport: no seam between
// triangles for the rasteriser to split tiles along.
@vertex
fn vs_main(@builtin(vertex_index) index: u32) -> VertexOut {
    let uv = vec2<f32>(f32((index << 1u) & 2u), f32(index & 2u));
    var out: VertexOut;
    out.position = vec4<f32>(uv.x * 2.0 - 1.0, 1.0 - uv.y * 2.0, 0.0, 1.0);
    out.uv = uv;
    return out;
}

// Screen position -> image position for an image scaled to cover the screen
fn cover(uv: vec2<f32>, image: vec2<f32>) -> vec2<f32> {
    let screen_aspect = u.screen.x / u.screen.y;
    let image_aspect = image.x / max(image.y, 1.0);
    if (image_aspect > screen_aspect) {
        return vec2<f32>(0.5 + (uv.x - 0.5) * screen_aspect / image_aspect, uv.y);
    }
    return vec2<f32>(uv.x, 0.5 + (uv.y - 0.5) * image_aspect / screen_aspect);
}

// Screen position -> image position for an image scaled to fit within the
// screen, centred; outside [0, 1] where the image does not reach.
fn contain(uv: vec2<f32>, image: vec2<f32>) -> vec2<f32> {
    let screen_aspect = u.screen.x / u.screen.y;
    let image_aspect = image.x / max(image.y, 1.0);
    if (image_aspect > screen_aspect) {
        return vec2<f32>(uv.x, 0.5 + (uv.y - 0.5) * image_aspect / screen_aspect);
    }
    return vec2<f32>(0.5 + (uv.x - 0.5) * screen_aspect / image_aspect, uv.y);
}

fn inside(p: vec2<f32>) -> bool {
    return p.x >= 0.0 && p.x <= 1.0 && p.y >= 0.0 && p.y <= 1.0;
}

@fragment
fn fs_main(in: VertexOut) -> @location(0) vec4<f32> {
    // Explicit level-0 sampling: no derivatives, so sampling is well defined
    // whatever path a pixel takes through the branches.
    let current_photo_uv = contain(in.uv, u.current.xy);
    var current = textureSampleLevel(current_backdrop, smp, cover(in.uv, u.current.zw), 0.0).rgb;
    let current_sharp = textureSampleLevel(current_photo, smp, current_photo_uv, 0.0).rgb;
    if (inside(current_photo_uv)) {
        current = current_sharp;
    }

    let previous_photo_uv = contain(in.uv, u.previous.xy);
    var previous = textureSampleLevel(previous_backdrop, smp, cover(in.uv, u.previous.zw), 0.0).rgb;
    let previous_sharp = textureSampleLevel(previous_photo, smp, previous_photo_uv, 0.0).rgb;
    if (inside(previous_photo_uv)) {
        previous = previous_sharp;
    }

    return vec4<f32>(mix(previous, current, u.screen.z), 1.0);
}
"#;
