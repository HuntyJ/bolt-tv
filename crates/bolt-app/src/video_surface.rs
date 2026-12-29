//! Converts decoded pictures to a texture the interface can show.

use std::sync::Arc;

use bolt_media::player::Picture;
use bolt_media::video::{Curve, Frame, Matrix, Samples};
use slint::wgpu_30::wgpu;

/// Values in the shader's `Params`.
const PARAMS: usize = 8;

pub struct VideoSurface {
    device: wgpu::Device,
    queue: wgpu::Queue,
    pipeline: wgpu::RenderPipeline,
    sampler: wgpu::Sampler,
    target: Option<Target>,
}

/// Textures for one picture size and sample depth.
struct Target {
    size: (u32, u32),
    wide: bool,
    planes: [wgpu::Texture; 3],
    params: wgpu::Buffer,
    bindings: wgpu::BindGroup,
    output: wgpu::TextureView,
    /// The frame already in `planes`.
    uploaded: Option<Arc<Frame>>,
}

impl VideoSurface {
    pub fn new(device: &wgpu::Device, queue: &wgpu::Queue) -> Self {
        let shader = device.create_shader_module(wgpu::include_wgsl!("yuv.wgsl"));
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("video"),
            layout: None,
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vertex"),
                compilation_options: Default::default(),
                buffers: &[],
            },
            primitive: Default::default(),
            depth_stencil: None,
            multisample: Default::default(),
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fragment"),
                compilation_options: Default::default(),
                targets: &[Some(wgpu::TextureFormat::Rgba8Unorm.into())],
            }),
            multiview_mask: None,
            cache: None,
        });
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        Self {
            device: device.clone(),
            queue: queue.clone(),
            pipeline,
            sampler,
            target: None,
        }
    }

    /// Draws a picture. Returns an image when the interface needs a new one;
    /// otherwise the previous image has been updated in place.
    pub fn draw(&mut self, picture: &Picture) -> Option<slint::Image> {
        let frame = &picture.frame;
        let size = (frame.width, frame.height);
        let wide = frame.bit_depth > 8;
        if !is_drawable(frame, self.device.limits().max_texture_dimension_2d) {
            return None;
        }
        let mut image = None;
        if self
            .target
            .as_ref()
            .is_none_or(|t| t.size != size || t.wide != wide)
        {
            let (target, output) = self.create_target(size, wide);
            self.target = Some(target);
            image = slint::Image::try_from(output).ok();
        }
        let target = self.target.as_mut()?;

        let uploaded = target.uploaded.as_ref();
        if !uploaded.is_some_and(|u| Arc::ptr_eq(u, frame)) {
            for (texture, plane) in target.planes.iter().zip(&frame.planes) {
                self.queue.write_texture(
                    texture.as_image_copy(),
                    plane.as_bytes(),
                    wgpu::TexelCopyBufferLayout {
                        offset: 0,
                        bytes_per_row: Some(texture.width() * (1 + u32::from(wide))),
                        rows_per_image: None,
                    },
                    texture.size(),
                );
            }
            target.uploaded = Some(frame.clone());
        }
        let field: i32 = match (frame.interlaced, picture.second_field) {
            (false, _) => -1,
            (true, second) => (second != frame.lower_first).into(),
        };
        let scale = if wide {
            (255 << (frame.bit_depth - 8)) as f32
        } else {
            0.0
        };
        let matrix = match frame.colour.matrix {
            Matrix::Bt601 => 0u32,
            Matrix::Bt709 => 1,
            Matrix::Bt2020 => 2,
        };
        let curve = match frame.colour.curve {
            Curve::Standard => 0u32,
            Curve::Pq => 1,
            Curve::Hlg => 2,
        };
        let params: [[u8; 4]; PARAMS] = [
            field.to_ne_bytes(),
            scale.to_ne_bytes(),
            u32::from(frame.height < 720).to_ne_bytes(),
            matrix.to_ne_bytes(),
            curve.to_ne_bytes(),
            [0; 4],
            [0; 4],
            [0; 4],
        ];
        self.queue
            .write_buffer(&target.params, 0, params.as_flattened());

        let mut encoder = self.device.create_command_encoder(&Default::default());
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("video"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &target.output,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations::default(),
                })],
                ..Default::default()
            });
            pass.set_pipeline(&self.pipeline);
            pass.set_bind_group(0, &target.bindings, &[]);
            pass.draw(0..3, 0..1);
        }
        self.queue.submit([encoder.finish()]);
        image
    }

    fn create_target(&self, (width, height): (u32, u32), wide: bool) -> (Target, wgpu::Texture) {
        let texture = |width, height, format, usage| {
            self.device.create_texture(&wgpu::TextureDescriptor {
                label: Some("video"),
                size: wgpu::Extent3d {
                    width,
                    height,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format,
                usage: usage | wgpu::TextureUsages::TEXTURE_BINDING,
                view_formats: &[],
            })
        };
        let format = if wide {
            wgpu::TextureFormat::Rg8Unorm
        } else {
            wgpu::TextureFormat::R8Unorm
        };
        let plane = |w, h| texture(w, h, format, wgpu::TextureUsages::COPY_DST);
        let (cw, ch) = (width.div_ceil(2), height.div_ceil(2));
        let planes = [plane(width, height), plane(cw, ch), plane(cw, ch)];
        let output = texture(
            width,
            height,
            wgpu::TextureFormat::Rgba8Unorm,
            wgpu::TextureUsages::RENDER_ATTACHMENT,
        );
        let params = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("video"),
            size: PARAMS as u64 * 4,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let views = planes
            .each_ref()
            .map(|p| p.create_view(&Default::default()));
        let bindings = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("video"),
            layout: &self.pipeline.get_bind_group_layout(0),
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: params.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(&views[0]),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::TextureView(&views[1]),
                },
                wgpu::BindGroupEntry {
                    binding: 3,
                    resource: wgpu::BindingResource::TextureView(&views[2]),
                },
                wgpu::BindGroupEntry {
                    binding: 4,
                    resource: wgpu::BindingResource::Sampler(&self.sampler),
                },
            ],
        });
        let target = Target {
            size: (width, height),
            wide,
            planes,
            params,
            bindings,
            output: output.create_view(&Default::default()),
            uploaded: None,
        };
        (target, output)
    }
}

/// Guards against sizes the graphics API would reject by aborting.
fn is_drawable(frame: &Frame, limit: u32) -> bool {
    let (w, h) = (frame.width, frame.height);
    if w == 0 || h == 0 || w > limit || h > limit {
        return false;
    }
    let bytes = if frame.bit_depth > 8 { 2 } else { 1 };
    let chroma = w.div_ceil(2) as usize * h.div_ceil(2) as usize * bytes;
    let luma = w as usize * h as usize * bytes;
    let holds = |plane: &Samples, size| plane.as_bytes().len() == size;
    holds(&frame.planes[0], luma) && frame.planes[1..].iter().all(|p| holds(p, chroma))
}

#[cfg(test)]
mod tests {
    use super::*;
    use bolt_media::video::Colour;

    #[test]
    fn refuses_frames_whose_planes_do_not_match() {
        let mut frame = Frame {
            width: 4,
            height: 4,
            planes: [vec![0; 16], vec![0; 4], vec![0; 4]].map(Samples::Bytes),
            bit_depth: 8,
            colour: Colour::usual(4),
            interlaced: false,
            lower_first: false,
            aspect: None,
            pts: None,
            kept: None,
        };
        assert!(is_drawable(&frame, 8192));
        assert!(!is_drawable(&frame, 2));
        frame.bit_depth = 10;
        assert!(!is_drawable(&frame, 8192));
        frame.width = 0;
        assert!(!is_drawable(&frame, 8192));
    }
}
