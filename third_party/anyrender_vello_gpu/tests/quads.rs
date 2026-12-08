#![cfg(not(target_arch = "wasm32"))]

use anyrender::recording::{RenderCommand, Scene as Recording};
use anyrender::{AntiAliasing, Paint, PaintScene, ResourceId};
use anyrender_vello_gpu::quads::{QuadRenderer, quads};
use anyrender_vello_gpu::{ExternalTextures, ImageCache, ImageManager, VelloGpuScenePainter};
use kurbo::{Affine, Rect, RoundedRect};
use peniko::{Blob, Color, Fill, ImageAlphaType, ImageBrush, ImageData, ImageFormat, ImageQuality, ImageSampler};
use vello_gpu::{RenderOptions, RenderSize, RenderTarget, RenderTargetConfig, Renderer, Scene};
use wgpu_context::{BufferRenderer, BufferRendererConfig, DeviceHandle};

const SIZE: u32 = 128;

/// A 16 × 16 premultiplied image: a red-to-blue ramp across, half transparent in its bottom half.
fn ramp() -> ImageData {
    let mut data = Vec::with_capacity(16 * 16 * 4);
    for y in 0..16u32 {
        for x in 0..16u32 {
            let a = if y < 8 { 255 } else { 128 };
            let r = (255 - x * 16) * a / 255;
            let b = (x * 16) * a / 255;
            data.extend([r as u8, (40 * a / 255) as u8, b as u8, a as u8]);
        }
    }
    ImageData {
        data: Blob::new(std::sync::Arc::new(data)),
        format: ImageFormat::Rgba8,
        alpha_type: ImageAlphaType::AlphaPremultiplied,
        width: 16,
        height: 16,
    }
}

/// Records a scene the quad renderer can draw: a clip with fractional edges around a translucent fractional rectangle,
/// the ramp drawn twice as big at a fractional place with bilinear sampling, and the resource `id` drawn at its own
/// scale with nearest sampling.
fn scene(image: &ImageData, id: ResourceId) -> Recording {
    let mut rec = Recording::new();
    rec.push_clip_layer(Fill::NonZero, Affine::IDENTITY, &Rect::new(5.5, 4.25, 120.5, 118.75));
    rec.fill(Fill::NonZero, Affine::IDENTITY, Color::from_rgba8(20, 160, 90, 200), None, &Rect::new(10.3, 12.7, 50.6, 40.2), AntiAliasing::Enabled);
    rec.draw_image(
        ImageBrush { image, sampler: ImageSampler::new().with_quality(ImageQuality::Medium) },
        Affine::translate((60.25, 20.5)) * Affine::scale(2.0),
    );
    let brush = peniko::ImageBrush { image: id, sampler: ImageSampler::new().with_quality(ImageQuality::Low) };
    rec.fill(Fill::NonZero, Affine::translate((40.0, 70.0)), Paint::Resource(brush), None, &Rect::new(0.0, 0.0, 30.0, 24.0), AntiAliasing::Enabled);
    rec.pop_layer();
    rec
}

#[test]
fn quads_take_rectangles_and_refuse_the_rest() {
    let image = ramp();
    let list = quads(&scene(&image, ResourceId::new()).commands).unwrap();
    assert_eq!(list.len(), 3);
    assert_eq!(list[0].rect, Rect::new(10.3, 12.7, 50.6, 40.2));
    assert_eq!(list[1].rect, Rect::new(60.25, 20.5, 92.25, 52.5));
    let mut round = Recording::new();
    round.fill(Fill::NonZero, Affine::IDENTITY, Color::WHITE, None, &RoundedRect::new(0.0, 0.0, 10.0, 10.0, 3.0), AntiAliasing::Enabled);
    assert!(quads(&round.commands).is_none());
    let mut turned = Recording::new();
    turned.fill(Fill::NonZero, Affine::rotate(0.3), Color::WHITE, None, &Rect::new(0.0, 0.0, 10.0, 10.0), AntiAliasing::Enabled);
    assert!(quads(&turned.commands).is_none());
    assert!(quads(&[RenderCommand::PopLayer]).is_none());
}

#[test]
fn quads_match_vello() {
    let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
        backends: if cfg!(windows) { wgpu::Backends::DX12 } else { wgpu::Backends::default() },
        flags: wgpu::InstanceFlags::default(),
        backend_options: wgpu::BackendOptions::default(),
        memory_budget_thresholds: wgpu::MemoryBudgetThresholds::default(),
        display: None,
    });
    let Ok(handle) = pollster::block_on(DeviceHandle::new_from_compatible_surface(instance, None, None, None)) else {
        eprintln!("Skipping GPU quads test: no adapter/device available");
        return;
    };
    let format = wgpu::TextureFormat::Rgba8Unorm;
    let (mut renderer, mut resources) =
        Renderer::new(&handle.device, &handle.queue, &RenderTargetConfig { format, width: SIZE as u16, height: SIZE as u16 });
    let depth = renderer.create_depth_texture_view(&RenderSize { width: SIZE as u16, height: SIZE as u16 });
    let (mut cache, mut textures) = (ImageCache::default(), ExternalTextures::default());
    let target = || {
        BufferRenderer::new(
            BufferRendererConfig {
                width: SIZE,
                height: SIZE,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
            },
            handle.clone(),
            0,
        )
    };
    let mut vello = |rec: &Recording, textures: &mut ExternalTextures| {
        let out = target();
        let mut scene = Scene::new(SIZE as u16, SIZE as u16);
        let mut painter = VelloGpuScenePainter::new(
            &mut scene,
            ImageManager::new(&mut resources, &handle.device, &handle.queue, &mut cache, textures),
            &handle,
        );
        rec.replay(&mut painter, Affine::IDENTITY);
        drop(painter);
        let mut encoder = handle.device.create_command_encoder(&Default::default());
        renderer
            .render(
                &scene,
                &mut resources,
                &mut encoder,
                RenderTarget { view: &out.target_texture_view(), depth_view: Some(&depth) },
                textures.bindings(),
                RenderOptions::default(),
            )
            .unwrap();
        handle.queue.submit([encoder.finish()]);
        out
    };
    let mut source = Recording::new();
    for (k, color) in [Color::from_rgb8(200, 30, 30), Color::from_rgb8(30, 30, 200)].into_iter().enumerate() {
        source.fill(Fill::NonZero, Affine::IDENTITY, color, None, &Rect::new(0.0, k as f64 * 12.0, 30.0, k as f64 * 12.0 + 12.0), AntiAliasing::Enabled);
    }
    let resource = vello(&source, &mut textures);
    let id = ResourceId::new();
    textures.insert(id, resource.target_texture_view());
    let image = ramp();
    let rec = scene(&image, id);
    let expected = vello(&rec, &mut textures);
    let got = target();
    let mut quad_renderer = QuadRenderer::new(&handle.device, &handle.queue, format);
    let mut encoder = handle.device.create_command_encoder(&Default::default());
    quad_renderer.draw(
        &handle.device,
        &handle.queue,
        &mut encoder,
        &got.target_texture_view(),
        (SIZE, SIZE),
        Some([0.0; 4]),
        &quads(&rec.commands).unwrap(),
        textures.views(),
    );
    handle.queue.submit([encoder.finish()]);
    let pixels = |t: &BufferRenderer| {
        let mut out = vec![0; (SIZE * SIZE * 4) as usize];
        t.copy_texture_to_buffer(&mut out);
        out
    };
    let (want, have) = (pixels(&expected), pixels(&got));
    let worst = want.iter().zip(&have).map(|(a, b)| a.abs_diff(*b)).max().unwrap();
    let drawn = want.chunks_exact(4).filter(|p| p[3] != 0).count();
    eprintln!("quads vs Vello: worst channel difference {worst}, {drawn} drawn pixels");
    assert!(drawn > 2000, "the scene drew almost nothing");
    assert!(worst <= 2, "quads differ from Vello by {worst}");
}

/// Draws, into a 64 × 32 target, black over x < 32 and white over x ≥ 32, then a backdrop step over (16, 0, 48, 32)
/// with standard deviation 3 and corner radius `radius`, and returns the target's RGBA pixels, or `None` without an
/// adapter.
fn backdrop(radius: f32) -> Option<Vec<u8>> {
    backdrop_at(radius, 3.0, 64)
}

fn backdrop_at(radius: f32, sigma: f32, w: u32) -> Option<Vec<u8>> {
    use anyrender_vello_gpu::quads::{Quad, Source};
    let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
        backends: if cfg!(windows) { wgpu::Backends::DX12 } else { wgpu::Backends::default() },
        flags: wgpu::InstanceFlags::default(),
        backend_options: wgpu::BackendOptions::default(),
        memory_budget_thresholds: wgpu::MemoryBudgetThresholds::default(),
        display: None,
    });
    let handle = pollster::block_on(DeviceHandle::new_from_compatible_surface(instance, None, None, None)).ok()?;
    let h = 32u32;
    let (half, quarter) = (w as f64 / 2.0, w as f64 / 4.0);
    let target = BufferRenderer::new(
        BufferRendererConfig { width: w, height: h, usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING },
        handle.clone(),
        0,
    );
    let solid = |rect: Rect, v: f32| Quad { source: Source::Solid, nearest: false, rect, uv: Affine::IDENTITY, color: [v, v, v, 1.0] };
    let list = vec![
        solid(Rect::new(0.0, 0.0, half, 32.0), 0.0),
        solid(Rect::new(half, 0.0, w as f64, 32.0), 1.0),
        Quad { source: Source::Backdrop { sigma, radius, matrix: None }, nearest: false, rect: Rect::new(quarter, 0.0, half + quarter, 32.0), uv: Affine::IDENTITY, color: [0.0; 4] },
    ];
    let mut quad_renderer = QuadRenderer::new(&handle.device, &handle.queue, wgpu::TextureFormat::Rgba8Unorm);
    let mut encoder = handle.device.create_command_encoder(&Default::default());
    let textures = ExternalTextures::default();
    quad_renderer.draw(&handle.device, &handle.queue, &mut encoder, &target.target_texture_view(), (w, h), Some([0.0; 4]), &list, textures.views());
    handle.queue.submit([encoder.finish()]);
    let mut out = vec![0; (w * h * 4) as usize];
    target.copy_texture_to_buffer(&mut out);
    Some(out)
}

#[test]
fn backdrop_blurs_what_is_under_the_clip() {
    let Some(px) = backdrop(0.0) else {
        eprintln!("Skipping GPU backdrop test: no adapter/device available");
        return;
    };
    let at = |x: u32, y: u32| px[((y * 64 + x) * 4) as usize];
    let sigma = 3.0f64;
    let reach = (sigma * 3.0).ceil() as i32;
    for x in 0..64u32 {
        let want = if (16..48).contains(&x) {
            let (mut acc, mut sum) = (0.0, 0.0);
            for k in -reach..=reach {
                let wgt = (-(k * k) as f64 / (2.0 * sigma * sigma)).exp();
                acc += wgt * if (x as i32 + k) < 32 { 0.0 } else { 255.0 };
                sum += wgt;
            }
            acc / sum
        } else if x < 32 {
            0.0
        } else {
            255.0
        };
        let got = at(x, 16) as f64;
        assert!((got - want).abs() <= 2.0, "x={x}: got {got}, want {want:.1}");
        assert_eq!(px[((16 * 64 + x) * 4 + 3) as usize], 255);
    }
}

#[test]
fn a_rounded_backdrop_leaves_its_corners_alone() {
    let Some(px) = backdrop(8.0) else {
        eprintln!("Skipping GPU backdrop test: no adapter/device available");
        return;
    };
    let at = |x: u32, y: u32| px[((y * 64 + x) * 4) as usize];
    assert_eq!(at(16, 0), 0);
    assert_eq!(at(47, 31), 255);
    assert!(at(31, 16) > 60 && at(31, 16) < 195, "{}", at(31, 16));
}

#[test]
fn a_wide_backdrop_matches_the_gaussian() {
    let (w, sigma) = (256u32, 12.0f64);
    let Some(px) = backdrop_at(0.0, sigma as f32, w) else {
        eprintln!("Skipping GPU backdrop test: no adapter/device available");
        return;
    };
    let reach = (sigma * 3.0).ceil() as i32;
    for x in 64..192u32 {
        let (mut acc, mut sum) = (0.0, 0.0);
        for k in -reach..=reach {
            let wgt = (-(k * k) as f64 / (2.0 * sigma * sigma)).exp();
            acc += wgt * if (x as i32 + k) < 128 { 0.0 } else { 255.0 };
            sum += wgt;
        }
        let want = acc / sum;
        for y in [0u32, 16, 31] {
            let got = px[((y * w + x) * 4) as usize] as f64;
            assert!((got - want).abs() <= 4.0, "x={x} y={y}: got {got}, want {want:.1}");
        }
    }
}
