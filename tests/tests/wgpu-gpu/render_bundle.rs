//! Render bundles executed often enough to be recorded natively must draw what the same commands
//! draw directly in the pass.

use wgpu::util::DeviceExt;
use wgpu_test::{
    apply, fail, gpu_test, FailureCase, GpuTestConfiguration, GpuTestInitializer, TestParameters,
    TestingContext,
};

pub fn all_tests(vec: &mut Vec<GpuTestInitializer>) {
    vec.extend([
        RENDER_BUNDLE_DYNAMIC_STATE,
        RENDER_BUNDLE_MULTISAMPLE_RESOLVE,
        RENDER_BUNDLE_IN_OCCLUSION_QUERY,
        RENDER_BUNDLE_DESTROYED_RESOURCE,
        RENDER_BUNDLE_DROPPED_IN_FLIGHT,
        RENDER_BUNDLE_4_THREADS,
    ]);
}

const SIZE: u32 = 64;
const GRID: u32 = 8;
/// Enough draws that the bundle is long enough to be recorded natively.
const CELLS: u32 = GRID * GRID;
/// More than any backend waits for before it records a bundle natively.
const ROUNDS: usize = 6;
const COLOR: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8Unorm;
const DEPTH: wgpu::TextureFormat = wgpu::TextureFormat::Depth24PlusStencil8;

const SHADER: &str = "
    @group(0) @binding(0) var<uniform> color: vec4f;

    @vertex
    fn vs_main(@location(0) position: vec2f) -> @builtin(position) vec4f {
        return vec4f(position, 0.5, 1.0);
    }

    @fragment
    fn fs_main() -> @location(0) vec4f {
        return color;
    }
";

#[derive(Clone, Copy)]
struct State {
    /// x, y, width, height
    viewport: [f32; 4],
    scissor: [u32; 4],
    stencil_reference: u32,
    blend_constant: f64,
}

const FULL: State = State {
    viewport: [0.0, 0.0, SIZE as f32, SIZE as f32],
    scissor: [0, 0, SIZE, SIZE],
    stencil_reference: 0,
    blend_constant: 1.0,
};

/// A grid of cells, each with its own colour, drawn where the stencil equals the reference and
/// scaled by the blend constant.
struct Scene {
    pipeline: wgpu::RenderPipeline,
    vertices: wgpu::Buffer,
    indices: wgpu::Buffer,
    colors: wgpu::BindGroup,
    color_stride: u32,
    samples: u32,
}

macro_rules! draw_grid {
    ($scene:expr, $encoder:expr) => {{
        $encoder.set_pipeline(&$scene.pipeline);
        $encoder.set_vertex_buffer(0, $scene.vertices.slice(..));
        $encoder.set_index_buffer($scene.indices.slice(..), wgpu::IndexFormat::Uint16);
        for cell in 0..CELLS {
            $encoder.set_bind_group(0, &$scene.colors, &[cell * $scene.color_stride]);
            $encoder.draw_indexed(0..6, (cell * 4) as i32, 0..1);
        }
    }};
}

impl Scene {
    fn new(ctx: &TestingContext, samples: u32) -> Self {
        let device = &ctx.device;
        let mut vertices = Vec::<f32>::new();
        for cell in 0..CELLS {
            let (x, y) = (
                (cell % GRID) as f32 / 4.0 - 1.0,
                (cell / GRID) as f32 / 4.0 - 1.0,
            );
            let (right, top) = (x + 0.22, y + 0.2);
            vertices.extend([x, y, right, y, right, top, x, top]);
        }
        let color_stride = device.limits().min_uniform_buffer_offset_alignment.max(16);
        let mut colors = vec![0u8; (color_stride * CELLS) as usize];
        for cell in 0..CELLS {
            let color = [
                cell as f32 / CELLS as f32,
                1.0 - cell as f32 / CELLS as f32,
                0.5,
                1.0,
            ];
            let at = (cell * color_stride) as usize;
            colors[at..at + 16].copy_from_slice(bytemuck::cast_slice(&color));
        }
        let color_buffer = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: None,
            contents: &colors,
            usage: wgpu::BufferUsages::UNIFORM,
        });
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: None,
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: true,
                    min_binding_size: None,
                },
                count: None,
            }],
        });
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: None,
            source: wgpu::ShaderSource::Wgsl(SHADER.into()),
        });
        let stencil = wgpu::StencilFaceState {
            compare: wgpu::CompareFunction::Equal,
            ..Default::default()
        };
        let blend = wgpu::BlendComponent {
            src_factor: wgpu::BlendFactor::Constant,
            dst_factor: wgpu::BlendFactor::Zero,
            operation: wgpu::BlendOperation::Add,
        };
        Self {
            pipeline: device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: None,
                layout: Some(
                    &device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                        label: None,
                        bind_group_layouts: &[Some(&layout)],
                        immediate_size: 0,
                    }),
                ),
                vertex: wgpu::VertexState {
                    module: &shader,
                    entry_point: Some("vs_main"),
                    compilation_options: Default::default(),
                    buffers: &[Some(wgpu::VertexBufferLayout {
                        array_stride: 8,
                        step_mode: wgpu::VertexStepMode::Vertex,
                        attributes: &wgpu::vertex_attr_array![0 => Float32x2],
                    })],
                },
                primitive: Default::default(),
                depth_stencil: Some(wgpu::DepthStencilState {
                    format: DEPTH,
                    depth_write_enabled: Some(true),
                    depth_compare: Some(wgpu::CompareFunction::Always),
                    stencil: wgpu::StencilState {
                        front: stencil,
                        back: stencil,
                        read_mask: 0xff,
                        write_mask: 0,
                    },
                    bias: Default::default(),
                }),
                multisample: wgpu::MultisampleState {
                    count: samples,
                    ..Default::default()
                },
                fragment: Some(wgpu::FragmentState {
                    module: &shader,
                    entry_point: Some("fs_main"),
                    compilation_options: Default::default(),
                    targets: &[Some(wgpu::ColorTargetState {
                        format: COLOR,
                        blend: Some(wgpu::BlendState {
                            color: blend,
                            alpha: blend,
                        }),
                        write_mask: wgpu::ColorWrites::ALL,
                    })],
                }),
                multiview_mask: None,
                cache: None,
            }),
            vertices: device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: Some("vertices"),
                contents: bytemuck::cast_slice(&vertices),
                usage: wgpu::BufferUsages::VERTEX,
            }),
            indices: device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: None,
                contents: bytemuck::cast_slice(&[0u16, 1, 2, 0, 2, 3]),
                usage: wgpu::BufferUsages::INDEX,
            }),
            colors: device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: None,
                layout: &layout,
                entries: &[wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                        buffer: &color_buffer,
                        offset: 0,
                        size: wgpu::BufferSize::new(16),
                    }),
                }],
            }),
            color_stride,
            samples,
        }
    }

    fn bundle(&self, ctx: &TestingContext) -> wgpu::RenderBundle {
        let mut encoder =
            ctx.device
                .create_render_bundle_encoder(&wgpu::RenderBundleEncoderDescriptor {
                    label: None,
                    color_formats: &[Some(COLOR)],
                    depth_stencil: Some(wgpu::RenderBundleDepthStencil {
                        format: DEPTH,
                        depth_read_only: false,
                        stencil_read_only: false,
                    }),
                    sample_count: self.samples,
                    multiview: None,
                });
        draw_grid!(self, encoder);
        encoder.finish(&Default::default())
    }
}

struct Targets {
    color: wgpu::Texture,
    resolved: Option<wgpu::Texture>,
    depth: wgpu::Texture,
}

impl Targets {
    fn new(ctx: &TestingContext, samples: u32, resolve: bool) -> Self {
        let texture = |format, sample_count| {
            ctx.device.create_texture(&wgpu::TextureDescriptor {
                label: None,
                size: wgpu::Extent3d {
                    width: SIZE,
                    height: SIZE,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count,
                dimension: wgpu::TextureDimension::D2,
                format,
                usage: if sample_count == 1 {
                    wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC
                } else {
                    wgpu::TextureUsages::RENDER_ATTACHMENT
                },
                texture_binding_view_dimension: None,
                view_formats: &[],
            })
        };
        Self {
            color: texture(COLOR, samples),
            resolved: resolve.then(|| texture(COLOR, 1)),
            depth: texture(DEPTH, samples),
        }
    }

    fn pass(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        queries: Option<&wgpu::QuerySet>,
        clear: bool,
        f: impl FnOnce(&mut wgpu::RenderPass<'_>),
    ) {
        let view = self.color.create_view(&Default::default());
        let resolved = self
            .resolved
            .as_ref()
            .map(|t| t.create_view(&Default::default()));
        let depth = self.depth.create_view(&Default::default());
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: None,
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: &view,
                depth_slice: None,
                resolve_target: resolved.as_ref(),
                ops: wgpu::Operations {
                    load: if clear {
                        wgpu::LoadOp::Clear(wgpu::Color::BLUE)
                    } else {
                        wgpu::LoadOp::Load
                    },
                    store: wgpu::StoreOp::Store,
                },
            })],
            depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                view: &depth,
                depth_ops: Some(wgpu::Operations {
                    load: wgpu::LoadOp::Clear(1.0),
                    store: wgpu::StoreOp::Store,
                }),
                stencil_ops: Some(wgpu::Operations {
                    load: wgpu::LoadOp::Clear(0),
                    store: wgpu::StoreOp::Store,
                }),
            }),
            timestamp_writes: None,
            occlusion_query_set: queries,
            multiview_mask: None,
        });
        f(&mut pass);
    }

    async fn read(&self, ctx: &TestingContext, mut encoder: wgpu::CommandEncoder) -> Vec<u8> {
        let texture = self.resolved.as_ref().unwrap_or(&self.color);
        let buffer = ctx.device.create_buffer(&wgpu::BufferDescriptor {
            label: None,
            size: (SIZE * SIZE * 4) as u64,
            usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        encoder.copy_texture_to_buffer(
            texture.as_image_copy(),
            wgpu::TexelCopyBufferInfo {
                buffer: &buffer,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(SIZE * 4),
                    rows_per_image: None,
                },
            },
            texture.size(),
        );
        ctx.queue.submit([encoder.finish()]);
        buffer.slice(..).map_async(wgpu::MapMode::Read, |_| ());
        ctx.async_poll(wgpu::PollType::wait_indefinitely())
            .await
            .unwrap();
        let bytes = buffer.slice(..).get_mapped_range().unwrap().to_vec();
        bytes
    }
}

/// A stencil reference only reaches the backend while a pipeline that uses it is set.
fn set_state(pass: &mut wgpu::RenderPass<'_>, scene: &Scene, state: &State) {
    pass.set_pipeline(&scene.pipeline);
    let [x, y, w, h] = state.viewport;
    pass.set_viewport(x, y, w, h, 0.0, 1.0);
    let [x, y, w, h] = state.scissor;
    pass.set_scissor_rect(x, y, w, h);
    pass.set_stencil_reference(state.stencil_reference);
    let c = state.blend_constant;
    pass.set_blend_constant(wgpu::Color {
        r: c,
        g: c,
        b: c,
        a: c,
    });
}

fn encoder(ctx: &TestingContext) -> wgpu::CommandEncoder {
    ctx.device.create_command_encoder(&Default::default())
}

/// Fail if the device can run bundles natively but holds none.
fn assert_recorded(ctx: &TestingContext) {
    #[cfg(any(target_os = "linux", target_os = "windows"))]
    if let Some(device) = unsafe { ctx.device.as_hal::<wgpu::hal::api::Vulkan>() } {
        let supported = device
            .enabled_device_extensions()
            .iter()
            .any(|e| e.to_bytes() == b"VK_EXT_nested_command_buffer");
        assert_eq!(device.native_bundles_alive() > 0, supported);
    }
}

#[apply(gpu_test!)]
static RENDER_BUNDLE_DYNAMIC_STATE: GpuTestConfiguration = GpuTestConfiguration::new()
    .parameters(TestParameters::default().expect_fail(FailureCase::webgl2()))
    .run_async(dynamic_state);

async fn dynamic_state(ctx: TestingContext) {
    let scene = Scene::new(&ctx, 1);
    let bundle = scene.bundle(&ctx);
    let targets = Targets::new(&ctx, 1, false);
    let half = SIZE as f32 / 2.0;
    // More states than a bundle keeps recordings for.
    let states = [
        FULL,
        State {
            viewport: [half, 0.0, half, half],
            ..FULL
        },
        State {
            viewport: [0.0, half, half, half],
            scissor: [4, 36, 20, 20],
            ..FULL
        },
        State {
            scissor: [10, 12, 30, 9],
            ..FULL
        },
        State {
            stencil_reference: 1,
            ..FULL
        },
        State {
            blend_constant: 0.5,
            ..FULL
        },
        State {
            blend_constant: 0.25,
            scissor: [0, 0, 40, 64],
            ..FULL
        },
    ];
    let right = State {
        viewport: [half, half, half, half],
        ..FULL
    };
    for state in &states {
        // The grid drawn directly, after a bundle, must still see the state set before the bundle.
        let render = |use_bundle: bool| {
            let mut encoder = encoder(&ctx);
            targets.pass(&mut encoder, None, true, |pass| {
                set_state(pass, &scene, state);
                if use_bundle {
                    pass.execute_bundles([&bundle, &bundle]);
                } else {
                    draw_grid!(scene, pass);
                }
                draw_grid!(scene, pass);
                set_state(pass, &scene, &right);
                if use_bundle {
                    pass.execute_bundles([&bundle]);
                } else {
                    draw_grid!(scene, pass);
                }
            });
            encoder
        };
        let expected = targets.read(&ctx, render(false)).await;
        for round in 0..ROUNDS {
            let actual = targets.read(&ctx, render(true)).await;
            assert!(actual == expected, "round {round} differs");
        }
    }
    assert_recorded(&ctx);
}

#[apply(gpu_test!)]
static RENDER_BUNDLE_MULTISAMPLE_RESOLVE: GpuTestConfiguration = GpuTestConfiguration::new()
    .parameters(TestParameters::default().expect_fail(FailureCase::webgl2()))
    .run_async(multisample_resolve);

/// One bundle in passes that differ in resolve target and load operation.
async fn multisample_resolve(ctx: TestingContext) {
    let scene = Scene::new(&ctx, 4);
    let bundle = scene.bundle(&ctx);
    let targets = Targets::new(&ctx, 4, true);
    let unresolved = Targets {
        color: targets.color.clone(),
        resolved: None,
        depth: targets.depth.clone(),
    };
    let render = |use_bundle: bool| {
        let mut encoder = encoder(&ctx);
        for (targets, clear) in [(&unresolved, true), (&targets, false)] {
            targets.pass(&mut encoder, None, clear, |pass| {
                set_state(pass, &scene, &FULL);
                if use_bundle {
                    pass.execute_bundles([&bundle]);
                } else {
                    draw_grid!(scene, pass);
                }
            });
        }
        encoder
    };
    let expected = targets.read(&ctx, render(false)).await;
    for round in 0..ROUNDS {
        let actual = targets.read(&ctx, render(true)).await;
        assert!(actual == expected, "round {round} differs");
    }
    assert_recorded(&ctx);
}

#[apply(gpu_test!)]
static RENDER_BUNDLE_IN_OCCLUSION_QUERY: GpuTestConfiguration = GpuTestConfiguration::new()
    .parameters(TestParameters::default().expect_fail(FailureCase::webgl2()))
    .run_async(in_occlusion_query);

async fn in_occlusion_query(ctx: TestingContext) {
    let scene = Scene::new(&ctx, 1);
    let bundle = scene.bundle(&ctx);
    let targets = Targets::new(&ctx, 1, false);
    let queries = ctx.device.create_query_set(&wgpu::QuerySetDescriptor {
        label: None,
        ty: wgpu::QueryType::Occlusion,
        count: 2,
    });
    let buffer = |usage| {
        ctx.device.create_buffer(&wgpu::BufferDescriptor {
            label: None,
            size: 16,
            usage,
            mapped_at_creation: false,
        })
    };
    for _ in 0..ROUNDS {
        let resolved = buffer(wgpu::BufferUsages::QUERY_RESOLVE | wgpu::BufferUsages::COPY_SRC);
        let mapped = buffer(wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST);
        let mut encoder = encoder(&ctx);
        targets.pass(&mut encoder, Some(&queries), true, |pass| {
            set_state(pass, &scene, &FULL);
            pass.execute_bundles([&bundle]);
            pass.begin_occlusion_query(0);
            pass.execute_bundles([&bundle]);
            pass.end_occlusion_query();
            let hidden = State {
                stencil_reference: 1,
                ..FULL
            };
            set_state(pass, &scene, &hidden);
            pass.begin_occlusion_query(1);
            pass.execute_bundles([&bundle]);
            pass.end_occlusion_query();
            pass.execute_bundles([&bundle]);
        });
        encoder.resolve_query_set(&queries, 0..2, &resolved, 0);
        encoder.copy_buffer_to_buffer(&resolved, 0, &mapped, 0, 16);
        ctx.queue.submit([encoder.finish()]);
        mapped.slice(..).map_async(wgpu::MapMode::Read, |_| ());
        ctx.async_poll(wgpu::PollType::wait_indefinitely())
            .await
            .unwrap();
        let view = mapped.slice(..).get_mapped_range().unwrap();
        let samples: &[u64; 2] = bytemuck::from_bytes(&view);
        assert_ne!(samples[0], 0);
        assert_eq!(samples[1], 0);
    }
    assert_recorded(&ctx);
}

#[apply(gpu_test!)]
static RENDER_BUNDLE_DESTROYED_RESOURCE: GpuTestConfiguration = GpuTestConfiguration::new()
    .parameters(TestParameters::default().expect_fail(FailureCase::webgl2()))
    .run_async(destroyed_resource);

/// Destroying a resource after the bundle was recorded gives the usual error.
async fn destroyed_resource(ctx: TestingContext) {
    let scene = Scene::new(&ctx, 1);
    let bundle = scene.bundle(&ctx);
    let targets = Targets::new(&ctx, 1, false);
    let render = || {
        let mut encoder = encoder(&ctx);
        targets.pass(&mut encoder, None, true, |pass| {
            set_state(pass, &scene, &FULL);
            pass.execute_bundles([&bundle]);
        });
        encoder.finish()
    };
    for _ in 0..ROUNDS {
        ctx.queue.submit([render()]);
    }
    assert_recorded(&ctx);
    scene.vertices.destroy();
    for _ in 0..2 {
        fail(
            &ctx.device,
            || ctx.queue.submit([render()]),
            Some("Buffer with 'vertices' label has been destroyed"),
        );
    }
}

#[apply(gpu_test!)]
static RENDER_BUNDLE_DROPPED_IN_FLIGHT: GpuTestConfiguration = GpuTestConfiguration::new()
    .parameters(TestParameters::default().expect_fail(FailureCase::webgl2()))
    .run_async(dropped_in_flight);

/// The bundle and everything it uses are dropped before its last command buffer is submitted.
async fn dropped_in_flight(ctx: TestingContext) {
    let targets = Targets::new(&ctx, 1, false);
    let mut images = Vec::new();
    for _ in 0..4 {
        let scene = Scene::new(&ctx, 1);
        let bundle = scene.bundle(&ctx);
        let mut last = None;
        for _ in 0..ROUNDS {
            let mut encoder = encoder(&ctx);
            targets.pass(&mut encoder, None, true, |pass| {
                set_state(pass, &scene, &FULL);
                pass.execute_bundles([&bundle]);
            });
            if let Some(previous) = last.replace(encoder) {
                ctx.queue.submit([previous.finish()]);
            }
        }
        assert_recorded(&ctx);
        drop((scene, bundle));
        images.push(targets.read(&ctx, last.unwrap()).await);
    }
    assert!(images.iter().all(|image| *image == images[0]));

    ctx.async_poll(wgpu::PollType::wait_indefinitely())
        .await
        .unwrap();
    #[cfg(any(target_os = "linux", target_os = "windows"))]
    if let Some(device) = unsafe { ctx.device.as_hal::<wgpu::hal::api::Vulkan>() } {
        assert_eq!(device.native_bundles_alive(), 0);
    }
}

#[apply(gpu_test!)]
static RENDER_BUNDLE_4_THREADS: GpuTestConfiguration = GpuTestConfiguration::new()
    .parameters(TestParameters::default().expect_fail(FailureCase::webgl2()))
    .run_async(four_threads);

/// Threads record and execute the same bundle at once, with different states.
async fn four_threads(ctx: TestingContext) {
    let scene = Scene::new(&ctx, 1);
    let bundle = scene.bundle(&ctx);
    let threads: Vec<_> = (0..4)
        .map(|i| {
            let state = State {
                scissor: [i * 8, 0, 24, 48],
                ..FULL
            };
            (state, Targets::new(&ctx, 1, false))
        })
        .collect();
    let encode = |use_bundle: bool, state: &State, targets: &Targets| {
        let mut encoder = encoder(&ctx);
        targets.pass(&mut encoder, None, true, |pass| {
            set_state(pass, &scene, state);
            if use_bundle {
                pass.execute_bundles([&bundle]);
            } else {
                draw_grid!(scene, pass);
            }
        });
        encoder
    };
    let mut expected = Vec::new();
    for (state, targets) in &threads {
        expected.push(targets.read(&ctx, encode(false, state, targets)).await);
    }
    for _ in 0..20 {
        let encoders: Vec<_> = std::thread::scope(|scope| {
            let handles: Vec<_> = threads
                .iter()
                .map(|(state, targets)| scope.spawn(|| encode(true, state, targets)))
                .collect();
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        });
        for ((encoder, (_, targets)), expected) in encoders.into_iter().zip(&threads).zip(&expected)
        {
            assert!(targets.read(&ctx, encoder).await == *expected);
        }
    }
    assert_recorded(&ctx);
}
