#![cfg(not(target_arch = "wasm32"))]

use anyrender::recording::{RenderCommand, Scene as Recording};
use anyrender::{AntiAliasing, BoxShadowKind, NonUniformRoundedRect, NonUniformRoundedRectRadii, Paint, PaintScene, ResourceId};
use anyrender_vello_gpu::stamp::{Shelf, atlas_transform, bounds, linear, merge_layers, normalize, screen_transform};
use anyrender_vello_gpu::{ExternalTextures, ImageCache, ImageManager, VelloGpuScenePainter};
use kurbo::{Affine, Point, Rect, Vec2};
use peniko::{Blob, Color, Fill, FontData};
use vello_gpu::{RenderOptions, RenderSize, RenderTarget, RenderTargetConfig, Renderer, Scene};
use wgpu_context::{BufferRenderer, BufferRendererConfig, DeviceHandle};

const SIZE: u32 = 128;

/// Records a card (a shadowed rounded box, a stroke and two glyphs of the system's Arial, when it has one) under `at`, in
/// `fill` color.
fn card(at: Affine, fill: Color) -> Recording {
    static FONT: std::sync::OnceLock<FontData> = std::sync::OnceLock::new();
    let font = FONT.get_or_init(|| {
        FontData::new(Blob::new(std::sync::Arc::new(std::fs::read("C:/Windows/Fonts/arial.ttf").unwrap_or_default())), 0)
    });
    let mut rec = Recording::new();
    let t = at;
    let rect = Rect::new(0.0, 0.0, 60.0, 36.0);
    rec.draw_box_shadow(
        t,
        &NonUniformRoundedRect::new(
            rect,
            NonUniformRoundedRectRadii {
                top_left: Vec2::new(6.0, 6.0),
                top_right: Vec2::new(6.0, 6.0),
                bottom_right: Vec2::new(6.0, 6.0),
                bottom_left: Vec2::new(6.0, 6.0),
            },
        ),
        Vec2::new(0.0, 2.0),
        0.0,
        3.0,
        Color::from_rgba8(0, 0, 0, 90),
        BoxShadowKind::Outset,
    );
    rec.fill(Fill::NonZero, t, fill, None, &rect, AntiAliasing::Enabled);
    rec.stroke(&kurbo::Stroke::new(1.5), t, Color::BLACK, None, &rect, AntiAliasing::Enabled);
    rec.draw_glyphs(
        font,
        20.0,
        false,
        &[],
        Vec2::ZERO,
        Fill::NonZero,
        Color::BLACK,
        1.0,
        t,
        None,
        [anyrender::Glyph { id: 36, x: 8.0, y: 26.0 }, anyrender::Glyph { id: 37, x: 22.0, y: 26.0 }].into_iter(),
        AntiAliasing::Enabled,
    );
    rec
}

#[test]
fn normalize_ignores_translation() {
    let (a_at, a) = normalize(&card(Affine::translate((10.0, 20.0)), Color::WHITE).commands).unwrap();
    let (b_at, b) = normalize(&card(Affine::translate((137.5, 4.0)), Color::WHITE).commands).unwrap();
    let (c_at, c) = normalize(&card(Affine::translate((3.3, 7.1)) * Affine::scale(0.0719), Color::WHITE).commands).unwrap();
    assert_eq!(a_at, Affine::translate((10.0, 20.0)));
    assert_eq!(b_at, Affine::translate((137.5, 4.0)));
    assert_eq!(c_at, Affine::translate((3.3, 7.1)) * Affine::scale(0.0719));
    assert_eq!(a, b);
    assert_eq!(a, c);
}

#[test]
fn normalize_detects_change() {
    let (_, a) = normalize(&card(Affine::translate((10.0, 20.0)), Color::WHITE).commands).unwrap();
    let (_, b) = normalize(&card(Affine::translate((10.0, 20.0)), Color::from_rgb8(250, 250, 250)).commands).unwrap();
    assert_ne!(a, b);
    assert!(normalize(&[RenderCommand::PopLayer]).is_none());
}

#[test]
fn merge_layers_keeps_reopened_layers_open() {
    let clip = |x: f64| {
        let mut rec = Recording::new();
        rec.push_clip_layer(Fill::NonZero, Affine::translate((x, 0.0)), &Rect::new(0.0, 0.0, 10.0, 10.0));
        rec.commands.remove(0)
    };
    let dot = card(Affine::IDENTITY, Color::WHITE).commands.remove(1);
    let (a, b, c) = (clip(0.0), clip(1.0), clip(2.0));
    let pop = || RenderCommand::PopLayer;
    let input = vec![
        a.clone(), b.clone(), dot.clone(), pop(), pop(),
        a.clone(), b.clone(), dot.clone(), pop(), pop(),
        a.clone(), c.clone(), dot.clone(), pop(), pop(),
    ];
    let expected = vec![a, b, dot.clone(), dot.clone(), pop(), c, dot, pop(), pop()];
    assert_eq!(merge_layers(input), expected);
}

#[test]
fn shelf_places_and_refuses() {
    let mut shelf = Shelf::new(100, 100);
    assert_eq!(shelf.place(60, 40), Some((0, 0)));
    assert_eq!(shelf.place(50, 40), Some((0, 40)));
    assert_eq!(shelf.place(200, 10), None);
    assert_eq!(shelf.place(40, 30), Some((50, 40)));
    assert_eq!(shelf.place(20, 30), None);
}

struct Gpu {
    handle: DeviceHandle,
    renderer: Renderer,
    resources: vello_gpu::Resources,
    depth: wgpu::TextureView,
    cache: ImageCache,
    textures: ExternalTextures,
}

impl Gpu {
    /// Rasterizes what `draw` paints into a new `SIZE` × `SIZE` target over transparency and returns the target.
    fn draw(&mut self, draw: impl FnOnce(&mut VelloGpuScenePainter<'_>)) -> BufferRenderer {
        let target = BufferRenderer::new(
            BufferRendererConfig {
                width: SIZE,
                height: SIZE,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
            },
            self.handle.clone(),
            0,
        );
        let mut scene = Scene::new(SIZE as u16, SIZE as u16);
        let mut painter = VelloGpuScenePainter::new(
            &mut scene,
            ImageManager::new(
                &mut self.resources,
                &self.handle.device,
                &self.handle.queue,
                &mut self.cache,
                &mut self.textures,
            ),
            &self.handle,
        )
        .with_glyph_caching(true);
        draw(&mut painter);
        drop(painter);
        let mut encoder = self.handle.device.create_command_encoder(&Default::default());
        self.renderer
            .render(
                &scene,
                &mut self.resources,
                &mut encoder,
                RenderTarget { view: &target.target_texture_view(), depth_view: Some(&self.depth) },
                self.textures.bindings(),
                RenderOptions::default(),
            )
            .unwrap();
        self.handle.queue.submit([encoder.finish()]);
        target
    }
}

/// The RGBA pixels of `target`.
fn pixels(target: &BufferRenderer) -> Vec<u8> {
    let mut out = vec![0; (SIZE * SIZE * 4) as usize];
    target.copy_texture_to_buffer(&mut out);
    out
}

#[test]
fn stamp_matches_direct_draw() {
    let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
        backends: if cfg!(windows) { wgpu::Backends::DX12 } else { wgpu::Backends::default() },
        flags: wgpu::InstanceFlags::default(),
        backend_options: wgpu::BackendOptions::default(),
        memory_budget_thresholds: wgpu::MemoryBudgetThresholds::default(),
        display: None,
    });
    let Ok(handle) = pollster::block_on(DeviceHandle::new_from_compatible_surface(instance, None, None, None)) else {
        eprintln!("Skipping GPU stamp test: no adapter/device available");
        return;
    };
    let (renderer, resources) = Renderer::new(
        &handle.device,
        &handle.queue,
        &RenderTargetConfig { format: wgpu::TextureFormat::Rgba8Unorm, width: SIZE as u16, height: SIZE as u16 },
    );
    let depth = renderer.create_depth_texture_view(&RenderSize { width: SIZE as u16, height: SIZE as u16 });
    let mut gpu = Gpu { handle, renderer, resources, depth, cache: ImageCache::default(), textures: ExternalTextures::default() };
    for (stamped, now) in [
        (Affine::translate((20.0, 30.0)), Affine::translate((41.0, 57.0))),
        (Affine::translate((20.5, 30.25)), Affine::translate((47.5, 61.25))),
        (Affine::translate((4.5, 6.25)) * Affine::scale(1.25), Affine::translate((14.5, 9.25)) * Affine::scale(1.25)),
    ] {
        let (origin, commands) = normalize(&card(stamped, Color::WHITE).commands).unwrap();
        let b = bounds(&commands, linear(origin)).unwrap();
        let slot = Point::new(3.0, 5.0);
        let into = atlas_transform(origin, b, slot);
        let atlas = gpu.draw(|p| Recording { commands: commands.clone(), ..Recording::new() }.replay(p, into));
        let id = ResourceId::new();
        gpu.textures.insert(id, atlas.target_texture_view());
        let onto = screen_transform(origin, now, b, slot);
        let brush = peniko::ImageBrush {
            image: id,
            sampler: peniko::ImageSampler::new().with_quality(peniko::ImageQuality::Low),
        };
        let slot_rect = Rect::from_origin_size(slot, b.size());
        let stamp = pixels(&gpu.draw(|p| p.fill(Fill::NonZero, onto, Paint::Resource(brush), None, &slot_rect, AntiAliasing::Enabled)));
        let direct = pixels(&gpu.draw(|p| card(now, Color::WHITE).replay(p, Affine::IDENTITY)));
        let worst = stamp.iter().zip(&direct).map(|(a, b)| a.abs_diff(*b)).max().unwrap();
        let drawn = direct.chunks_exact(4).filter(|p| p[3] != 0).count();
        eprintln!("stamped at {stamped:?}, drawn at {now:?}: worst channel difference {worst}, {drawn} drawn pixels");
        assert!(drawn > 500, "the card drew almost nothing");
        assert!(worst <= 1, "stamp differs from the direct drawing by {worst}");
    }
    let (origin, commands) = normalize(&card(Affine::translate((20.0, 30.0)), Color::WHITE).commands).unwrap();
    let b = bounds(&commands, linear(origin)).unwrap();
    let now = Affine::translate((10.0, 12.0)) * Affine::scale(1.25);
    let onto = screen_transform(origin, now, b, Point::ORIGIN);
    let at = atlas_transform(origin, b, Point::ORIGIN);
    for p in [Point::new(0.0, 0.0), Point::new(60.0, 36.0), Point::new(8.0, 26.0)] {
        let screen = onto * (at * p);
        let expected = now * p;
        assert!((screen - expected).hypot() < 1e-9, "{p:?}: {screen:?} instead of {expected:?}");
    }
}
