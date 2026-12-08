//! Convert a decoded video plane into the destination mip/layer on the GPU.
use super::*;
use wgpu::util::DeviceExt;

pub(crate) static VIDEO_COPY: precompiled::Precompiled = precompiled::Precompiled {
    label: "Video copy",
    wgsl: include_str!("../shaders/video-copy.wgsl"),
    dxil: include_bytes!("../shaders/video-copy.dxil"),
    entries: &["vs", "fs"],
};

pub(crate) fn pipeline(
    device: &wgpu::Device,
    format: wgpu::TextureFormat,
    cache: Option<&wgpu::PipelineCache>,
) -> wgpu::RenderPipeline {
    let group = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some("Video copy"),
        entries: &[
            wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Texture {
                    sample_type: wgpu::TextureSampleType::Float { filterable: false },
                    view_dimension: wgpu::TextureViewDimension::D2,
                    multisampled: false,
                },
                count: None,
            },
            wgpu::BindGroupLayoutEntry {
                binding: 1,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: false,
                    min_binding_size: None,
                },
                count: None,
            },
        ],
    });
    let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label: Some("Video copy"),
        bind_group_layouts: &[Some(&group)],
        immediate_size: 0,
    });
    precompiled::build(device, &VIDEO_COPY, |modules| {
        let (vertex, vs) = modules.stage("vs");
        let (fragment, fs) = modules.stage("fs");
        device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("Video copy"),
            layout: Some(&layout),
            vertex: wgpu::VertexState {
                module: vertex,
                entry_point: Some(vs),
                compilation_options: Default::default(),
                buffers: &[],
            },
            fragment: Some(wgpu::FragmentState {
                module: fragment,
                entry_point: Some(fs),
                compilation_options: Default::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format,
                    blend: None,
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            primitive: Default::default(),
            depth_stencil: None,
            multisample: Default::default(),
            multiview_mask: None,
            cache,
        })
    })
}

pub(super) fn copy(
    client: &Client,
    source: &wgpu::Texture,
    dest: &CopyTexture,
    origin: (u32, u32),
    size: wgpu::Extent3d,
    flip: bool,
    premultiply: bool,
) {
    let device = &client.context.device;
    let format = dest.texture.raw.format();
    let pipeline = client
        .video_blits
        .lock()
        .unwrap()
        .entry(format)
        .or_insert_with(|| {
            pipeline(
                device,
                format,
                client.context.pipeline_cache().map(|c| &c.cache),
            )
        })
        .clone();
    let params: Vec<_> = [
        origin.0,
        origin.1,
        dest.origin.x,
        dest.origin.y,
        size.height,
        u32::from(flip),
        u32::from(premultiply),
        u32::from(format.has_srgb_suffix()),
    ]
    .into_iter()
    .flat_map(u32::to_ne_bytes)
    .collect();
    let uniform = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
        label: Some("Video copy rectangle"),
        contents: &params,
        usage: wgpu::BufferUsages::UNIFORM,
    });
    let source_view = source.create_view(&Default::default());
    let group = device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: None,
        layout: &pipeline.get_bind_group_layout(0),
        entries: &[
            wgpu::BindGroupEntry {
                binding: 0,
                resource: wgpu::BindingResource::TextureView(&source_view),
            },
            wgpu::BindGroupEntry {
                binding: 1,
                resource: uniform.as_entire_binding(),
            },
        ],
    });
    let view = dest.texture.raw.create_view(&wgpu::TextureViewDescriptor {
        dimension: Some(wgpu::TextureViewDimension::D2),
        base_mip_level: dest.mip,
        mip_level_count: Some(1),
        base_array_layer: dest.origin.z,
        array_layer_count: Some(1),
        ..Default::default()
    });
    let mut encoder = device.create_command_encoder(&Default::default());
    {
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("Video copy"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: &view,
                depth_slice: None,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Load,
                    store: wgpu::StoreOp::Store,
                },
            })],
            ..Default::default()
        });
        pass.set_pipeline(&pipeline);
        pass.set_bind_group(0, &group, &[]);
        pass.set_scissor_rect(dest.origin.x, dest.origin.y, size.width, size.height);
        pass.draw(0..3, 0..1);
    }
    client.context.queue.submit([encoder.finish()]);
}
