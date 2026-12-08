use anyrender::recording::RenderCommand;
use anyrender::{Paint, ResourceId};
use kurbo::{Affine, PathEl, Point, Rect};
use peniko::{BlendMode, Extend, ImageAlphaType, ImageData, ImageFormat, ImageQuality};
use rustc_hash::FxHashMap;
use wgpu::util::DeviceExt;

#[derive(Clone, Debug, PartialEq)]
pub enum Source {
    Solid,
    Resource(ResourceId),
    Image(ImageData),
    Backdrop { sigma: f32, radius: f32, matrix: Option<[f32; 20]> },
}

#[derive(Clone, Debug, PartialEq)]
pub struct Quad {
    pub source: Source,
    pub nearest: bool,
    pub rect: Rect,
    pub uv: Affine,
    pub color: [f32; 4],
}

/// The frame `commands` as quads to draw in order with premultiplied source-over blending, or `None` when a command
/// cannot be drawn that way. A quad is a fill of an axis-aligned rectangle (each subpath of the shape made of a move
/// and straight lines along the axes, under a transform without rotation or skew) with a solid color, an image of 8-bit
/// premultiplied RGBA or a resource, sampled with low (nearest) or medium (bilinear) quality, a padding or no extend, and
/// a brush transform of any kind. `rect` is the quad on the screen, intersected with the rectangle clips open around it
/// (`PushClipLayer`, or `PushLayer` with normal blending, full opacity and no filter, whose clip is such a rectangle);
/// `uv` maps a screen point to a point of the image in pixels; `color` is the premultiplied color, or the image's alpha
/// in every channel. Fills that end up empty are left out. A `PushLayer` with normal blending, full opacity, no filter, a
/// backdrop filter [`glass`] accepts, a transform without rotation or skew and a clip [`rounded`] accepts becomes a
/// `Source::Backdrop` quad over its clip on the screen (intersected with the clips open around it), with the blur's
/// standard deviation and the corner radius in screen pixels, and its clip is open until its `PopLayer`.
pub fn quads(commands: &[RenderCommand]) -> Option<Vec<Quad>> {
    let mut clips: Vec<Rect> = Vec::new();
    let mut out = Vec::new();
    for command in commands {
        match command {
            RenderCommand::PushClipLayer(c) => {
                let r = single(&rects(&c.clip)?)?;
                let r = screen(c.transform, r)?;
                clips.push(clips.last().map_or(r, |top| top.intersect(r)));
            }
            RenderCommand::PushLayer(l) if l.backdrop_filter.is_some() => {
                if l.alpha != 1.0 || l.blend != BlendMode::default() || l.filter.is_some() || !axis_aligned(l.transform) {
                    return None;
                }
                let (sigma, matrix) = glass(l.backdrop_filter.as_deref()?)?;
                let (clip, radius) = rounded(&l.clip)?;
                let [a, _, _, d, _, _] = l.transform.as_coeffs();
                let scale = (a * d).abs().sqrt();
                let mut r = screen(l.transform, clip)?;
                if let Some(top) = clips.last() {
                    r = r.intersect(*top);
                }
                clips.push(r);
                if r.width() > 0.0 && r.height() > 0.0 {
                    let source = Source::Backdrop { sigma: sigma * scale as f32, radius: (radius * scale) as f32, matrix };
                    out.push(Quad { source, nearest: false, rect: r, uv: Affine::IDENTITY, color: [0.0; 4] });
                }
            }
            RenderCommand::PushLayer(l) => {
                if l.alpha != 1.0 || l.blend != BlendMode::default() || l.filter.is_some() {
                    return None;
                }
                let r = screen(l.transform, single(&rects(&l.clip)?)?)?;
                clips.push(clips.last().map_or(r, |top| top.intersect(r)));
            }
            RenderCommand::PopLayer => {
                clips.pop()?;
            }
            RenderCommand::Fill(f) => {
                let (source, nearest, color, image_from_local) = match &f.brush {
                    Paint::Solid(c) => {
                        let [r, g, b, a] = c.premultiply().components;
                        (Source::Solid, false, [r, g, b, a], Affine::IDENTITY)
                    }
                    Paint::Resource(b) => {
                        let nearest = sampling(b.sampler.quality, b.sampler.x_extend, b.sampler.y_extend)?;
                        let a = b.sampler.alpha;
                        (Source::Resource(b.image), nearest, [a; 4], f.brush_transform.unwrap_or_default().inverse())
                    }
                    Paint::Image(b) => {
                        let nearest = sampling(b.sampler.quality, b.sampler.x_extend, b.sampler.y_extend)?;
                        if b.image.format != ImageFormat::Rgba8 || b.image.alpha_type != ImageAlphaType::AlphaPremultiplied {
                            return None;
                        }
                        let a = b.sampler.alpha;
                        (Source::Image(b.image.clone()), nearest, [a; 4], f.brush_transform.unwrap_or_default().inverse())
                    }
                    _ => return None,
                };
                if !axis_aligned(f.transform) {
                    return None;
                }
                let uv = image_from_local * f.transform.inverse();
                for r in rects(&f.shape)? {
                    let mut r = screen(f.transform, r)?;
                    if let Some(clip) = clips.last() {
                        r = r.intersect(*clip);
                    }
                    if r.width() > 0.0 && r.height() > 0.0 {
                        out.push(Quad { source: source.clone(), nearest, rect: r, uv, color });
                    }
                }
            }
            _ => return None,
        }
    }
    clips.is_empty().then_some(out)
}

/// The standard deviation and color matrix of `filter` when it is a Gaussian blur, optionally followed by one color
/// matrix (CSS `blur()` and `blur() saturate()`), or none for any other filter.
pub fn glass(filter: &anyrender::filters::Filter) -> Option<(f32, Option<[f32; 20]>)> {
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

/// The rectangle and corner radius of `path` when it is one rectangle (radius 0) or one rectangle with the same
/// radius at every corner: the radius is the smallest distance from a corner, along its edge, of a segment end lying on
/// an edge, and every segment end must lie on the rounded rectangle's outline within 1% of the radius (at least
/// 0.01 px). `None` for any other shape.
fn rounded(path: &kurbo::BezPath) -> Option<(Rect, f64)> {
    if let Some(r) = rects(path).as_deref().and_then(single) {
        return Some((r, 0.0));
    }
    let b = kurbo::Shape::bounding_box(path);
    let mut ends: Vec<Point> = Vec::new();
    let mut moves = 0;
    for el in path.elements() {
        match *el {
            PathEl::MoveTo(p) => {
                moves += 1;
                ends.push(p);
            }
            PathEl::LineTo(p) | PathEl::QuadTo(_, p) | PathEl::CurveTo(_, _, p) => ends.push(p),
            PathEl::ClosePath => {}
        }
    }
    if moves != 1 || b.width() <= 0.0 || b.height() <= 0.0 {
        return None;
    }
    let eps = 1e-6;
    let radius = ends
        .iter()
        .filter_map(|p| {
            let along_y = || (p.y - b.y0).min(b.y1 - p.y);
            let along_x = || (p.x - b.x0).min(b.x1 - p.x);
            if (p.x - b.x0).abs() < eps || (p.x - b.x1).abs() < eps {
                Some(along_y())
            } else if (p.y - b.y0).abs() < eps || (p.y - b.y1).abs() < eps {
                Some(along_x())
            } else {
                None
            }
        })
        .filter(|d| *d > eps)
        .fold(f64::INFINITY, f64::min);
    if !radius.is_finite() {
        return None;
    }
    let (c, half) = (b.center(), (b.width() / 2.0, b.height() / 2.0));
    let outline = |p: &Point| {
        let q = ((p.x - c.x).abs() - (half.0 - radius), (p.y - c.y).abs() - (half.1 - radius));
        (q.0.max(0.0).hypot(q.1.max(0.0)) + q.0.max(q.1).min(0.0) - radius).abs()
    };
    let tolerance = (radius * 0.01).max(0.01);
    ends.iter().all(|p| outline(p) <= tolerance).then_some((b, radius))
}

/// Whether `quality`, `x` and `y` can be sampled by a quad: `Some(true)` for nearest sampling (low quality),
/// `Some(false)` for bilinear (medium), `None` for high quality or an extend that repeats or reflects.
fn sampling(quality: ImageQuality, x: Extend, y: Extend) -> Option<bool> {
    if x != Extend::Pad || y != Extend::Pad {
        return None;
    }
    match quality {
        ImageQuality::Low => Some(true),
        ImageQuality::Medium => Some(false),
        ImageQuality::High => None,
    }
}

/// Whether `t` only scales (by positive or negative factors) and translates.
fn axis_aligned(t: Affine) -> bool {
    let [_, b, c, _, _, _] = t.as_coeffs();
    b == 0.0 && c == 0.0
}

/// `r` under `t`, when `t` keeps rectangles axis-aligned; `None` otherwise.
fn screen(t: Affine, r: Rect) -> Option<Rect> {
    axis_aligned(t).then(|| t.transform_rect_bbox(r))
}

/// The only rectangle of `rs`, or `None` when there is not exactly one.
fn single(rs: &[Rect]) -> Option<Rect> {
    (rs.len() == 1).then(|| rs[0])
}

/// The axis-aligned rectangles that make up `path`, one per subpath, or `None` when a subpath is not one: a move then
/// three or four straight lines along the axes (the last may return to the start), with an optional close.
fn rects(path: &kurbo::BezPath) -> Option<Vec<Rect>> {
    let mut out = Vec::new();
    let mut pts: Vec<Point> = Vec::new();
    let mut finish = |pts: &mut Vec<Point>| -> Option<()> {
        if pts.is_empty() {
            return Some(());
        }
        if pts.len() == 5 && pts[4] == pts[0] {
            pts.pop();
        }
        if pts.len() != 4 {
            return None;
        }
        for i in 0..4 {
            let (a, b) = (pts[i], pts[(i + 1) % 4]);
            if a.x != b.x && a.y != b.y {
                return None;
            }
        }
        let r = Rect::from_points(pts[0], pts[2]);
        if pts.iter().any(|p| (p.x != r.x0 && p.x != r.x1) || (p.y != r.y0 && p.y != r.y1)) {
            return None;
        }
        out.push(r);
        pts.clear();
        Some(())
    };
    for el in path.elements() {
        match *el {
            PathEl::MoveTo(p) => {
                finish(&mut pts)?;
                pts.push(p);
            }
            PathEl::LineTo(p) => pts.push(p),
            PathEl::ClosePath => finish(&mut pts)?,
            _ => return None,
        }
    }
    finish(&mut pts)?;
    Some(out)
}

#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct Vertex {
    pos: [f32; 2],
    uv: [f32; 2],
    rect: [f32; 4],
    color: [f32; 4],
}

const SHADER: &str = r#"
struct V {
    @builtin(position) pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
    @location(1) @interpolate(flat) rect: vec4<f32>,
    @location(2) @interpolate(flat) color: vec4<f32>,
};
@group(0) @binding(0) var tex: texture_2d<f32>;
@group(0) @binding(1) var smp: sampler;
@vertex fn vs(@location(0) pos: vec2<f32>, @location(1) uv: vec2<f32>, @location(2) rect: vec4<f32>, @location(3) color: vec4<f32>) -> V {
    var o: V;
    o.pos = vec4<f32>(pos, 0.0, 1.0);
    o.uv = uv;
    o.rect = rect;
    o.color = color;
    return o;
}
@fragment fn fs(v: V) -> @location(0) vec4<f32> {
    let p = v.pos.xy;
    let cx = clamp(min(p.x + 0.5, v.rect.z) - max(p.x - 0.5, v.rect.x), 0.0, 1.0);
    let cy = clamp(min(p.y + 0.5, v.rect.w) - max(p.y - 0.5, v.rect.y), 0.0, 1.0);
    let size = vec2<f32>(textureDimensions(tex));
    return textureSample(tex, smp, v.uv / size) * v.color * (cx * cy);
}
"#;

pub struct QuadRenderer {
    pipeline: wgpu::RenderPipeline,
    layout: wgpu::BindGroupLayout,
    samplers: [wgpu::Sampler; 2],
    white: wgpu::TextureView,
    images: FxHashMap<u64, (wgpu::TextureView, u64)>,
    frame: u64,
}

impl QuadRenderer {
    /// A renderer of [`Quad`]s into textures of `format`, with premultiplied source-over blending.
    pub fn new(device: &wgpu::Device, queue: &wgpu::Queue, format: wgpu::TextureFormat) -> Self {
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("Quads"),
            source: wgpu::ShaderSource::Wgsl(SHADER.into()),
        });
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("Quads"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("Quads"),
            bind_group_layouts: &[Some(&layout)],
            immediate_size: 0,
        });
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("Quads"),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: &module,
                entry_point: Some("vs"),
                compilation_options: Default::default(),
                buffers: &[Some(wgpu::VertexBufferLayout {
                    array_stride: std::mem::size_of::<Vertex>() as u64,
                    step_mode: wgpu::VertexStepMode::Vertex,
                    attributes: &wgpu::vertex_attr_array![0 => Float32x2, 1 => Float32x2, 2 => Float32x4, 3 => Float32x4],
                })],
            },
            fragment: Some(wgpu::FragmentState {
                module: &module,
                entry_point: Some("fs"),
                compilation_options: Default::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format,
                    blend: Some(wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview_mask: None,
            cache: None,
        });
        let sampler = |filter| {
            device.create_sampler(&wgpu::SamplerDescriptor {
                label: Some("Quads"),
                mag_filter: filter,
                min_filter: filter,
                ..Default::default()
            })
        };
        let white = device
            .create_texture_with_data(
                queue,
                &wgpu::TextureDescriptor {
                    label: Some("Quads white"),
                    size: wgpu::Extent3d { width: 1, height: 1, depth_or_array_layers: 1 },
                    mip_level_count: 1,
                    sample_count: 1,
                    dimension: wgpu::TextureDimension::D2,
                    format: wgpu::TextureFormat::Rgba8Unorm,
                    usage: wgpu::TextureUsages::TEXTURE_BINDING,
                    view_formats: &[],
                },
                wgpu::util::TextureDataOrder::LayerMajor,
                &[255; 4],
            )
            .create_view(&Default::default());
        QuadRenderer {
            pipeline,
            layout,
            samplers: [sampler(wgpu::FilterMode::Linear), sampler(wgpu::FilterMode::Nearest)],
            white,
            images: FxHashMap::default(),
            frame: 0,
        }
    }

    /// Draws `quads` in order into `view` (`size` pixels), which is first cleared to the premultiplied `clear` when it is
    /// given and keeps its pixels otherwise, with
    /// the commands recorded in `encoder`. A resource is looked up in `views` and a quad whose resource is missing is
    /// skipped; an image is uploaded the first frame it is drawn and kept while frames keep drawing it, then dropped
    /// after 120 frames without it.
    pub fn draw(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        encoder: &mut wgpu::CommandEncoder,
        view: &wgpu::TextureView,
        size: (u32, u32),
        clear: Option<[f64; 4]>,
        quads: &[Quad],
        views: &FxHashMap<ResourceId, wgpu::TextureView>,
    ) {
        self.frame += 1;
        let frame = self.frame;
        let (w, h) = (size.0 as f64, size.1 as f64);
        let mut vertices: Vec<Vertex> = Vec::with_capacity(quads.len() * 6);
        let mut batches: Vec<(wgpu::TextureView, bool, u32)> = Vec::new();
        for q in quads {
            let tex = match &q.source {
                Source::Solid => self.white.clone(),
                Source::Backdrop { .. } => continue,
                Source::Resource(id) => match views.get(id) {
                    Some(v) => v.clone(),
                    None => continue,
                },
                Source::Image(image) => {
                    let entry = self.images.entry(image.data.id()).or_insert_with(|| {
                        let view = device
                            .create_texture_with_data(
                                queue,
                                &wgpu::TextureDescriptor {
                                    label: Some("Quads image"),
                                    size: wgpu::Extent3d { width: image.width, height: image.height, depth_or_array_layers: 1 },
                                    mip_level_count: 1,
                                    sample_count: 1,
                                    dimension: wgpu::TextureDimension::D2,
                                    format: wgpu::TextureFormat::Rgba8Unorm,
                                    usage: wgpu::TextureUsages::TEXTURE_BINDING,
                                    view_formats: &[],
                                },
                                wgpu::util::TextureDataOrder::LayerMajor,
                                image.data.data(),
                            )
                            .create_view(&Default::default());
                        (view, frame)
                    });
                    entry.1 = frame;
                    entry.0.clone()
                }
            };
            let r = q.rect;
            let (x0, y0, x1, y1) = (r.x0.floor(), r.y0.floor(), r.x1.ceil(), r.y1.ceil());
            let corner = |x: f64, y: f64| {
                let p = q.uv * Point::new(x, y);
                Vertex {
                    pos: [(x / w * 2.0 - 1.0) as f32, (1.0 - y / h * 2.0) as f32],
                    uv: [p.x as f32, p.y as f32],
                    rect: [r.x0 as f32, r.y0 as f32, r.x1 as f32, r.y1 as f32],
                    color: q.color,
                }
            };
            let (a, b, c, d) = (corner(x0, y0), corner(x1, y0), corner(x1, y1), corner(x0, y1));
            vertices.extend([a, b, c, a, c, d]);
            match batches.last_mut() {
                Some((v, n, count)) if *v == tex && *n == q.nearest => *count += 6,
                _ => batches.push((tex, q.nearest, 6)),
            }
        }
        self.images.retain(|_, (_, seen)| frame - *seen < 120);
        let buffer = (!vertices.is_empty()).then(|| {
            device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: Some("Quads"),
                contents: bytemuck::cast_slice(&vertices),
                usage: wgpu::BufferUsages::VERTEX,
            })
        });
        let groups: Vec<wgpu::BindGroup> = batches
            .iter()
            .map(|(tex, nearest, _)| {
                device.create_bind_group(&wgpu::BindGroupDescriptor {
                    label: Some("Quads"),
                    layout: &self.layout,
                    entries: &[
                        wgpu::BindGroupEntry { binding: 0, resource: wgpu::BindingResource::TextureView(tex) },
                        wgpu::BindGroupEntry {
                            binding: 1,
                            resource: wgpu::BindingResource::Sampler(&self.samplers[*nearest as usize]),
                        },
                    ],
                })
            })
            .collect();
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("Quads"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view,
                depth_slice: None,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: clear.map_or(wgpu::LoadOp::Load, |c| wgpu::LoadOp::Clear(wgpu::Color { r: c[0], g: c[1], b: c[2], a: c[3] })),
                    store: wgpu::StoreOp::Store,
                },
            })],
            depth_stencil_attachment: None,
            timestamp_writes: None,
            occlusion_query_set: None,
            multiview_mask: None,
        });
        let Some(buffer) = buffer else { return };
        pass.set_pipeline(&self.pipeline);
        pass.set_vertex_buffer(0, buffer.slice(..));
        let mut first = 0;
        for ((_, _, count), group) in batches.iter().zip(&groups) {
            pass.set_bind_group(0, group, &[]);
            pass.draw(first..first + count, 0..1);
            first += count;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyrender::filters::{Filter, FilterEffect};
    use anyrender::recording::{FillCommand, LayerCommand};
    use kurbo::{RoundedRect, Shape};
    use peniko::{Color, Fill};
    use std::sync::Arc;

    fn layer(clip: kurbo::BezPath, transform: Affine, backdrop: Filter) -> RenderCommand {
        RenderCommand::PushLayer(LayerCommand {
            fill: Fill::NonZero,
            blend: BlendMode::default(),
            alpha: 1.0,
            transform,
            clip,
            filter: None,
            backdrop_filter: Some(Arc::new(backdrop)),
        })
    }

    fn fill(r: Rect, transform: Affine) -> RenderCommand {
        RenderCommand::Fill(FillCommand {
            fill: Fill::NonZero,
            transform,
            brush: Paint::Solid(Color::from_rgba8(255, 255, 255, 128)),
            brush_transform: None,
            shape: r.to_path(0.1),
            anti_aliasing: anyrender::AntiAliasing::Enabled,
        })
    }

    #[test]
    fn a_glass_layer_becomes_a_backdrop_step() {
        let t = Affine::scale(0.25);
        let area = Rect::new(0.0, 0.0, 200.0, 100.0);
        let frost = Filter::linear_list([FilterEffect::blur(16.0), FilterEffect::saturate(1.8)], area);
        let commands = vec![
            layer(RoundedRect::new(10.0, 10.0, 110.0, 60.0, 8.0).to_path(0.1), t, frost),
            fill(Rect::new(20.0, 20.0, 40.0, 40.0), t),
            RenderCommand::PopLayer,
        ];
        let list = quads(&commands).expect("quads");
        assert_eq!(list.len(), 2);
        match &list[0].source {
            Source::Backdrop { sigma, radius, matrix } => {
                assert!((sigma - 4.0).abs() < 1e-4);
                assert!((radius - 2.0).abs() < 1e-3);
                assert!(matrix.is_some());
            }
            other => panic!("{other:?}"),
        }
        let r = list[0].rect;
        assert!((r.x0 - 2.5).abs() < 1e-6 && (r.y0 - 2.5).abs() < 1e-6 && (r.x1 - 27.5).abs() < 1e-6 && (r.y1 - 15.0).abs() < 1e-6, "{r:?}");
        assert_eq!(list[1].rect, Rect::new(5.0, 5.0, 10.0, 10.0));
    }

    #[test]
    fn a_glass_with_another_filter_or_shape_is_not_quads() {
        let area = Rect::new(0.0, 0.0, 200.0, 100.0);
        let only_matrix = vec![layer(Rect::new(0.0, 0.0, 50.0, 50.0).to_path(0.1), Affine::IDENTITY, Filter::single(FilterEffect::saturate(2.0), area)), RenderCommand::PopLayer];
        assert!(quads(&only_matrix).is_none());
        let mut tri = kurbo::BezPath::new();
        tri.move_to((0.0, 0.0));
        tri.line_to((50.0, 0.0));
        tri.line_to((0.0, 50.0));
        tri.close_path();
        let triangle = vec![layer(tri, Affine::IDENTITY, Filter::single(FilterEffect::blur(4.0), area)), RenderCommand::PopLayer];
        assert!(quads(&triangle).is_none());
    }
}
