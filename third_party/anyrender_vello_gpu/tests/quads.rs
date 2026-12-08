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
            data.extend([r as u8, 40 * a as u8 / 255, b as u8, a as u8]);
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
