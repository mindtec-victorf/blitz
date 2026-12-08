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
    Shadow { shadow: Rect, radius: f32, sigma: f32, cut: Option<(Rect, f32)> },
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
/// standard deviation and the corner radius in screen pixels, and its clip is open until its `PopLayer`. A box shadow
/// cast outside its box under a transform without rotation or skew becomes a [`shadow_quad`] (intersected with the clips
/// open around it); an inset shadow cannot be drawn as quads. A solid fill of a shape [`rounded`] accepts with a radius above
/// zero, under a transform without rotation or skew, becomes a `Source::Shadow` quad of that box and radius on the
/// screen with standard deviation 0 and no cut (intersected with the clips open around it).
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
            RenderCommand::BoxShadow(b) => {
                let mut q = shadow_quad(b)?;
                if let Some(top) = clips.last() {
                    q.rect = q.rect.intersect(*top);
                }
                if q.rect.width() > 0.0 && q.rect.height() > 0.0 {
                    out.push(q);
                }
            }
            RenderCommand::PushLayer(l) if l.backdrop_filter.is_some() => {
                let mut q = backdrop_quad(l)?;
                if let Some(top) = clips.last() {
                    q.rect = q.rect.intersect(*top);
                }
                clips.push(q.rect);
                if q.rect.width() > 0.0 && q.rect.height() > 0.0 {
                    out.push(q);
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
                let Some(boxes) = rects(&f.shape) else {
                    let (Source::Solid, Some((local, radius))) = (&source, rounded(&f.shape)) else {
                        return None;
                    };
                    let shadow = screen(f.transform, local)?;
                    let radius = (radius * f.transform.as_coeffs()[0].abs()) as f32;
                    let r = clips.last().map_or(shadow, |c| shadow.intersect(*c));
                    if r.width() > 0.0 && r.height() > 0.0 {
                        out.push(Quad { source: Source::Shadow { shadow, radius, sigma: 0.0, cut: None }, nearest, rect: r, uv, color });
                    }
                    continue;
                };
                for r in boxes {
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

/// The `Source::Backdrop` quad of the layer `l` over its clip on the screen, with the blur's standard deviation and the
/// corner radius in screen pixels: when `l` has normal blending, full opacity, no filter, a backdrop filter [`glass`]
/// accepts, a transform without rotation or skew and a clip [`rounded`] accepts; `None` otherwise.
pub fn backdrop_quad(l: &anyrender::recording::LayerCommand) -> Option<Quad> {
    if l.alpha != 1.0 || l.blend != BlendMode::default() || l.filter.is_some() || !axis_aligned(l.transform) {
        return None;
    }
    let (sigma, matrix) = glass(l.backdrop_filter.as_deref()?)?;
    let (clip, radius) = rounded(&l.clip)?;
    let [a, _, _, d, _, _] = l.transform.as_coeffs();
    let scale = (a * d).abs().sqrt();
    let rect = screen(l.transform, clip)?;
    let source = Source::Backdrop { sigma: sigma * scale as f32, radius: (radius * scale) as f32, matrix };
    Some(Quad { source, nearest: false, rect, uv: Affine::IDENTITY, color: [0.0; 4] })
}

/// The `Source::Shadow` quad of the box shadow `b` on the screen: the shadow's box (its box spread and moved by its
/// offset) with its average corner radius and the blur's standard deviation in screen pixels, its color premultiplied,
/// cut out by the box and its average radius for an `Outset` shadow and not cut for an `OutsetUnclipped` one, over the
/// shadow's box grown by three standard deviations. `None` for an inset shadow or a transform with rotation or skew.
pub fn shadow_quad(b: &anyrender::recording::BoxShadowCommand) -> Option<Quad> {
    use anyrender::BoxShadowKind as K;
    if b.kind == K::Inset {
        return None;
    }
    let geometry = anyrender::BoxShadowGeometry::new(&b.box_shape, b.offset, b.spread, b.std_dev, b.kind);
    let [a, _, _, d, _, _] = b.transform.as_coeffs();
    let scale = (a * d).abs().sqrt();
    let shadow = screen(b.transform, geometry.shadow.rect)?;
    let sigma = geometry.std_dev * scale;
    let cut = (b.kind == K::Outset)
        .then(|| screen(b.transform, b.box_shape.rect).map(|r| (r, (b.box_shape.average_radius() * scale) as f32)))
        .flatten();
    let [r, g, bl, al] = b.color.premultiply().components;
    Some(Quad {
        source: Source::Shadow { shadow, radius: (geometry.shadow.average_radius() * scale) as f32, sigma: sigma as f32, cut },
        nearest: false,
        rect: shadow.inflate(3.0 * sigma, 3.0 * sigma),
        uv: Affine::IDENTITY,
        color: [r, g, bl, al],
    })
}

#[derive(Clone, Debug, PartialEq)]
pub struct Cut {
    pub layer: anyrender::recording::LayerCommand,
    pub within: Option<Rect>,
}

/// `commands` cut at every `PushLayer` that [`backdrop_quad`] accepts: `parts[0]` holds what comes before the first
/// such layer and `parts[i]` the layer `i - 1` and what follows it up to the next one, so `parts.len() ==
/// cuts.len() + 1`. Each part after the first starts by opening again the layers open at its cut, then that layer
/// without its backdrop filter; each part before a cut ends by closing the layers open there. `cuts[i].layer` is the
/// cut layer as recorded, backdrop filter included, and `cuts[i].within` the intersection of the boxes (under their
/// transforms) of the clips of the clip and normal layers open around it, or `None` when none is open. Commands
/// without such a layer are one part equal to them.
pub fn cut(commands: &[RenderCommand]) -> (Vec<Vec<RenderCommand>>, Vec<Cut>) {
    let mut parts = vec![Vec::new()];
    let mut cuts = Vec::new();
    let mut open: Vec<(RenderCommand, Option<Rect>)> = Vec::new();
    let boxed = |t: Affine, clip: &kurbo::BezPath| Some(t.transform_rect_bbox(kurbo::Shape::bounding_box(clip)));
    for command in commands {
        match command {
            RenderCommand::PushLayer(l) if l.backdrop_filter.is_some() && backdrop_quad(l).is_some() => {
                let last = parts.last_mut().unwrap();
                last.extend(open.iter().map(|_| RenderCommand::PopLayer));
                let within = open.iter().filter_map(|(_, r)| *r).reduce(|a, b| a.intersect(b));
                let mut bare = l.clone();
                bare.backdrop_filter = None;
                let mut next: Vec<RenderCommand> = open.iter().map(|(c, _)| c.clone()).collect();
                next.push(RenderCommand::PushLayer(bare.clone()));
                parts.push(next);
                open.push((RenderCommand::PushLayer(bare), boxed(l.transform, &l.clip)));
                cuts.push(Cut { layer: l.clone(), within });
            }
            RenderCommand::PushLayer(l) => {
                open.push((command.clone(), boxed(l.transform, &l.clip)));
                parts.last_mut().unwrap().push(command.clone());
            }
            RenderCommand::PushClipLayer(c) => {
                open.push((command.clone(), boxed(c.transform, &c.clip)));
                parts.last_mut().unwrap().push(command.clone());
            }
            RenderCommand::PushMaskLayer(_) => {
                open.push((command.clone(), None));
                parts.last_mut().unwrap().push(command.clone());
            }
            RenderCommand::PopLayer => {
                open.pop();
                parts.last_mut().unwrap().push(command.clone());
            }
            _ => parts.last_mut().unwrap().push(command.clone()),
        }
    }
    (parts, cuts)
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
    shadow: [f32; 4],
    cut: [f32; 4],
    params: [f32; 4],
}

const SHADER: &str = r#"
struct V {
    @builtin(position) pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
    @location(1) @interpolate(flat) rect: vec4<f32>,
    @location(2) @interpolate(flat) color: vec4<f32>,
    @location(3) @interpolate(flat) shadow: vec4<f32>,
    @location(4) @interpolate(flat) cut: vec4<f32>,
    @location(5) @interpolate(flat) params: vec4<f32>,
};
@group(0) @binding(0) var tex: texture_2d<f32>;
@group(0) @binding(1) var smp: sampler;
@vertex fn vs(@location(0) pos: vec2<f32>, @location(1) uv: vec2<f32>, @location(2) rect: vec4<f32>, @location(3) color: vec4<f32>, @location(4) shadow: vec4<f32>, @location(5) cut: vec4<f32>, @location(6) params: vec4<f32>) -> V {
    var o: V;
    o.pos = vec4<f32>(pos, 0.0, 1.0);
    o.uv = uv;
    o.rect = rect;
    o.color = color;
    o.shadow = shadow;
    o.cut = cut;
    o.params = params;
    return o;
}
fn rounded(p: vec2<f32>, b: vec4<f32>, r: f32) -> f32 {
    let q = abs(p - (b.xy + b.zw) * 0.5) - ((b.zw - b.xy) * 0.5 - vec2<f32>(r));
    return length(max(q, vec2<f32>(0.0))) + min(max(q.x, q.y), 0.0) - r;
}
fn erf2(x: vec2<f32>) -> vec2<f32> {
    let s = sign(x);
    let a = abs(x);
    var y = 1.0 + (0.278393 + (0.230389 + 0.078108 * (a * a)) * a) * a;
    y = y * y;
    return s - s / (y * y);
}
fn along(x: f32, y: f32, sigma: f32, corner: f32, half: vec2<f32>) -> f32 {
    let delta = min(half.y - corner - abs(y), 0.0);
    let curved = half.x - corner + sqrt(max(0.0, corner * corner - delta * delta));
    let i = 0.5 + 0.5 * erf2((x + vec2<f32>(-curved, curved)) * (0.70710678 / sigma));
    return i.y - i.x;
}
fn blurred(p: vec2<f32>, b: vec4<f32>, corner: f32, sigma: f32) -> f32 {
    let half = (b.zw - b.xy) * 0.5;
    let q = p - (b.xy + b.zw) * 0.5;
    let start = clamp(-3.0 * sigma, q.y - half.y, q.y + half.y);
    let end = clamp(3.0 * sigma, q.y - half.y, q.y + half.y);
    let step = (end - start) / 8.0;
    var y = start + step * 0.5;
    var v = 0.0;
    for (var i = 0; i < 8; i++) {
        v += along(q.x, q.y - y, sigma, min(corner, min(half.x, half.y)), half) * exp(-y * y / (2.0 * sigma * sigma)) * step;
        y += step;
    }
    return v / (2.50662827 * sigma);
}
@fragment fn fs(v: V) -> @location(0) vec4<f32> {
    let p = v.pos.xy;
    let cx = clamp(min(p.x + 0.5, v.rect.z) - max(p.x - 0.5, v.rect.x), 0.0, 1.0);
    let cy = clamp(min(p.y + 0.5, v.rect.w) - max(p.y - 0.5, v.rect.y), 0.0, 1.0);
    let size = vec2<f32>(textureDimensions(tex));
    let sampled = textureSample(tex, smp, v.uv / size);
    if (v.params.w < 0.5) {
        return sampled * v.color * (cx * cy);
    }
    var a: f32;
    if (v.params.y < 0.01) {
        a = clamp(0.5 - rounded(p, v.shadow, v.params.x), 0.0, 1.0);
    } else {
        a = blurred(p, v.shadow, v.params.x, v.params.y);
    }
    if (v.params.w > 1.5) {
        a *= clamp(rounded(p, v.cut, v.params.z) + 0.5, 0.0, 1.0);
    }
    return v.color * (a * cx * cy);
}
"#;

pub struct QuadRenderer {
    pipeline: wgpu::RenderPipeline,
    layout: wgpu::BindGroupLayout,
    samplers: [wgpu::Sampler; 2],
    white: wgpu::TextureView,
    images: FxHashMap<u64, (wgpu::TextureView, u64)>,
    frame: u64,
    blur: Blur,
    scratch: Vec<Scratch>,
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
                    attributes: &wgpu::vertex_attr_array![0 => Float32x2, 1 => Float32x2, 2 => Float32x4, 3 => Float32x4, 4 => Float32x4, 5 => Float32x4, 6 => Float32x4],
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
            blur: Blur::new(device, format),
            scratch: Vec::new(),
        }
    }

    /// Draws `quads` in order into `view` (`size` pixels), which is first cleared to the premultiplied `clear` when it is
    /// given and keeps its pixels otherwise, with the commands recorded in `encoder`. A resource is looked up in `views`
    /// and a quad whose resource is missing is skipped; an image is uploaded the first frame it is drawn and kept while
    /// frames keep drawing it, then dropped after 120 frames without it. A `Source::Backdrop` quad replaces, inside its
    /// rectangle with corners rounded by its radius, what was drawn before it by its Gaussian blur of its standard
    /// deviation (reading 3 standard deviations around the rectangle, edge pixels repeated past `view`'s edges), followed
    /// by its 4 x 5 color matrix on unpremultiplied colors when it has one; it draws nothing when `view`'s texture cannot
    /// be copied from, when its standard deviation is not positive or when its rectangle is less than a pixel wide or
    /// tall.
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
        let mut clear = clear;
        let mut start = 0;
        for (i, q) in quads.iter().enumerate() {
            if let Source::Backdrop { sigma, radius, matrix } = &q.source {
                self.segment(device, queue, encoder, view, size, clear.take(), &quads[start..i], views);
                start = i + 1;
                self.backdrop(device, encoder, view, q.rect, *sigma, *radius, *matrix);
            }
        }
        self.segment(device, queue, encoder, view, size, clear, &quads[start..], views);
        self.blur.flush(queue);
        let frame = self.frame;
        self.images.retain(|_, (_, seen)| frame - *seen < 120);
        self.scratch.retain(|s| frame - s.seen < 120);
    }

    /// Records into `encoder` the replacement of `rect` in `view` by its blur, as [`QuadRenderer::draw`] describes for a
    /// `Source::Backdrop` quad. The area read (`rect` grown by three standard deviations) is copied into a scratch
    /// texture, halved with a 2 x 2 box filter while the standard deviation left is above 3 (at most 16 times smaller),
    /// blurred there in two separable passes and drawn back with bilinear sampling. Scratch textures come in pairs per
    /// size and are kept while frames keep using that size.
    #[allow(clippy::too_many_arguments)]
    fn backdrop(&mut self, device: &wgpu::Device, encoder: &mut wgpu::CommandEncoder, view: &wgpu::TextureView, rect: Rect, sigma: f32, radius: f32, matrix: Option<[f32; 20]>) {
        let texture = view.texture();
        if !texture.usage().contains(wgpu::TextureUsages::COPY_SRC) || sigma <= 0.0 {
            return;
        }
        let full = texture.size();
        let bounds = Rect::new(0.0, 0.0, full.width as f64, full.height as f64);
        let r = rect.round().intersect(bounds);
        if r.width() < 1.0 || r.height() < 1.0 {
            return;
        }
        let margin = (sigma * 3.0).ceil() as f64;
        let area = r.inflate(margin, margin).intersect(bounds);
        let mut keys = vec![(area.width() as u32, area.height() as u32)];
        let mut f = 1u32;
        while sigma / f as f32 > 3.0 && f < 16 {
            let (w, h) = *keys.last().unwrap();
            keys.push((w.div_ceil(2), h.div_ceil(2)));
            f *= 2;
        }
        let levels: Vec<usize> = keys.iter().map(|&k| self.scratch_pair(device, texture.format(), k)).collect();
        let level = |i: usize| &self.scratch[levels[i]];
        encoder.copy_texture_to_texture(
            wgpu::TexelCopyTextureInfo { texture, mip_level: 0, origin: wgpu::Origin3d { x: area.x0 as u32, y: area.y0 as u32, z: 0 }, aspect: wgpu::TextureAspect::All },
            wgpu::TexelCopyTextureInfo { texture: &level(0).a.texture, mip_level: 0, origin: wgpu::Origin3d::ZERO, aspect: wgpu::TextureAspect::All },
            wgpu::Extent3d { width: keys[0].0, height: keys[0].1, depth_or_array_layers: 1 },
        );
        let whole = |i: usize| Rect::new(0.0, 0.0, keys[i].0 as f64, keys[i].1 as f64);
        for i in 1..keys.len() {
            self.blur.pass(encoder, &level(i - 1).a.group, &level(i).a.view, [0.0; 2], [0.0; 2], whole(i), 0.0, None, None, Some(2.0));
        }
        let last = level(keys.len() - 1);
        let (a, b, whole) = (&last.a, &last.b, whole(keys.len() - 1));
        let s = sigma / f as f32;
        let origin = [-area.x0 as f32, -area.y0 as f32];
        let clip = Some((r, radius));
        self.blur.pass(encoder, &a.group, &b.view, [1.0, 0.0], [0.0; 2], whole, s, None, None, None);
        if f == 1 {
            self.blur.pass(encoder, &b.group, view, [0.0, 1.0], origin, r, s, clip, matrix, None);
        } else {
            self.blur.pass(encoder, &b.group, &a.view, [0.0, 1.0], [0.0; 2], whole, s, None, None, None);
            self.blur.pass(encoder, &a.group, view, [0.0; 2], origin, r, 0.0, clip, matrix, Some(1.0 / f as f32));
        }
    }

    /// The index in `scratch` of the pair of `format` textures of `size`, each with its view and blur bind group, created
    /// when missing, marked used this frame.
    fn scratch_pair(&mut self, device: &wgpu::Device, format: wgpu::TextureFormat, size: (u32, u32)) -> usize {
        let frame = self.frame;
        let at = match self.scratch.iter().position(|s| s.size == size) {
            Some(i) => i,
            None => {
                let make = || {
                    let texture = device.create_texture(&wgpu::TextureDescriptor {
                        label: Some("Backdrop"),
                        size: wgpu::Extent3d { width: size.0, height: size.1, depth_or_array_layers: 1 },
                        mip_level_count: 1,
                        sample_count: 1,
                        dimension: wgpu::TextureDimension::D2,
                        format,
                        usage: wgpu::TextureUsages::COPY_DST | wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::RENDER_ATTACHMENT,
                        view_formats: &[],
                    });
                    let view = texture.create_view(&Default::default());
                    let group = self.blur.group(device, &view);
                    Side { texture, view, group }
                };
                self.scratch.push(Scratch { size, a: make(), b: make(), seen: frame });
                self.scratch.len() - 1
            }
        };
        self.scratch[at].seen = frame;
        at
    }

    /// Draws `quads` in order into `view` in one render pass, as [`QuadRenderer::draw`] describes for quads that are not
    /// backdrops, clearing `view` to `clear` first when it is given.
    #[allow(clippy::too_many_arguments)]
    fn segment(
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
        let frame = self.frame;
        let (w, h) = (size.0 as f64, size.1 as f64);
        let mut vertices: Vec<Vertex> = Vec::with_capacity(quads.len() * 6);
        let mut batches: Vec<(wgpu::TextureView, bool, u32)> = Vec::new();
        for q in quads {
            let tex = match &q.source {
                Source::Solid | Source::Shadow { .. } => self.white.clone(),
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
            let f = |r: Rect| [r.x0 as f32, r.y0 as f32, r.x1 as f32, r.y1 as f32];
            let (shadow, cut, params) = match &q.source {
                Source::Shadow { shadow, radius, sigma, cut } => {
                    let (c, cr) = cut.unwrap_or((Rect::ZERO, 0.0));
                    (f(*shadow), f(c), [*radius, *sigma, cr, if cut.is_some() { 2.0 } else { 1.0 }])
                }
                _ => ([0.0; 4], [0.0; 4], [0.0; 4]),
            };
            let corner = |x: f64, y: f64| {
                let p = q.uv * Point::new(x, y);
                Vertex {
                    pos: [(x / w * 2.0 - 1.0) as f32, (1.0 - y / h * 2.0) as f32],
                    uv: [p.x as f32, p.y as f32],
                    rect: [r.x0 as f32, r.y0 as f32, r.x1 as f32, r.y1 as f32],
                    color: q.color,
                    shadow,
                    cut,
                    params,
                }
            };
            let (a, b, c, d) = (corner(x0, y0), corner(x1, y0), corner(x1, y1), corner(x0, y1));
            vertices.extend([a, b, c, a, c, d]);
            match batches.last_mut() {
                Some((v, n, count)) if *v == tex && *n == q.nearest => *count += 6,
                _ => batches.push((tex, q.nearest, 6)),
            }
        }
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

const BLUR: &str = r"
struct U { dir: vec2<f32>, src_off: vec2<f32>, sigma: f32, matrix: f32, radius: f32, clip: f32, rect: vec4<f32>, r0: vec4<f32>, r1: vec4<f32>, r2: vec4<f32>, r3: vec4<f32>, off: vec4<f32>, mode: vec4<f32> };
@group(0) @binding(0) var tex: texture_2d<f32>;
@group(0) @binding(1) var<uniform> u: U;
@group(0) @binding(2) var smp: sampler;
@vertex fn vs(@builtin(vertex_index) i: u32) -> @builtin(position) vec4<f32> {
    let p = vec2<f32>(f32((i << 1u) & 2u), f32(i & 2u));
    return vec4<f32>(p * 2.0 - 1.0, 0.0, 1.0);
}
@fragment fn fs(@builtin(position) pos: vec4<f32>) -> @location(0) vec4<f32> {
    if (u.clip > 0.5) {
        let c = (u.rect.xy + u.rect.zw) * 0.5;
        let q = abs(pos.xy - c) - ((u.rect.zw - u.rect.xy) * 0.5 - vec2<f32>(u.radius));
        if (length(max(q, vec2<f32>(0.0))) + min(max(q.x, q.y), 0.0) - u.radius > 0.0) {
            discard;
        }
    }
    let size = vec2<i32>(textureDimensions(tex));
    var o: vec4<f32>;
    if (u.mode.x > 0.5) {
        o = textureSampleLevel(tex, smp, (pos.xy + u.src_off) * u.mode.y / vec2<f32>(size), 0.0);
    } else {
        let at = vec2<i32>(floor(pos.xy + u.src_off));
        let step = vec2<i32>(u.dir);
        let r = i32(ceil(u.sigma * 3.0));
        var acc = textureLoad(tex, clamp(at, vec2<i32>(0), size - 1), 0);
        var sum = 1.0;
        var w = 1.0;
        var g = exp(-0.5 / (u.sigma * u.sigma));
        let g2 = g * g;
        for (var k = 1; k <= r; k++) {
            w *= g;
            g *= g2;
            acc += (textureLoad(tex, clamp(at + step * k, vec2<i32>(0), size - 1), 0) + textureLoad(tex, clamp(at - step * k, vec2<i32>(0), size - 1), 0)) * w;
            sum += 2.0 * w;
        }
        o = acc / sum;
    }
    if (u.matrix > 0.5) {
        let a = max(o.a, 1e-5);
        let v = vec4<f32>(o.rgb / a, o.a);
        let m = clamp(vec4<f32>(dot(u.r0, v), dot(u.r1, v), dot(u.r2, v), dot(u.r3, v)) + u.off, vec4<f32>(0.0), vec4<f32>(1.0));
        o = vec4<f32>(m.rgb * m.a, m.a);
    }
    return o;
}
";

struct Side {
    texture: wgpu::Texture,
    view: wgpu::TextureView,
    group: wgpu::BindGroup,
}

struct Scratch {
    size: (u32, u32),
    a: Side,
    b: Side,
    seen: u64,
}

struct Blur {
    pipeline: wgpu::RenderPipeline,
    layout: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
    uniforms: wgpu::Buffer,
    slot: std::cell::Cell<u64>,
    pending: std::cell::RefCell<Vec<(u64, [f32; 36])>>,
}

const BLUR_SLOTS: u64 = 1024;
const BLUR_SLOT: u64 = 256;
const BLUR_UNIFORM: u64 = 36 * 4;

impl Blur {
    /// The one-direction Gaussian blur pipeline drawing into `format` targets without blending.
    fn new(device: &wgpu::Device, format: wgpu::TextureFormat) -> Blur {
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor { label: Some("Backdrop blur"), source: wgpu::ShaderSource::Wgsl(BLUR.into()) });
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("Backdrop blur"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture { sample_type: wgpu::TextureSampleType::Float { filterable: true }, view_dimension: wgpu::TextureViewDimension::D2, multisampled: false },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Buffer { ty: wgpu::BufferBindingType::Uniform, has_dynamic_offset: true, min_binding_size: wgpu::BufferSize::new(BLUR_UNIFORM) },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });
        let pl = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor { label: Some("Backdrop blur"), bind_group_layouts: &[Some(&layout)], immediate_size: 0 });
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("Backdrop blur"),
            layout: Some(&pl),
            vertex: wgpu::VertexState { module: &module, entry_point: Some("vs"), compilation_options: Default::default(), buffers: &[] },
            fragment: Some(wgpu::FragmentState {
                module: &module,
                entry_point: Some("fs"),
                compilation_options: Default::default(),
                targets: &[Some(wgpu::ColorTargetState { format, blend: None, write_mask: wgpu::ColorWrites::ALL })],
            }),
            primitive: Default::default(),
            depth_stencil: None,
            multisample: Default::default(),
            multiview_mask: None,
            cache: None,
        });
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("Backdrop resample"),
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        let uniforms = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("Backdrop blur"),
            size: BLUR_SLOTS * BLUR_SLOT,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        Blur { pipeline, layout, sampler, uniforms, slot: std::cell::Cell::new(0), pending: Default::default() }
    }

    /// Writes through `queue` the uniforms of the passes recorded since the last flush, in one write per run of
    /// consecutive slots.
    fn flush(&self, queue: &wgpu::Queue) {
        let pending = std::mem::take(&mut *self.pending.borrow_mut());
        for run in pending.chunk_by(|a, b| b.0 == a.0 + BLUR_SLOT) {
            let mut bytes = vec![0u8; run.len() * BLUR_SLOT as usize];
            for (k, (_, u)) in run.iter().enumerate() {
                let at = k * BLUR_SLOT as usize;
                bytes[at..at + BLUR_UNIFORM as usize].copy_from_slice(bytemuck::cast_slice(u));
            }
            queue.write_buffer(&self.uniforms, run[0].0, &bytes);
        }
    }

    /// The bind group reading `view` in the blur passes, with the uniform slot chosen by each pass's dynamic offset.
    fn group(&self, device: &wgpu::Device, view: &wgpu::TextureView) -> wgpu::BindGroup {
        device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("Backdrop blur"),
            layout: &self.layout,
            entries: &[
                wgpu::BindGroupEntry { binding: 0, resource: wgpu::BindingResource::TextureView(view) },
                wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding { buffer: &self.uniforms, offset: 0, size: wgpu::BufferSize::new(BLUR_UNIFORM) }) },
                wgpu::BindGroupEntry { binding: 2, resource: wgpu::BindingResource::Sampler(&self.sampler) },
            ],
        })
    }

    /// Records into `encoder` a render pass drawing into `view`, inside the whole pixels of `area`, the blur of the
    /// texture `src` (a bind group from [`Blur::group`]) reads along `dir` with standard deviation `sigma`, reading it
    /// at the target pixel moved by `offset` (edge pixels repeated past its edges); with `resample` set to a factor, the
    /// bilinear sample of it at the target pixel moved by `offset` and multiplied by that factor instead. With `clip` (a
    /// rectangle and corner radius in `view`'s pixels), pixels outside the rounded rectangle are left as they were; with
    /// `matrix`, the 4 x 5 color matrix is applied to the unpremultiplied result. The pass's parameters take the next of
    /// `BLUR_SLOTS` uniform slots, written by the next [`Blur::flush`].
    #[allow(clippy::too_many_arguments)]
    fn pass(&self, encoder: &mut wgpu::CommandEncoder, src: &wgpu::BindGroup, view: &wgpu::TextureView, dir: [f32; 2], offset: [f32; 2], area: Rect, sigma: f32, clip: Option<(Rect, f32)>, matrix: Option<[f32; 20]>, resample: Option<f32>) {
        let m = matrix.unwrap_or([0.0; 20]);
        let (rect, radius) = clip.unwrap_or((Rect::ZERO, 0.0));
        let u: [f32; 36] = [
            dir[0], dir[1], offset[0], offset[1], sigma, matrix.is_some() as u8 as f32, radius, clip.is_some() as u8 as f32,
            rect.x0 as f32, rect.y0 as f32, rect.x1 as f32, rect.y1 as f32,
            m[0], m[1], m[2], m[3], m[5], m[6], m[7], m[8], m[10], m[11], m[12], m[13], m[15], m[16], m[17], m[18],
            m[4], m[9], m[14], m[19],
            resample.is_some() as u8 as f32, resample.unwrap_or(1.0), 0.0, 0.0,
        ];
        let slot = self.slot.get() % BLUR_SLOTS * BLUR_SLOT;
        self.slot.set(self.slot.get() + 1);
        self.pending.borrow_mut().push((slot, u));
        let mut rp = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("Backdrop blur"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment { view, depth_slice: None, resolve_target: None, ops: wgpu::Operations { load: wgpu::LoadOp::Load, store: wgpu::StoreOp::Store } })],
            depth_stencil_attachment: None,
            timestamp_writes: None,
            occlusion_query_set: None,
            multiview_mask: None,
        });
        let full = view.texture().size();
        rp.set_pipeline(&self.pipeline);
        rp.set_bind_group(0, src, &[slot as u32]);
        rp.set_viewport(0.0, 0.0, full.width as f32, full.height as f32, 0.0, 1.0);
        rp.set_scissor_rect(area.x0 as u32, area.y0 as u32, area.width() as u32, area.height() as u32);
        rp.draw(0..3, 0..1);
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

    fn shadow(kind: anyrender::BoxShadowKind, std_dev: f64) -> RenderCommand {
        RenderCommand::BoxShadow(anyrender::recording::BoxShadowCommand {
            transform: Affine::translate((10.0, 20.0)) * Affine::scale(0.5),
            box_shape: {
                let r = kurbo::Vec2::new(8.0, 8.0);
                let radii = anyrender::NonUniformRoundedRectRadii { top_left: r, top_right: r, bottom_right: r, bottom_left: r };
                anyrender::NonUniformRoundedRect::new(Rect::new(0.0, 0.0, 200.0, 100.0), radii)
            },
            offset: kurbo::Vec2::new(0.0, 20.0),
            spread: 4.0,
            std_dev,
            color: Color::from_rgba8(0, 0, 0, 128),
            kind,
        })
    }

    #[test]
    fn a_box_shadow_becomes_a_shadow_quad() {
        let list = quads(&[shadow(anyrender::BoxShadowKind::Outset, 10.0)]).expect("quads");
        assert_eq!(list.len(), 1);
        let q = &list[0];
        match &q.source {
            Source::Shadow { shadow, radius, sigma, cut } => {
                assert_eq!(*shadow, Rect::new(8.0, 28.0, 112.0, 82.0));
                assert!((radius - 6.0).abs() < 1e-4 && (sigma - 5.0).abs() < 1e-4, "{radius} {sigma}");
                let (cut, cut_radius) = cut.expect("cut");
                assert_eq!(cut, Rect::new(10.0, 20.0, 110.0, 70.0));
                assert!((cut_radius - 4.0).abs() < 1e-4);
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(q.rect, Rect::new(-7.0, 13.0, 127.0, 97.0));
        assert!((q.color[3] - 128.0 / 255.0).abs() < 1e-3);
        let unclipped = quads(&[shadow(anyrender::BoxShadowKind::OutsetUnclipped, 10.0)]).expect("quads");
        assert!(matches!(unclipped[0].source, Source::Shadow { cut: None, .. }));
        assert!(quads(&[shadow(anyrender::BoxShadowKind::Inset, 10.0)]).is_none());
    }

    #[test]
    fn a_solid_rounded_rect_becomes_a_sharp_shadow_quad() {
        let t = Affine::translate((10.0, 20.0)) * Affine::scale(0.5);
        let mut round = fill(Rect::ZERO, t);
        if let RenderCommand::Fill(f) = &mut round {
            f.shape = RoundedRect::new(0.0, 0.0, 200.0, 100.0, 14.0).to_path(0.1);
        }
        let list = quads(&[round.clone()]).expect("quads");
        assert_eq!(list.len(), 1);
        match &list[0].source {
            Source::Shadow { shadow, radius, sigma, cut: None } => {
                assert_eq!(*shadow, Rect::new(10.0, 20.0, 110.0, 70.0));
                assert!((radius - 7.0).abs() < 1e-3 && *sigma == 0.0, "{radius} {sigma}");
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(list[0].rect, Rect::new(10.0, 20.0, 110.0, 70.0));
        if let RenderCommand::Fill(f) = &mut round {
            f.shape = RoundedRect::new(0.0, 0.0, 200.0, 100.0, (14.0, 0.0, 14.0, 0.0)).to_path(0.1);
        }
        assert!(quads(&[round]).is_none());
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
    #[test]
    fn a_cut_keeps_the_clips_open_around_its_glass() {
        let area = Rect::new(0.0, 0.0, 200.0, 100.0);
        let mut clip = kurbo::BezPath::new();
        clip.extend(Rect::new(0.0, 0.0, 50.0, 50.0).path_elements(0.1));
        let commands = vec![
            RenderCommand::PushClipLayer(anyrender::recording::ClipCommand { fill: Fill::NonZero, transform: Affine::translate((5.0, 0.0)), clip }),
            layer(Rect::new(10.0, 10.0, 100.0, 100.0).to_path(0.1), Affine::IDENTITY, Filter::single(FilterEffect::blur(4.0), area)),
            RenderCommand::PopLayer,
            RenderCommand::PopLayer,
        ];
        let (parts, cuts) = cut(&commands);
        assert_eq!(parts.len(), 2);
        assert_eq!(cuts[0].within, Some(Rect::new(5.0, 0.0, 55.0, 50.0)));
        let (_, alone) = cut(&commands[1..3]);
        assert_eq!(alone[0].within, None);
    }
}
