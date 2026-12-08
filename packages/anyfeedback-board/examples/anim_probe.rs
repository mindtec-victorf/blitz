use anyfeedback_board::anyrender::{self, PaintScene, RenderContext, ResourceId, Scene};
use anyfeedback_board::{bake_piece, damage, open, paint_within};
use anyfeedback_board::anyrender::recording::RenderCommand;
use anyrender_vello_gpu::quads::{Quad, QuadRenderer, Source, quads};
use anyrender_vello_gpu::stamp::{bounds, normalize};
use anyrender_vello_gpu::{ExternalTextures, ImageCache, ImageManager, VelloGpuScenePainter};
use peniko::kurbo::{Affine, Point, Rect, Shape, Vec2};
use peniko::{Fill, ImageQuality, ImageSampler};
use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};
use vello_common::reexports::gpu::RectU16;
use vello_gpu::{ClearSettings, RenderOptions, RenderSize, RenderTarget, RenderTargetConfig, Renderer, TargetInit};
use wgpu_context::{BufferRenderer, BufferRendererConfig, DeviceHandle};

const FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8Unorm;
const TILE: f64 = 64.0;


const BLUR: &str = r"
struct U { dir: vec2<f32>, src_off: vec2<f32>, sigma: f32, matrix: f32, pad: vec2<f32>, r0: vec4<f32>, r1: vec4<f32>, r2: vec4<f32>, r3: vec4<f32>, off: vec4<f32> };
@group(0) @binding(0) var tex: texture_2d<f32>;
@group(0) @binding(1) var<uniform> u: U;
@vertex fn vs(@builtin(vertex_index) i: u32) -> @builtin(position) vec4<f32> {
    let p = vec2<f32>(f32((i << 1u) & 2u), f32(i & 2u));
    return vec4<f32>(p * 2.0 - 1.0, 0.0, 1.0);
}
@fragment fn fs(@builtin(position) pos: vec4<f32>) -> @location(0) vec4<f32> {
    let size = vec2<i32>(textureDimensions(tex));
    let c = vec2<i32>(floor(pos.xy + u.src_off));
    let step = max(1, i32(floor(u.sigma / u.pad.x)));
    let r = i32(ceil(u.sigma * 3.0)) / step;
    var acc = vec4<f32>(0.0);
    var sum = 0.0;
    for (var k = -r; k <= r; k++) {
        let d = f32(k * step);
        let w = exp(-d * d / (2.0 * u.sigma * u.sigma));
        acc += textureLoad(tex, clamp(c + vec2<i32>(u.dir) * k * step, vec2<i32>(0), size - 1), 0) * w;
        sum += w;
    }
    var o = acc / sum;
    if (u.matrix > 0.5) {
        let a = max(o.a, 1e-5);
        let v = vec4<f32>(o.rgb / a, o.a);
        let m = clamp(vec4<f32>(dot(u.r0, v), dot(u.r1, v), dot(u.r2, v), dot(u.r3, v)) + u.off, vec4<f32>(0.0), vec4<f32>(1.0));
        o = vec4<f32>(m.rgb * m.a, m.a);
    }
    return o;
}
";

struct Blur {
    pipeline: wgpu::RenderPipeline,
    layout: wgpu::BindGroupLayout,
}

impl Blur {
    /// Builds the two-pass Gaussian blur pipeline drawing into `FORMAT` targets.
    fn new(device: &wgpu::Device) -> Blur {
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor { label: Some("blur"), source: wgpu::ShaderSource::Wgsl(BLUR.into()) });
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: None,
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture { sample_type: wgpu::TextureSampleType::Float { filterable: false }, view_dimension: wgpu::TextureViewDimension::D2, multisampled: false },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Buffer { ty: wgpu::BufferBindingType::Uniform, has_dynamic_offset: false, min_binding_size: None },
                    count: None,
                },
            ],
        });
        let pl = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor { label: None, bind_group_layouts: &[Some(&layout)], immediate_size: 0 });
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("blur"),
            layout: Some(&pl),
            vertex: wgpu::VertexState { module: &module, entry_point: Some("vs"), compilation_options: Default::default(), buffers: &[] },
            fragment: Some(wgpu::FragmentState {
                module: &module,
                entry_point: Some("fs"),
                compilation_options: Default::default(),
                targets: &[Some(wgpu::ColorTargetState { format: FORMAT, blend: None, write_mask: wgpu::ColorWrites::ALL })],
            }),
            primitive: Default::default(),
            depth_stencil: None,
            multisample: Default::default(),
            multiview_mask: None,
            cache: None,
        });
        Blur { pipeline, layout }
    }

    /// Records into `encoder` the replacement of `rect` (whole pixels inside `screen`, a `FORMAT` texture that can be
    /// copied and drawn into) by its Gaussian blur of standard deviation `sigma` pixels, reading `3 * sigma` pixels
    /// around it (every pixel when `BLUR_DENSITY` is unset, else one pixel in `sigma / BLUR_DENSITY`, rounded down and at
    /// least 1), followed by the 4 x 5 color `matrix` on unpremultiplied colors when given; records nothing when `rect`
    /// or the area read is less than a pixel.
    fn run(&self, device: &wgpu::Device, encoder: &mut wgpu::CommandEncoder, screen: &wgpu::TextureView, rect: Rect, sigma: f32, matrix: Option<[f32; 20]>) {
        use wgpu::util::DeviceExt;
        let full = screen.texture().size();
        let margin = (sigma * 3.0).ceil() as f64;
        let area = rect.inflate(margin, margin).intersect(Rect::new(0.0, 0.0, full.width as f64, full.height as f64)).round();
        let (aw, ah) = (area.width() as u32, area.height() as u32);
        if aw == 0 || ah == 0 || rect.width() < 1.0 || rect.height() < 1.0 {
            return;
        }
        let make = || {
            device.create_texture(&wgpu::TextureDescriptor {
                label: None,
                size: wgpu::Extent3d { width: aw, height: ah, depth_or_array_layers: 1 },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: FORMAT,
                usage: wgpu::TextureUsages::COPY_DST | wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::RENDER_ATTACHMENT,
                view_formats: &[],
            })
        };
        let (a, b) = (make(), make());
        encoder.copy_texture_to_texture(
            wgpu::TexelCopyTextureInfo { texture: screen.texture(), mip_level: 0, origin: wgpu::Origin3d { x: area.x0 as u32, y: area.y0 as u32, z: 0 }, aspect: wgpu::TextureAspect::All },
            wgpu::TexelCopyTextureInfo { texture: &a, mip_level: 0, origin: wgpu::Origin3d::ZERO, aspect: wgpu::TextureAspect::All },
            wgpu::Extent3d { width: aw, height: ah, depth_or_array_layers: 1 },
        );
        let m = matrix.unwrap_or([0.0; 20]);
        let density: f32 = std::env::var("BLUR_DENSITY").ok().and_then(|d| d.parse().ok()).unwrap_or(1e9);
        let mut pass = |src: &wgpu::Texture, dst: &wgpu::TextureView, dir: [f32; 2], off: [f32; 2], view: Rect, matrix: bool| {
            let u: [f32; 28] = [
                dir[0], dir[1], off[0], off[1], sigma, matrix as u8 as f32, density, 0.0,
                m[0], m[1], m[2], m[3], m[5], m[6], m[7], m[8], m[10], m[11], m[12], m[13], m[15], m[16], m[17], m[18],
                m[4], m[9], m[14], m[19],
            ];
            let buf = device.create_buffer_init(&wgpu::util::BufferInitDescriptor { label: None, contents: bytemuck::cast_slice(&u), usage: wgpu::BufferUsages::UNIFORM });
            let sv = src.create_view(&Default::default());
            let group = device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: None,
                layout: &self.layout,
                entries: &[wgpu::BindGroupEntry { binding: 0, resource: wgpu::BindingResource::TextureView(&sv) }, wgpu::BindGroupEntry { binding: 1, resource: buf.as_entire_binding() }],
            });
            let mut rp = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: None,
                color_attachments: &[Some(wgpu::RenderPassColorAttachment { view: dst, depth_slice: None, resolve_target: None, ops: wgpu::Operations { load: wgpu::LoadOp::Load, store: wgpu::StoreOp::Store } })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            rp.set_pipeline(&self.pipeline);
            rp.set_bind_group(0, &group, &[]);
            rp.set_viewport(view.x0 as f32, view.y0 as f32, view.width() as f32, view.height() as f32, 0.0, 1.0);
            rp.set_scissor_rect(view.x0 as u32, view.y0 as u32, view.width() as u32, view.height() as u32);
            rp.draw(0..3, 0..1);
        };
        pass(&a, &b.create_view(&Default::default()), [1.0, 0.0], [0.0, 0.0], Rect::new(0.0, 0.0, aw as f64, ah as f64), false);
        let r = rect.round().intersect(area);
        pass(&b, screen, [0.0, 1.0], [-area.x0 as f32, -area.y0 as f32], r, matrix.is_some());
    }
}

/// The standard deviation and color matrix of `filter` when it is a Gaussian blur, optionally followed by one color
/// matrix (CSS `blur()` and `blur() saturate()`), or none for any other filter.
fn glass(filter: &anyrender::Filter) -> Option<(f32, Option<[f32; 20]>)> {
    use anyrender::filters::FilterEffect as E;
    let nodes = filter.nodes();
    let sigma = match &nodes.first()?.effect {
        E::GaussianBlur(b) => b.std_deviation_x,
        _ => return None,
    };
    match nodes.get(1).map(|n| &n.effect) {
        None => Some((sigma, None)),
        Some(E::ColorMatrix(m)) if nodes.len() == 2 => Some((sigma, Some(m.0))),
        _ => None,
    }
}

struct NoContext;
impl RenderContext for NoContext {}

struct Gpu {
    handle: DeviceHandle,
    renderer: Renderer,
    resources: vello_gpu::Resources,
    depth: wgpu::TextureView,
    cache: ImageCache,
    textures: ExternalTextures,
    quads: QuadRenderer,
    size: (u32, u32),
}

impl Gpu {
    /// Opens the adapter `initialize_adapter_from_env_or_default` picks (`WGPU_ADAPTER_NAME`, `WGPU_POWER_PREF`) on DX12
    /// under Windows and prepares a Vello GPU renderer and the quad compositor for `size` targets.
    fn new(size: (u32, u32)) -> Gpu {
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
            backends: if cfg!(windows) { wgpu::Backends::DX12 } else { wgpu::Backends::default() },
            flags: wgpu::InstanceFlags::default(),
            backend_options: wgpu::BackendOptions::default(),
            memory_budget_thresholds: wgpu::MemoryBudgetThresholds::default(),
            display: None,
        });
        let handle = pollster::block_on(DeviceHandle::new_from_compatible_surface(instance, None, None, None)).unwrap();
        eprintln!("adapter: {}", handle.adapter.get_info().name);
        let config = RenderTargetConfig { format: FORMAT, width: size.0 as u16, height: size.1 as u16 };
        let (renderer, resources) = Renderer::new(&handle.device, &handle.queue, &config);
        let depth = renderer.create_depth_texture_view(&RenderSize { width: size.0 as u16, height: size.1 as u16 });
        let quads = QuadRenderer::new(&handle.device, &handle.queue, FORMAT);
        Gpu { handle, renderer, resources, depth, cache: ImageCache::default(), textures: ExternalTextures::default(), quads, size }
    }

    /// A new texture of the probe's target size that can be drawn into and sampled.
    fn target(&self) -> BufferRenderer {
        let usage = wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING;
        BufferRenderer::new(BufferRendererConfig { width: self.size.0, height: self.size.1, usage }, self.handle.clone(), 0)
    }

    /// A new `size` texture that can be drawn into and sampled.
    fn target_sized(&self, size: (u32, u32)) -> BufferRenderer {
        let usage = wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING;
        BufferRenderer::new(BufferRendererConfig { width: size.0, height: size.1, usage }, self.handle.clone(), 0)
    }

    /// Rasterizes `draw` with Vello GPU into `view`, a `size` texture, cleared first, and submits the work.
    fn raster_sized(&mut self, view: &wgpu::TextureView, size: (u32, u32), draw: impl FnOnce(&mut VelloGpuScenePainter<'_>)) {
        let mut scene = vello_gpu::Scene::new(size.0 as u16, size.1 as u16);
        let mut painter = VelloGpuScenePainter::new(
            &mut scene,
            ImageManager::new(&mut self.resources, &self.handle.device, &self.handle.queue, &mut self.cache, &mut self.textures),
            &self.handle,
        );
        draw(&mut painter);
        drop(painter);
        let mut encoder = self.handle.device.create_command_encoder(&Default::default());
        self.renderer
            .render(&scene, &mut self.resources, &mut encoder, RenderTarget { view, depth_view: None }, self.textures.bindings(), RenderOptions::default())
            .unwrap();
        self.handle.queue.submit([encoder.finish()]);
    }

    /// Rasterizes `draw` with Vello GPU into `view`, a `size` texture, after clearing only `rects` (in its pixels), and
    /// submits the work.
    fn raster_rects(&mut self, view: &wgpu::TextureView, size: (u32, u32), rects: &[Rect], draw: impl FnOnce(&mut VelloGpuScenePainter<'_>)) {
        let mut scene = vello_gpu::Scene::new(size.0 as u16, size.1 as u16);
        let mut painter = VelloGpuScenePainter::new(
            &mut scene,
            ImageManager::new(&mut self.resources, &self.handle.device, &self.handle.queue, &mut self.cache, &mut self.textures),
            &self.handle,
        );
        draw(&mut painter);
        drop(painter);
        let clear: Vec<RectU16> = rects.iter().map(|r| RectU16 { x0: r.x0 as u16, y0: r.y0 as u16, x1: r.x1 as u16, y1: r.y1 as u16 }).collect();
        let mut options = RenderOptions::default();
        options.target_init = TargetInit::Clear(ClearSettings::Rects { color: peniko::color::AlphaColor::TRANSPARENT, rects: &clear });
        let mut encoder = self.handle.device.create_command_encoder(&Default::default());
        self.renderer
            .render(&scene, &mut self.resources, &mut encoder, RenderTarget { view, depth_view: None }, self.textures.bindings(), options)
            .unwrap();
        self.handle.queue.submit([encoder.finish()]);
    }

    /// Rasterizes `draw` into `view` with Vello GPU, clearing it first when `clear` is set and drawing over it
    /// otherwise, and submits the work.
    fn raster(&mut self, view: &wgpu::TextureView, clear: bool, draw: impl FnOnce(&mut VelloGpuScenePainter<'_>)) {
        let mut scene = vello_gpu::Scene::new(self.size.0 as u16, self.size.1 as u16);
        let mut painter = VelloGpuScenePainter::new(
            &mut scene,
            ImageManager::new(&mut self.resources, &self.handle.device, &self.handle.queue, &mut self.cache, &mut self.textures),
            &self.handle,
        );
        draw(&mut painter);
        drop(painter);
        let mut encoder = self.handle.device.create_command_encoder(&Default::default());
        let mut options = RenderOptions::default();
        options.target_init = if clear { TargetInit::Clear(ClearSettings::default()) } else { TargetInit::SrcOver };
        self.renderer
            .render(&scene, &mut self.resources, &mut encoder, RenderTarget { view, depth_view: Some(&self.depth) }, self.textures.bindings(), options)
            .unwrap();
        self.handle.queue.submit([encoder.finish()]);
    }

    /// Draws `frame`, made only of quads, into `view` over white and submits the work; false, drawing nothing, when it
    /// is not made only of quads.
    fn composite(&mut self, view: &wgpu::TextureView, frame: &Scene) -> bool {
        let Some(list) = quads(&frame.commands) else {
            return false;
        };
        let mut encoder = self.handle.device.create_command_encoder(&Default::default());
        self.quads.draw(&self.handle.device, &self.handle.queue, &mut encoder, view, self.size, Some([1.0; 4]), &list, self.textures.views());
        self.handle.queue.submit([encoder.finish()]);
        true
    }

    /// Waits for the GPU to finish the work submitted.
    fn wait(&self) {
        let _ = self.handle.device.poll(wgpu::PollType::wait_indefinitely());
    }
}

/// Records into `frame` a fill of the whole `size` resource `id` placed by `place` (texture pixels to target pixels).
fn resource(frame: &mut Scene, id: ResourceId, place: Affine, size: (u32, u32)) {
    let brush = peniko::ImageBrush { image: id, sampler: ImageSampler::new().with_quality(ImageQuality::Medium) };
    let rect = Rect::new(0.0, 0.0, size.0 as f64, size.1 as f64);
    frame.fill(Fill::NonZero, place, anyrender::Paint::Resource(brush), None, &rect, anyrender::AntiAliasing::Enabled);
}

/// Runs `anim_probe <url> <width> <height> <secs> <y0> <y1>` with `MODE` one of `cpu`, `pipe`, `full`, `tiles` or `layers`:
/// plays the page as the live thread does, once every 16 ms for `secs` seconds, keeping the rows `y0..y1` of the page
/// on screen as `cpu` (damaged areas rasterized again on the CPU), `pipe` (as `cpu`, with the rasterization on a second
/// thread while the next frame is resolved and recorded, printing the frames per second, the mean resolve and record
/// times and the mean rasterization time), `full` (the whole piece rasterized by Vello GPU on
/// each change), `tiles` (only the `TILE` cells the change meets rasterized again by Vello GPU into the kept texture) or
/// `layers` (the static layers rasterized once, each live layer rasterized again only when its drawing changes beyond
/// a move, scale, rotation or the opacity of its outer layer, which is applied as the quad's color); the GPU modes
/// composite the frame as quads every frame, a rotated or skewed layer as the quad of its bounding box. Prints the
/// frames, those that changed, the rasterizations, the layer rebuilds, the frames the quads could not draw (in `layers`,
/// the rotated or skewed layers drawn), and the mean time per frame of resolving, recording, the rest of the CPU work
/// and the whole frame until the GPU finished. In `layers`, every changed element stays a source for 3 s after its last
/// change, and each frame the live layers are the current stacking roots of the sources; with `LEAF` set, a changed
/// element with no stacking root and no element children is its own root; with `GLASS` set, every element with a
/// `backdrop-filter` is a live layer drawn without it, and a backdrop filter made of a blur and at most one color matrix
/// is applied at composite time to the pixels already drawn under the layer's clip box; with `PATCH` set, a change
/// outside the live layers that leaves the live set and the number of static layers as they were rasterizes again only
/// the areas [`damage::changed_area`] finds changed in each static layer, inside its kept texture, or the whole static
/// layer when an area leaves its texture; with `STABLE` set, a source stays while its node exists; with `ATLAS` set, the
/// live layers that changed in a frame are rasterized together in one Vello GPU pass into slots of a 4096 px square
/// texture, each keeping its slot while it fits, and a layer with no free slot gets a texture of its own; with `REUSE`
/// set, a layer with a texture of its own rasterized again at the same size draws into the same texture; with `CACHE`
/// also set alongside `ATLAS`, a drawing a layer's node shows a second time within its last 64 drawings keeps its slot as
/// a version of that node, a later frame showing a kept version draws that slot without rasterizing, and the versions
/// are dropped when the atlas is three quarters full. With `WHY`
/// set, frame 200 prints, for each live layer, where its drawing first differs from the kept one, every changed element
/// with no stacking root, each new root with its opacity and filter count, and each change of the live set. With `SHOT`
/// set in a GPU mode, prints how many pixels of the last frame differ from painting the page whole on the CPU and saves
/// both as `<SHOT>-got.png` and `<SHOT>-want.png`. Also prints, in `layers`, the layer rebuilds by cause, the patched
/// rectangles, the whole static rasterizations and the live layer rasterizations with their mean pixels and time per
/// frame.
fn main() {
    let a: Vec<String> = std::env::args().collect();
    let (w, h, secs): (f64, f64, f64) = (a[2].parse().unwrap(), a[3].parse().unwrap(), a[4].parse().unwrap());
    let (y0, y1): (u32, u32) = (a[5].parse().unwrap(), a[6].parse().unwrap());
    let mode = std::env::var("MODE").unwrap_or_else(|_| "cpu".into());
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
    let _g = rt.enter();
    let (mut doc, _) = open(&url::Url::parse(&a[1]).unwrap(), (w, h), Duration::from_secs(5));
    let size = (w as u32, y1 - y0);
    let seen = Rect::new(0.0, y0 as f64, w, y1 as f64);
    let piece = (0, y0, size.0, size.1);
    let shift = Affine::translate((0.0, -(y0 as f64)));
    if mode == "pipe" {
        let (tx, rx) = std::sync::mpsc::sync_channel::<Scene>(1);
        let painter = std::thread::spawn(move || {
            let (mut last, mut pixels, mut frames, mut busy): (Option<Scene>, Option<Vec<u8>>, u32, f64) = (None, None, 0, 0.0);
            while let Ok(scene) = rx.recv() {
                let t = Instant::now();
                match last.as_ref().and_then(|old| damage::changed_area(old, &scene)) {
                    Some(a) if a.is_empty() => {}
                    Some(a) => {
                        damage::repaint(pixels.as_mut().unwrap(), w as u32, y1 - y0, &scene, 1.0, (0, y0), &a);
                    }
                    None => pixels = Some(bake_piece(&scene, 1.0, (0, y0, w as u32, y1 - y0)).data.data().to_vec()),
                }
                busy += t.elapsed().as_secs_f64();
                frames += 1;
                last = Some(scene);
            }
            (frames, busy)
        });
        let start = Instant::now();
        let (mut sent, mut t_res, mut t_rec) = (0u32, 0.0, 0.0);
        let seen = Rect::new(0.0, y0 as f64, w, y1 as f64);
        while start.elapsed().as_secs_f64() < secs {
            let t = Instant::now();
            doc.as_mut().resolve(start.elapsed().as_secs_f64());
            let t1 = Instant::now();
            let scene = paint_within(&mut doc, (w, h), seen);
            t_res += (t1 - t).as_secs_f64();
            t_rec += t1.elapsed().as_secs_f64();
            tx.send(scene).unwrap();
            sent += 1;
            std::thread::sleep(Duration::from_millis(16).saturating_sub(t.elapsed()));
        }
        drop(tx);
        let (painted, busy) = painter.join().unwrap();
        let n = sent as f64 / 1e3;
        println!(
            "pipe: quadros {sent} ({:.1} por s) | resolve {:.2} ms  gravar {:.2} ms  rasterizar (outra thread) {:.2} ms",
            sent as f64 / secs,
            t_res / n,
            t_rec / n,
            busy * 1e3 / painted.max(1) as f64
        );
        return;
    }
    let mut gpu = (mode != "cpu").then(|| Gpu::new(size));
    let page = gpu.as_ref().map(|g| g.target());
    let screen = gpu.as_ref().map(|g| g.target());
    let page_id = ResourceId::new();
    if let (Some(g), Some(p)) = (gpu.as_mut(), page.as_ref()) {
        g.textures.insert(page_id, p.target_texture_view());
    }
    let mut last: Option<Scene> = None;
    let mut pixels: Option<Vec<u8>> = None;
    let mut live: HashMap<blitz_dom::NodeId, Instant> = HashMap::new();
    let mut kept: HashSet<blitz_dom::NodeId> = HashSet::new();
    let mut why = [0u32; 2];
    let mut patches = 0u32;
    let mut live_seen: HashSet<(blitz_dom::NodeId, blitz_dom::NodeId)> = HashSet::new();
    let (mut piece_rasters, mut piece_px, mut static_rasters) = (0u32, 0u64, 0u32);
    let blur = gpu.as_ref().map(|g| Blur::new(&g.handle.device));
    let mut layers: Option<blitz_paint::UiLayers> = None;
    let mut statics: Vec<Option<(BufferRenderer, ResourceId, Rect)>> = Vec::new();
    let mut stamps: HashMap<usize, (Vec<RenderCommand>, Affine, Option<BufferRenderer>, ResourceId, Rect)> = HashMap::new();
    let atlas_on = std::env::var("ATLAS").is_ok();
    const ATLAS: u32 = 4096;
    let atlas = gpu.as_ref().filter(|_| atlas_on).map(|g| g.target_sized((ATLAS, ATLAS)));
    let atlas_id = ResourceId::new();
    if let (Some(g), Some(a)) = (gpu.as_mut(), atlas.as_ref()) {
        g.textures.insert(atlas_id, a.target_texture_view());
    }
    let mut slots: HashMap<usize, Rect> = HashMap::new();
    let mut shown: HashMap<usize, Rect> = HashMap::new();
    let mut seen_once: HashMap<blitz_dom::NodeId, std::collections::VecDeque<Vec<RenderCommand>>> = HashMap::new();
    let cache_on = atlas_on && std::env::var("CACHE").is_ok();
    let mut versions: HashMap<blitz_dom::NodeId, Vec<(Vec<RenderCommand>, Affine, Rect, Rect)>> = HashMap::new();
    let mut hits = 0u32;
    let (mut cpu_px, mut cpu_areas, mut cpu_bakes) = (0u64, 0u64, 0u32);
    let mut resets = 0u32;
    let mut shelf = (0.0f64, 0.0f64, 0.0f64);
    let (mut frames, mut changed, mut rasters, mut fallbacks, mut relayers) = (0u32, 0u32, 0u32, 0u32, 0u32);
    let (mut t_res, mut t_rec, mut t_cpu, mut t_all, mut t_piece) = (0.0, 0.0, 0.0, 0.0, 0.0);
    let start = Instant::now();
    while start.elapsed().as_secs_f64() < secs {
        let t = Instant::now();
        doc.as_mut().resolve(start.elapsed().as_secs_f64());
        let t1 = Instant::now();
        let t2;
        if mode == "layers" {
            let g = gpu.as_mut().unwrap();
            let base = doc.as_mut();
            let damaged = base.take_own_damaged();
            let now = Instant::now();
            let before = kept.clone();
            let mut whole = false;
            let leaf = |id: blitz_dom::NodeId| {
                std::env::var("LEAF").is_ok()
                    && base.get_node(id).is_some_and(|n| n.children.iter().all(|&c| !base.get_node(c).is_some_and(|c| c.is_element())))
            };
            for id in damaged {
                if base.stacking_root(id).is_some() || leaf(id) {
                    live.insert(id, now);
                } else {
                    if std::env::var("WHY").is_ok() {
                        eprintln!("fora de camada: {} t={:.1}", base.node_label(id), start.elapsed().as_secs_f64());
                    }
                    whole = true
                }
            }
            let keep = if std::env::var("STABLE").is_ok() { Duration::MAX } else { Duration::from_secs(3) };
            live.retain(|id, seen| base.get_node(*id).is_some() && now - *seen < keep);
            let mut ids: HashSet<blitz_dom::NodeId> = HashSet::new();
            for &id in live.keys() {
                let root = base.stacking_root(id).or_else(|| leaf(id).then_some(id));
                if let Some(root) = root {
                    ids.insert(root);
                    if std::env::var("WHY").is_ok() && root != id && !live_seen.contains(&(id, root)) {
                        live_seen.insert((id, root));
                        let o = |n: blitz_dom::NodeId| base.get_node(n).and_then(|n| n.primary_styles()).map(|s| (s.get_effects().opacity, s.get_effects().filter.0.len())).unwrap_or_default();
                        eprintln!("raiz {} {:?} para {} t={:.1}", base.node_label(root), o(root), base.node_label(id), start.elapsed().as_secs_f64());
                    }
                }
            }
            if std::env::var("GLASS").is_ok() {
                ids.extend(base.tree().iter().filter(|(_, n)| n.primary_styles().is_some_and(|s| !s.get_effects().backdrop_filter.0.is_empty())).map(|(id, _)| id));
            }
            if std::env::var("WHY").is_ok() && ids != before && !before.is_empty() {
                eprintln!("vivo +{:?} -{:?} t={:.1}", ids.difference(&before).map(|&n| base.node_label(n)).collect::<Vec<_>>(), before.difference(&ids).map(|&n| base.node_label(n)).collect::<Vec<_>>(), start.elapsed().as_secs_f64());
            }
            kept = ids.clone();
            if layers.is_some() {
                why[0] += (ids != before) as u32;
                why[1] += whole as u32;
            }
            if layers.is_none() || ids != before || whole {
                let fresh = blitz_paint::record_layers(base, 1.0, w as u32, h as u32, 0, 0, &ids, Some(seen));
                let Some(fresh) = fresh else {
                    println!("layers: record_layers refused the page (sub-documents or an inexact split)");
                    return;
                };
                let screen_rect = Rect::new(0.0, 0.0, size.0 as f64, size.1 as f64);
                let whole_static = |g: &mut Gpu, s: &Scene| -> Option<(BufferRenderer, ResourceId, Rect)> {
                    let b = bounds(&s.commands, shift)?.intersect(screen_rect);
                    if b.area() <= 0.0 {
                        return None;
                    }
                    let tex = g.target_sized((b.width() as u32, b.height() as u32));
                    let at = Affine::translate((-b.x0, -b.y0)) * shift;
                    g.raster_sized(&tex.target_texture_view(), (b.width() as u32, b.height() as u32), |p| s.replay(p, at));
                    let id = ResourceId::new();
                    g.textures.insert(id, tex.target_texture_view());
                    Some((tex, id, b))
                };
                let patch = std::env::var("PATCH").is_ok()
                    && ids == before
                    && layers.as_ref().is_some_and(|old| old.statics.len() == fresh.statics.len());
                if patch {
                    let old = layers.take().unwrap();
                    for (i, (was, now)) in old.statics.iter().zip(&fresh.statics).enumerate() {
                        let areas = damage::changed_area(was, now);
                        if areas.as_ref().is_some_and(|a| a.is_empty()) {
                            continue;
                        }
                        let inside = statics[i].as_ref().zip(areas.as_ref()).and_then(|((_, _, b), a)| {
                            let rects: Vec<Rect> = a.iter().map(|r| (shift.transform_rect_bbox(*r).intersect(screen_rect)).expand()).filter(|r| r.area() > 0.0).collect();
                            rects.iter().all(|r| b.contains(r.origin()) && b.contains(Point::new(r.x1, r.y1))).then_some((*b, rects))
                        });
                        match inside {
                            Some((b, rects)) => {
                                if rects.is_empty() {
                                    continue;
                                }
                                let local: Vec<Rect> = rects.iter().map(|r| *r - b.origin().to_vec2()).collect();
                                let at = Affine::translate((-b.x0, -b.y0)) * shift;
                                let view = statics[i].as_ref().unwrap().0.target_texture_view();
                                g.raster_rects(&view, (b.width() as u32, b.height() as u32), &local, |p| {
                                    for (r, l) in rects.iter().zip(&local) {
                                        p.push_clip_layer(Fill::NonZero, Affine::IDENTITY, l);
                                        damage::within(now, shift.inverse().transform_rect_bbox(*r)).replay(p, at);
                                        p.pop_layer();
                                    }
                                });
                                patches += rects.len() as u32;
                            }
                            None => {
                                if let Some((_, id, _)) = statics[i].take() {
                                    g.textures.remove(id);
                                }
                                statics[i] = whole_static(g, now);
                                rasters += 1;
                                static_rasters += 1;
                            }
                        }
                    }
                } else {
                    relayers += 1;
                    for (_, id, _) in statics.drain(..).flatten() {
                        g.textures.remove(id);
                    }
                    for (_, _, _, id, _) in stamps.drain().map(|(_, s)| s) {
                        if id != atlas_id {
                            g.textures.remove(id);
                        }
                    }
                    if !cache_on {
                        slots.clear();
                        shelf = (0.0, 0.0, 0.0);
                    }
                    for s in &fresh.statics {
                        let entry = whole_static(g, s);
                        rasters += entry.is_some() as u32;
                        statics.push(entry);
                    }
                }
                layers = Some(fresh);
                changed += 1;
            }
            let pieces = blitz_paint::paint_pieces(base, &mut NoContext, layers.as_ref().unwrap(), 1.0, w as u32, h as u32, 0, 0, Some(seen));
            t2 = Instant::now();
            let mut list: Vec<Quad> = Vec::new();
            let mut cuts: Vec<(usize, Rect, f32, Option<[f32; 20]>)> = Vec::new();
            let static_quad = |list: &mut Vec<Quad>, s: &Option<(BufferRenderer, ResourceId, Rect)>| {
                if let Some((_, id, b)) = s {
                    list.push(Quad { source: Source::Resource(*id), nearest: true, rect: *b, uv: Affine::translate((-b.x0, -b.y0)), color: [1.0; 4] });
                }
            };
            if cache_on && shelf.1 + shelf.2 > ATLAS as f64 * 0.75 {
                versions.clear();
                slots.clear();
                shown.clear();
                shelf = (0.0, 0.0, 0.0);
                stamps.retain(|_, (.., id, _)| *id != atlas_id);
                resets += 1;
            }
            let mut jobs: Vec<(Rect, Scene, Rect)> = Vec::new();
            let nodes = layers.as_ref().unwrap().nodes();
            for (k, painted) in pieces.iter().enumerate() {
                static_quad(&mut list, &statics[k]);
                let mut inner = painted.scene.commands[painted.open..painted.scene.commands.len() - painted.open].to_vec();
                let mut alpha = 1.0f32;
                let mut frost = None;
                if let Some(RenderCommand::PushLayer(l)) = inner.first_mut()
                    && let Some((sigma, matrix)) = l.backdrop_filter.as_deref().and_then(glass)
                {
                    let clip = shift * l.transform;
                    frost = Some((clip.transform_rect_bbox(l.clip.bounding_box()), sigma, matrix));
                    l.backdrop_filter = None;
                }
                if let Some(RenderCommand::PushLayer(l)) = inner.first_mut()
                    && l.blend == peniko::BlendMode::default()
                    && l.filter.is_none()
                    && l.backdrop_filter.is_none()
                {
                    alpha = l.alpha;
                    l.alpha = 1.0;
                }
                let Some((origin, commands)) = normalize(&inner) else { continue };
                if std::env::var("WHY").is_ok() && frames == 200 {
                    if let Some((old, ..)) = stamps.get(&k) {
                        let at = old.iter().zip(&commands).position(|(x, y)| x != y);
                        eprintln!("peca {k}: {} cmds, difere em {at:?}: {:.300}", commands.len(), at.map(|i| format!("{:?} => {:?}", old[i], commands[i])).unwrap_or_default());
                    }
                }
                let cached = (cache_on && stamps.get(&k).is_none_or(|(old, ..)| *old != commands))
                    .then(|| versions.get(&nodes[k]).and_then(|v| v.iter().find(|(c, ..)| *c == commands)).cloned())
                    .flatten();
                if let Some((_, at, b, slot)) = cached {
                    if let Some((.., id, _)) = stamps.remove(&k)
                        && id != atlas_id
                    {
                        g.textures.remove(id);
                    }
                    shown.insert(k, slot);
                    stamps.insert(k, (commands.clone(), at, None, atlas_id, b));
                    hits += 1;
                }
                if stamps.get(&k).is_none_or(|(old, ..)| *old != commands) {
                    let Some(b) = bounds(&inner, Affine::IDENTITY) else { continue };
                    let px = (b.width().max(1.0) as u32, b.height().max(1.0) as u32);
                    let mut open = Scene::new();
                    open.commands.extend(painted.scene.commands[..painted.open].iter().cloned());
                    open.commands.extend(inner.iter().cloned());
                    open.commands.extend(painted.scene.commands[painted.scene.commands.len() - painted.open..].iter().cloned());
                    let old = stamps.remove(&k);
                    let admit = cache_on && seen_once.get(&nodes[k]).is_some_and(|q| q.contains(&commands));
                    if cache_on && !admit {
                        let q = seen_once.entry(nodes[k]).or_default();
                        q.push_back(commands.clone());
                        if q.len() > 64 {
                            q.pop_front();
                        }
                    }
                    let slot = atlas.as_ref().and_then(|_| {
                        let fits = |r: &Rect| r.width() >= px.0 as f64 && r.height() >= px.1 as f64;
                        if let Some(r) = slots.get(&k).filter(|r| !admit && fits(r)) {
                            return Some(*r);
                        }
                        let (w, h) = (px.0 as f64, px.1 as f64);
                        if shelf.0 + w > ATLAS as f64 {
                            shelf = (0.0, shelf.1 + shelf.2 + 2.0, 0.0);
                        }
                        if shelf.0 + w > ATLAS as f64 || shelf.1 + h > ATLAS as f64 {
                            return None;
                        }
                        let r = Rect::new(shelf.0, shelf.1, shelf.0 + w, shelf.1 + h);
                        shelf = (shelf.0 + w + 2.0, shelf.1, shelf.2.max(h));
                        if !admit {
                            slots.insert(k, r);
                        }
                        Some(r)
                    });
                    if let Some((.., id, _)) = &old
                        && *id != atlas_id
                    {
                        g.textures.remove(*id);
                    }
                    let (tex, id) = match slot {
                        Some(r) => {
                            if admit {
                                versions.entry(nodes[k]).or_default().push((commands.clone(), origin, b, r));
                            }
                            shown.insert(k, r);
                            jobs.push((r, open, b));
                            (None, atlas_id)
                        }
                        None => {
                            slots.remove(&k);
                            let reuse = std::env::var("REUSE").is_ok()
                                && old.as_ref().is_some_and(|(.., t, _, ob)| t.is_some() && (ob.width().max(1.0) as u32, ob.height().max(1.0) as u32) == px);
                            let tex = if reuse { old.and_then(|o| o.2).unwrap() } else { g.target_sized(px) };
                            let tp = Instant::now();
                            g.raster_sized(&tex.target_texture_view(), px, |p| open.replay(p, Affine::translate((-b.x0, -b.y0))));
                            t_piece += tp.elapsed().as_secs_f64();
                            let id = ResourceId::new();
                            g.textures.insert(id, tex.target_texture_view());
                            (Some(tex), id)
                        }
                    };
                    stamps.insert(k, (commands, origin, tex, id, b));
                    rasters += 1;
                    piece_rasters += 1;
                    piece_px += (px.0 * px.1) as u64;
                    changed += 1;
                }
                let (_, at, _, id, b) = &stamps[&k];
                let place = shift * origin * at.inverse() * Affine::translate((b.x0, b.y0));
                let corner = if *id == atlas_id { shown[&k].origin().to_vec2() } else { Vec2::ZERO };
                let rect = place.transform_rect_bbox(Rect::new(0.0, 0.0, b.width(), b.height()));
                if place.as_coeffs()[1] != 0.0 || place.as_coeffs()[2] != 0.0 {
                    fallbacks += 1;
                }
                if let Some((r, sigma, matrix)) = frost {
                    cuts.push((list.len(), r, sigma, matrix));
                }
                list.push(Quad { source: Source::Resource(*id), nearest: false, rect, uv: Affine::translate(corner) * place.inverse(), color: [alpha; 4] });
            }
            if let Some(s) = statics.last() {
                static_quad(&mut list, s);
            }
            if !jobs.is_empty() {
                let tp = Instant::now();
                let clear: Vec<Rect> = jobs.iter().map(|(r, ..)| *r).collect();
                let view = atlas.as_ref().unwrap().target_texture_view();
                g.raster_rects(&view, (ATLAS, ATLAS), &clear, |p| {
                    for (r, open, b) in jobs.drain(..) {
                        p.push_clip_layer(Fill::NonZero, Affine::IDENTITY, &r);
                        open.replay(p, Affine::translate((r.x0 - b.x0, r.y0 - b.y0)));
                        p.pop_layer();
                    }
                });
                t_piece += tp.elapsed().as_secs_f64();
            }
            let mut encoder = g.handle.device.create_command_encoder(&Default::default());
            let view = screen.as_ref().unwrap().target_texture_view();
            let mut from = 0;
            for &(at, r, sigma, matrix) in &cuts {
                g.quads.draw(&g.handle.device, &g.handle.queue, &mut encoder, &view, size, (from == 0).then_some([1.0; 4]), &list[from..at], g.textures.views());
                blur.as_ref().unwrap().run(&g.handle.device, &mut encoder, &view, r, sigma, matrix);
                from = at;
            }
            g.quads.draw(&g.handle.device, &g.handle.queue, &mut encoder, &view, size, (from == 0).then_some([1.0; 4]), &list[from..], g.textures.views());
            g.handle.queue.submit([encoder.finish()]);
            t_cpu += t2.elapsed().as_secs_f64();
            g.wait();
        } else {
            let scene = paint_within(&mut doc, (w, h), seen);
            t2 = Instant::now();
            let areas = last.as_ref().and_then(|old| damage::changed_area(old, &scene));
            if areas.as_ref().is_none_or(|a| !a.is_empty()) {
                changed += 1;
                match (mode.as_str(), areas) {
                    ("cpu", Some(a)) => {
                        if std::env::var("WHY").is_ok() && frames % 30 == 0 {
                            eprintln!("areas {:?}", a.iter().map(|r| (r.x0 as i32, r.y0 as i32, r.width() as i32, r.height() as i32)).collect::<Vec<_>>());
                        }
                        cpu_px += damage::repaint(pixels.as_mut().unwrap(), size.0, size.1, &scene, 1.0, (0, y0), &a);
                        cpu_areas += a.len() as u64;
                    }
                    ("cpu", None) => {
                        cpu_bakes += 1;
                        pixels = Some(bake_piece(&scene, 1.0, piece).data.data().to_vec())
                    }
                    ("tiles", Some(a)) => {
                        let mut cells: HashSet<(i64, i64)> = HashSet::new();
                        for r in a.iter().map(|r| r.intersect(seen)).filter(|r| r.area() > 0.0) {
                            for ty in (r.y0 / TILE).floor() as i64..=(r.y1 / TILE).floor() as i64 {
                                for tx in (r.x0 / TILE).floor() as i64..=(r.x1 / TILE).floor() as i64 {
                                    cells.insert((tx, ty));
                                }
                            }
                        }
                        let g = gpu.as_mut().unwrap();
                        g.raster(&page.as_ref().unwrap().target_texture_view(), false, |p| {
                            for &(tx, ty) in &cells {
                                let cell = Rect::new(tx as f64 * TILE, ty as f64 * TILE, (tx + 1) as f64 * TILE, (ty + 1) as f64 * TILE)
                                    .intersect(seen);
                                p.push_clip_layer(Fill::NonZero, shift, &cell);
                                damage::within(&scene, cell).replay(p, shift);
                                p.pop_layer();
                            }
                        });
                        rasters += cells.len() as u32;
                    }
                    _ => {
                        let g = gpu.as_mut().unwrap();
                        g.raster(&page.as_ref().unwrap().target_texture_view(), true, |p| scene.replay(p, shift));
                        rasters += 1;
                    }
                }
            }
            if let Some(g) = gpu.as_mut() {
                let mut frame = Scene::new();
                resource(&mut frame, page_id, Affine::IDENTITY, size);
                g.composite(&screen.as_ref().unwrap().target_texture_view(), &frame);
                t_cpu += t2.elapsed().as_secs_f64();
                g.wait();
            } else {
                t_cpu += t2.elapsed().as_secs_f64();
            }
            last = Some(scene);
        }
        t_res += (t1 - t).as_secs_f64();
        t_rec += (t2 - t1).as_secs_f64();
        t_all += t.elapsed().as_secs_f64();
        frames += 1;
        std::thread::sleep(Duration::from_millis(16).saturating_sub(t.elapsed()));
    }
    if let (Some(screen), Ok(out)) = (screen.as_ref(), std::env::var("SHOT")) {
        let mut got = vec![0u8; (size.0 * size.1 * 4) as usize];
        screen.copy_texture_to_buffer(&mut got);
        let want = bake_piece(&paint_within(&mut doc, (w, h), seen), 1.0, piece);
        let want = want.data.data();
        let off = got.chunks(4).zip(want.chunks(4)).filter(|(a, b)| a.iter().zip(b.iter()).any(|(x, y)| x.abs_diff(*y) > 24)).count();
        println!("pixels diferentes da pintura completa: {off} de {}", size.0 * size.1);
        for (name, px) in [(format!("{out}-got.png"), &got[..]), (format!("{out}-want.png"), want)] {
            image::save_buffer(&name, px, size.0, size.1, image::ColorType::Rgba8).unwrap();
        }
    }
    if let (Some(got), Ok(_), "cpu") = (pixels.as_ref(), std::env::var("SHOT"), mode.as_str()) {
        let want = bake_piece(&paint_within(&mut doc, (w, h), seen), 1.0, piece);
        let off = got.chunks(4).zip(want.data.data().chunks(4)).filter(|(a, b)| a.iter().zip(b.iter()).any(|(x, y)| x.abs_diff(*y) > 24)).count();
        println!("pixels diferentes da pintura completa: {off} de {}", size.0 * size.1);
    }
    if mode == "cpu" {
        println!("repintura: {} px e {:.1} áreas por quadro; faixa inteira pintada {cpu_bakes} vezes", cpu_px / frames.max(1) as u64, cpu_areas as f64 / frames.max(1) as f64);
    }
    if mode == "layers" {
        println!("recamadas por conjunto vivo novo {}, por mudança fora de camada {}; retângulos repintados {patches}; reusos do cache {hits} (atlas esvaziado {resets}x); atlas usado até y={:.0}; estáticas inteiras {static_rasters}; peças {piece_rasters} ({} px por raster, {:.2} ms por quadro)", why[0], why[1], shelf.1 + shelf.2, piece_px / piece_rasters.max(1) as u64, t_piece * 1e3 / frames.max(1) as f64);
    }
    let n = frames as f64 / 1e3;
    println!(
        "{mode}: quadros {frames} mudaram {changed} rasters {rasters} recamadas {relayers} fora-dos-quads {fallbacks} | resolve {:.2} ms  gravar {:.2} ms  cpu-resto {:.2} ms  total-com-gpu {:.2} ms",
        t_res / n,
        t_rec / n,
        t_cpu / n,
        t_all / n
    );
}
