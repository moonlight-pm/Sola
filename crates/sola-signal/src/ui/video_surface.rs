//! GPU video presentation surface using Iced's `shader::Program`.
//!
//! Updating persistent `R8Unorm` Y/U/V textures in place avoids `iced_wgpu`'s
//! async image-atlas upload path (which blanks large frames and allocates a new
//! GPU texture per frame) and keeps YUV→RGB, rotation, and scaling on the GPU.

use std::sync::Arc;

use iced::widget::shader::{self, Action, Viewport};
use iced::{Event, Rectangle, Size, mouse};

use super::Msg;
use crate::media::video::{ColorMatrix, FrameSlot, VideoFrame};

pub struct VideoSurface {
    pub frames: Arc<FrameSlot>,
}

impl shader::Program<Msg> for VideoSurface {
    type State = ();
    type Primitive = Primitive;

    fn update(
        &self,
        _state: &mut (),
        event: &Event,
        bounds: Rectangle,
        cursor: mouse::Cursor,
    ) -> Option<Action<Msg>> {
        if cursor.is_over(bounds)
            && matches!(event, Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)))
        {
            return Some(Action::publish(Msg::VideoToggle).and_capture());
        }
        None
    }

    fn draw(&self, _state: &(), _cursor: mouse::Cursor, _bounds: Rectangle) -> Primitive {
        Primitive { frames: Arc::clone(&self.frames) }
    }

    fn mouse_interaction(&self, _state: &(), bounds: Rectangle, cursor: mouse::Cursor) -> mouse::Interaction {
        if cursor.is_over(bounds) { mouse::Interaction::Pointer } else { mouse::Interaction::default() }
    }
}

pub struct Primitive {
    frames: Arc<FrameSlot>,
}

impl std::fmt::Debug for Primitive {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("VideoPrimitive")
    }
}

impl shader::Primitive for Primitive {
    type Pipeline = Pipeline;

    fn prepare(
        &self,
        pipe: &mut Pipeline,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        bounds: &Rectangle,
        viewport: &Viewport,
    ) {
        let current_seq = self.frames.seq();
        if current_seq != pipe.uploaded_seq {
            let uploaded = self.frames.with_latest(|frame| {
                pipe.upload(device, queue, frame);
                frame.seq
            });
            if let Some(seq) = uploaded {
                pipe.uploaded_seq = seq;
            }
        }
        pipe.place(queue, *bounds, viewport);
    }

    fn render(
        &self,
        pipe: &Pipeline,
        encoder: &mut wgpu::CommandEncoder,
        target: &wgpu::TextureView,
        clip: &Rectangle<u32>,
    ) {
        let Some(textures) = &pipe.textures else {
            return;
        };
        if clip.width == 0 || clip.height == 0 {
            return;
        }
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("signal video"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: target,
                resolve_target: None,
                ops: wgpu::Operations { load: wgpu::LoadOp::Load, store: wgpu::StoreOp::Store },
                depth_slice: None,
            })],
            depth_stencil_attachment: None,
            timestamp_writes: None,
            occlusion_query_set: None,
        });
        pass.set_scissor_rect(clip.x, clip.y, clip.width, clip.height);
        pass.set_pipeline(&pipe.render);
        pass.set_bind_group(0, &textures.bind, &[]);
        pass.draw(0..6, 0..1);
    }
}

#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct Uniforms {
    rect: [f32; 4],
    matrix: u32,
    full_range: u32,
    rotation: u32,
    srgb_target: u32,
}

struct Textures {
    luma_size: (u32, u32),
    chroma_size: (u32, u32),
    y: wgpu::Texture,
    u: wgpu::Texture,
    v: wgpu::Texture,
    bind: wgpu::BindGroup,
}

pub struct Pipeline {
    render: wgpu::RenderPipeline,
    layout: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
    uniforms: wgpu::Buffer,
    srgb_target: bool,
    textures: Option<Textures>,
    uploaded_seq: u64,
    display_size: (u32, u32),
    matrix: ColorMatrix,
    full_range: bool,
    rotation: u32,
}

impl std::fmt::Debug for Pipeline {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("VideoPipeline")
    }
}

impl shader::Pipeline for Pipeline {
    fn new(device: &wgpu::Device, _queue: &wgpu::Queue, format: wgpu::TextureFormat) -> Self {
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("signal video"),
            source: wgpu::ShaderSource::Wgsl(include_str!("video.wgsl").into()),
        });
        let tex_entry = |binding| wgpu::BindGroupLayoutEntry {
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
            label: Some("signal video"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
                tex_entry(1),
                tex_entry(2),
                tex_entry(3),
                wgpu::BindGroupLayoutEntry {
                    binding: 4,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("signal video"),
            bind_group_layouts: &[&layout],
            push_constant_ranges: &[],
        });
        let render = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("signal video"),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: &module,
                entry_point: Some("vs"),
                buffers: &[],
                compilation_options: Default::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &module,
                entry_point: Some("fs"),
                targets: &[Some(format.into())],
                compilation_options: Default::default(),
            }),
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview: None,
            cache: None,
        });
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("signal video"),
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        let uniforms = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("signal video uniforms"),
            size: size_of::<Uniforms>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        Self {
            render,
            layout,
            sampler,
            uniforms,
            srgb_target: format.is_srgb(),
            textures: None,
            uploaded_seq: 0,
            display_size: (0, 0),
            matrix: ColorMatrix::Bt709,
            full_range: false,
            rotation: 0,
        }
    }
}

impl Pipeline {
    fn upload(&mut self, device: &wgpu::Device, queue: &wgpu::Queue, frame: &VideoFrame) {
        let luma = (frame.width, frame.height);
        let chroma = (frame.chroma_width, frame.chroma_height);
        if luma.0 == 0 || luma.1 == 0 || chroma.0 == 0 || chroma.1 == 0 {
            return;
        }
        let luma_bytes = (luma.0 as usize) * (luma.1 as usize);
        let chroma_bytes = (chroma.0 as usize) * (chroma.1 as usize);
        if frame.y.len() < luma_bytes || frame.u.len() < chroma_bytes || frame.v.len() < chroma_bytes {
            return;
        }
        if self.textures.as_ref().is_none_or(|t| t.luma_size != luma || t.chroma_size != chroma) {
            self.textures = Some(self.make_textures(device, luma, chroma));
        }
        let Some(textures) = &self.textures else {
            return;
        };
        write_r8(queue, &textures.y, &frame.y[..luma_bytes], luma);
        write_r8(queue, &textures.u, &frame.u[..chroma_bytes], chroma);
        write_r8(queue, &textures.v, &frame.v[..chroma_bytes], chroma);
        self.display_size = frame.display_size();
        self.matrix = frame.color_matrix;
        self.full_range = frame.full_range;
        self.rotation = frame.rotation;
    }

    fn make_textures(&self, device: &wgpu::Device, luma: (u32, u32), chroma: (u32, u32)) -> Textures {
        let make_plane = |label, size: (u32, u32)| {
            device.create_texture(&wgpu::TextureDescriptor {
                label: Some(label),
                size: wgpu::Extent3d {
                    width: size.0.max(1),
                    height: size.1.max(1),
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::R8Unorm,
                usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                view_formats: &[],
            })
        };
        let y = make_plane("signal video y", luma);
        let u = make_plane("signal video u", chroma);
        let v = make_plane("signal video v", chroma);
        let y_view = y.create_view(&Default::default());
        let u_view = u.create_view(&Default::default());
        let v_view = v.create_view(&Default::default());
        let bind = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("signal video"),
            layout: &self.layout,
            entries: &[
                wgpu::BindGroupEntry { binding: 0, resource: self.uniforms.as_entire_binding() },
                wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::TextureView(&y_view) },
                wgpu::BindGroupEntry { binding: 2, resource: wgpu::BindingResource::TextureView(&u_view) },
                wgpu::BindGroupEntry { binding: 3, resource: wgpu::BindingResource::TextureView(&v_view) },
                wgpu::BindGroupEntry { binding: 4, resource: wgpu::BindingResource::Sampler(&self.sampler) },
            ],
        });
        Textures { luma_size: luma, chroma_size: chroma, y, u, v, bind }
    }

    fn place(&self, queue: &wgpu::Queue, bounds: Rectangle, viewport: &Viewport) {
        if self.textures.is_none() {
            return;
        }
        let target = viewport.physical_size();
        if target.width == 0 || target.height == 0 {
            return;
        }
        let scale = viewport.scale_factor() as f32;
        let fitted = fit(self.display_size, bounds.size());
        let px = Rectangle {
            x: (bounds.x + fitted.x) * scale,
            y: (bounds.y + fitted.y) * scale,
            width: fitted.width * scale,
            height: fitted.height * scale,
        };
        let to_x = |x: f32| x / target.width as f32 * 2.0 - 1.0;
        let to_y = |y: f32| 1.0 - y / target.height as f32 * 2.0;
        let uniforms = Uniforms {
            rect: [to_x(px.x), to_y(px.y), to_x(px.x + px.width), to_y(px.y + px.height)],
            matrix: self.matrix as u32,
            full_range: u32::from(self.full_range),
            rotation: self.rotation,
            srgb_target: u32::from(self.srgb_target),
        };
        queue.write_buffer(&self.uniforms, 0, bytemuck::bytes_of(&uniforms));
    }
}

fn write_r8(queue: &wgpu::Queue, texture: &wgpu::Texture, data: &[u8], size: (u32, u32)) {
    queue.write_texture(
        texture.as_image_copy(),
        data,
        wgpu::TexelCopyBufferLayout {
            offset: 0,
            bytes_per_row: Some(size.0),
            rows_per_image: Some(size.1),
        },
        wgpu::Extent3d { width: size.0, height: size.1, depth_or_array_layers: 1 },
    );
}

/// Largest centered rectangle preserving `frame` aspect ratio inside `bounds`.
pub fn fit(frame: (u32, u32), bounds: Size) -> Rectangle {
    if frame.0 == 0 || frame.1 == 0 || bounds.width <= 0.0 || bounds.height <= 0.0 {
        return Rectangle::with_size(bounds);
    }
    let scale = (bounds.width / frame.0 as f32).min(bounds.height / frame.1 as f32);
    let w = frame.0 as f32 * scale;
    let h = frame.1 as f32 * scale;
    Rectangle { x: (bounds.width - w) / 2.0, y: (bounds.height - h) / 2.0, width: w, height: h }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn video_shader_validates() {
        use wgpu::naga;
        let module = naga::front::wgsl::parse_str(include_str!("video.wgsl")).expect("WGSL parses");
        naga::valid::Validator::new(naga::valid::ValidationFlags::all(), naga::valid::Capabilities::empty())
            .validate(&module)
            .expect("WGSL validates");
    }

    #[test]
    fn fit_letterboxes_and_pillarboxes() {
        let wide = fit((1920, 1080), Size::new(1920.0, 2000.0));
        assert_eq!((wide.x, wide.y, wide.width, wide.height), (0.0, 460.0, 1920.0, 1080.0));

        let tall = fit((1080, 1920), Size::new(1920.0, 1920.0));
        assert_eq!((tall.x, tall.y, tall.width, tall.height), (420.0, 0.0, 1080.0, 1920.0));
    }
}
