use anyrender::recording::RenderCommand;
use anyrender::{
    AntiAliasing, PaintScene, RegisterResourceErrorKind, RenderContext, ResourceId, WindowHandle,
    WindowRenderer,
};
use debug_timer::debug_timer;
use futures_channel::oneshot;
use peniko::Color;
use std::future::Future;
use std::sync::Arc;
use vello_common::reexports::gpu::RectU16;
use vello_gpu::{
    ClearSettings, TargetInit, RenderOptions, RenderSize, RenderTarget, RenderTargetConfig, Renderer as VelloGpuRenderer,
    Resources, Scene as VelloGpuScene,
};
use wgpu::{
    CommandEncoderDescriptor, CompositeAlphaMode, Features, PresentMode, Texture, TextureFormat,
    TextureView, TextureViewDescriptor,
};
use wgpu_context::{DeviceHandle, SurfaceRenderer, SurfaceRendererConfiguration, WGPUContext};

use super::scene::{ExternalTextures, ImageManager, VelloGpuScenePainter};
use crate::common::{ImageCache, VelloGpuRendererOptions};

/// Drive the wgpu init future. On wasm32 we spawn it onto the JS microtask
/// queue (blocking is not allowed). On native we drive it inline with
/// `pollster::block_on` — there's no ambient async runtime to spawn onto, and
/// `on_ready` then fires before `resume` returns.
#[cfg(target_arch = "wasm32")]
fn spawn_init<F: Future<Output = ()> + 'static>(f: F) {
    wasm_bindgen_futures::spawn_local(f);
}

#[cfg(not(target_arch = "wasm32"))]
fn spawn_init<F: Future<Output = ()>>(f: F) {
    pollster::block_on(f);
}

struct ActiveRenderState {
    renderer: VelloGpuRenderer,
    resources: Resources,
    depth_texture_view: TextureView,
    texture_bindings: ExternalTextures,
    render_surface: SurfaceRenderer<'static>,
    ui_cache: Option<UiCache>,
    stamps: StampCache,
    quads: Option<super::quads::QuadRenderer>,
}

#[derive(Default)]
struct StampCache {
    size: (u32, u32),
    atlas: Option<(TextureView, ResourceId)>,
    shelf: Option<super::stamp::Shelf>,
    slots: Vec<Option<StampSlot>>,
}

struct StampSlot {
    commands: Vec<RenderCommand>,
    origin: kurbo::Affine,
    last: kurbo::Affine,
    bounds: Option<kurbo::Rect>,
    area: Option<kurbo::Rect>,
    fresh: bool,
    changes: u8,
}

struct UiCache {
    size: (u32, u32),
    layers: Vec<Option<(TextureView, ResourceId, Vec<kurbo::Rect>)>>,
    spare: Vec<TextureView>,
}

/// Result of a successful asynchronous resume; both the active state and the
/// `WGPUContext` are returned so the renderer can reclaim the context.
struct InitOutput {
    active: ActiveRenderState,
}

#[allow(clippy::large_enum_variant)]
enum RenderState {
    Suspended,
    Pending {
        receiver: oneshot::Receiver<InitOutput>,
    },
    Active(ActiveRenderState),
}

pub struct VelloGpuWindowRenderer {
    // The fields MUST be in this order, so that the surface is dropped before the window
    // Window is cached even when suspended so that it can be reused when the app is resumed after being suspended
    render_state: RenderState,
    window_handle: Option<Arc<dyn WindowHandle>>,

    wgpu_context: WGPUContext,
    scene: VelloGpuScene,
    config: VelloGpuRendererOptions,
    cached_images: ImageCache,
}
impl VelloGpuWindowRenderer {
    #[allow(clippy::new_without_default)]
    pub fn new() -> Self {
        Self::with_options(VelloGpuRendererOptions::default())
    }

    pub fn with_options(config: impl Into<VelloGpuRendererOptions>) -> Self {
        let config = config.into();
        let render_settings = config.render_settings.clone();
        let wgpu_context = build_wgpu_context(&config);
        Self {
            render_state: RenderState::Suspended,
            config,
            wgpu_context,
            window_handle: None,
            scene: VelloGpuScene::new_with(0, 0, render_settings.level()),
            cached_images: ImageCache::default(),
        }
    }

    pub fn current_device_handle(&self) -> Option<&DeviceHandle> {
        match &self.render_state {
            RenderState::Active(active) => Some(&active.render_surface.device_handle),
            _ => None,
        }
    }
}

fn build_wgpu_context(config: &VelloGpuRendererOptions) -> WGPUContext {
    let features =
        config.features.unwrap_or_default() | Features::CLEAR_TEXTURE | Features::PIPELINE_CACHE;
    WGPUContext::with_features_and_limits(Some(features), config.limits.clone())
}

// TODO: Make configurable?
#[cfg(target_os = "android")]
const DEFAULT_TEXTURE_FORMAT: TextureFormat = TextureFormat::Rgba8Unorm;
#[cfg(not(target_os = "android"))]
const DEFAULT_TEXTURE_FORMAT: TextureFormat = TextureFormat::Bgra8Unorm;

impl RenderContext for VelloGpuWindowRenderer {
    fn renderer_specific_context(&self) -> Option<Box<dyn std::any::Any>> {
        match &self.render_state {
            RenderState::Active(state) => {
                Some(Box::new(state.render_surface.device_handle.clone()) as _)
            }
            RenderState::Suspended => None,
            RenderState::Pending { .. } => None,
        }
    }

    fn try_register_custom_resource(
        &mut self,
        resource: Box<dyn std::any::Any>,
    ) -> Result<anyrender::ResourceId, anyrender::RegisterResourceError> {
        let RenderState::Active(state) = &mut self.render_state else {
            return Err(RegisterResourceErrorKind::Other.into());
        };

        // Try to downcast as Texture
        match resource.downcast::<Texture>() {
            Ok(texture) => {
                let id = ResourceId::new();
                let texture_view = texture.create_view(&TextureViewDescriptor::default());
                state.texture_bindings.insert(id, texture_view);
                Ok(id)
            }
            Err(resource) => {
                // Else try to downcast as TextureView
                if let Ok(texture_view) = resource.downcast::<TextureView>() {
                    let id = ResourceId::new();
                    state.texture_bindings.insert(id, *texture_view);
                    Ok(id)
                }
                // Else return error
                else {
                    Err(anyrender::RegisterResourceErrorKind::UnsupportedResourceKind.into())
                }
            }
        }
    }

    fn unregister_resource(&mut self, resource_id: ResourceId) {
        let RenderState::Active(state) = &mut self.render_state else {
            return;
        };
        state.texture_bindings.remove(resource_id);
    }
}

impl WindowRenderer for VelloGpuWindowRenderer {
    type ScenePainter<'a>
        = VelloGpuScenePainter<'a>
    where
        Self: 'a;

    fn is_active(&self) -> bool {
        matches!(self.render_state, RenderState::Active { .. })
    }

    fn is_pending(&self) -> bool {
        matches!(self.render_state, RenderState::Pending { .. })
    }

    fn resume<F: FnOnce() + 'static>(
        &mut self,
        window_handle: Arc<dyn WindowHandle>,
        width: u32,
        height: u32,
        on_ready: F,
    ) {
        // Each `resume` must be preceded by `suspend` (or be the first call after
        // construction). Calling while `Pending` or `Active` is a state-machine bug
        // in the embedder: it would orphan the in-flight init's `WGPUContext` and
        // pay for a fresh adapter+device init on the fallback path below.
        if !matches!(self.render_state, RenderState::Suspended) {
            // #[cfg(feature = "tracing")]
            // tracing::warn!("WindowRenderer::resume called from non-Suspended state");
            return;
        }

        let (sender, receiver) = oneshot::channel();
        self.render_state = RenderState::Pending { receiver };
        self.window_handle = Some(window_handle.clone());

        // Reset the scene to the new dimensions before init kicks off, so callers that
        // query scene size (e.g. `set_size`) see consistent state.
        let render_settings = self.config.render_settings.clone();
        self.scene = VelloGpuScene::new_with(width as u16, height as u16, render_settings.level());

        let surface = self
            .wgpu_context
            .create_surface(window_handle)
            .expect("Error creating surface");
        let instance = self.wgpu_context.instance.clone();
        let extra_features = self.wgpu_context.extra_features();
        let override_limits = self.wgpu_context.override_limits();
        let mut composite_alpha_mode = match self.config.composite_alpha_mode {
            anyrender::CompositeAlphaMode::Auto => CompositeAlphaMode::Auto,
            anyrender::CompositeAlphaMode::Opaque => CompositeAlphaMode::Opaque,
            anyrender::CompositeAlphaMode::Transparent => {
                #[cfg(target_vendor = "apple")]
                {
                    // wgpu is lying in apple's case it uses PreMultiplied in reality
                    // (do not modify shaders for PostMultiplied)
                    CompositeAlphaMode::PostMultiplied
                }
                #[cfg(not(target_vendor = "apple"))]
                {
                    CompositeAlphaMode::PreMultiplied
                }
            }
        };
        let desired_maximum_frame_latency = self.config.desired_maximum_frame_latency;
        let existing_device_handle = self
            .wgpu_context
            .find_compatible_device_handle(Some(&surface));

        spawn_init(async move {
            let device_handle = match existing_device_handle {
                Some(device_handle) => device_handle,
                None => DeviceHandle::new_from_compatible_surface(
                    instance,
                    Some(&surface),
                    extra_features,
                    override_limits,
                )
                .await
                .expect("Error creating DeviceHandle"),
            };

            let adapter = &device_handle.adapter;
            let caps = surface.get_capabilities(adapter);
            let copy_src = caps.usages & wgpu::TextureUsages::COPY_SRC;
            let mut alpha_modes = caps.alpha_modes;

            if !alpha_modes.contains(&composite_alpha_mode) {
                alpha_modes.sort_unstable_by(
                    |first: &CompositeAlphaMode, second: &CompositeAlphaMode| {
                        let first_num = match *first {
                            CompositeAlphaMode::PreMultiplied => 0,
                            CompositeAlphaMode::PostMultiplied => 1,
                            CompositeAlphaMode::Opaque
                            | CompositeAlphaMode::Inherit
                            | CompositeAlphaMode::Auto => 2,
                        };
                        let second_num = match *second {
                            CompositeAlphaMode::PreMultiplied => 0,
                            CompositeAlphaMode::PostMultiplied => 1,
                            CompositeAlphaMode::Opaque
                            | CompositeAlphaMode::Inherit
                            | CompositeAlphaMode::Auto => 2,
                        };
                        first_num.cmp(&second_num)
                    },
                );
                composite_alpha_mode = alpha_modes
                    .first()
                    .copied()
                    .expect("Surface didn't report any alpha modes");
            }

            // Vello GPU emits premultiplied alpha and renders directly into
            // its target. That matches a `PreMultiplied` surface (and Opaque
            // ignores alpha), so those render straight to the surface. Only
            // `PostMultiplied` (straight alpha) needs conversion, which routes
            // through an intermediate texture (using the renderer's target
            // format) that is un-premultiplied while blitting to the surface.
            #[cfg(not(target_vendor = "apple"))]
            let intermediate_texture = (composite_alpha_mode == CompositeAlphaMode::PostMultiplied)
                .then(|| {
                    use wgpu::TextureUsages;
                    use wgpu_context::{AlphaConversion, TextureConfiguration};
                    TextureConfiguration {
                        usage: TextureUsages::RENDER_ATTACHMENT | TextureUsages::TEXTURE_BINDING | TextureUsages::COPY_SRC,
                        format: DEFAULT_TEXTURE_FORMAT,
                        alpha_conversion: Some(AlphaConversion::Unpremultiply),
                    }
                });

            // Apple is almost guaranteed to be premultiplied
            // TODO: Remove below once gfx-rs/wgpu#9896 gets fixed
            #[cfg(target_vendor = "apple")]
            let intermediate_texture = None;

            let render_surface = SurfaceRenderer::new(
                surface,
                SurfaceRendererConfiguration {
                    usage: wgpu::TextureUsages::RENDER_ATTACHMENT | copy_src,
                    formats: vec![DEFAULT_TEXTURE_FORMAT],
                    width,
                    height,
                    present_mode: present_mode_from_env(),
                    desired_maximum_frame_latency,
                    alpha_mode: composite_alpha_mode,
                    view_formats: vec![],
                },
                intermediate_texture,
                device_handle,
            )
            .expect("Error creating SurfaceRenderer");

            let (renderer, resources) = VelloGpuRenderer::new_with(
                render_surface.device(),
                render_surface.queue(),
                &RenderTargetConfig {
                    format: DEFAULT_TEXTURE_FORMAT,
                    width: width as u16,
                    height: height as u16,
                },
                render_settings,
            );
            let depth_texture_view = renderer.create_depth_texture_view(&RenderSize {
                width: width as u16,
                height: height as u16,
            });

            let _ = sender.send(InitOutput {
                active: ActiveRenderState {
                    renderer,
                    resources,
                    depth_texture_view,
                    render_surface,
                    texture_bindings: ExternalTextures::default(),
                    ui_cache: None,
                    stamps: StampCache::default(),
                    quads: None,
                },
            });
            on_ready();
        });
    }

    fn complete_resume(&mut self) -> bool {
        match &mut self.render_state {
            RenderState::Active { .. } => true,
            RenderState::Suspended => false,
            RenderState::Pending { receiver } => match receiver.try_recv() {
                Ok(Some(InitOutput { active })) => {
                    self.cached_images.clear();
                    let max = active
                        .render_surface
                        .device()
                        .limits()
                        .max_texture_dimension_2d
                        .min(u16::MAX as u32) as u16;
                    self.cached_images.set_max_image_size((max, max));
                    let device_handle = active.render_surface.device_handle.clone();
                    self.wgpu_context.device_pool.push(device_handle);
                    self.render_state = RenderState::Active(active);
                    true
                }
                _ => false,
            },
        }
    }

    fn suspend(&mut self) {
        self.render_state = RenderState::Suspended;
        self.cached_images.clear();
    }

    fn set_size(&mut self, width: u32, height: u32) {
        if width as u16 != self.scene.width() || height as u16 != self.scene.height() {
            self.scene = VelloGpuScene::new_with(
                width as u16,
                height as u16,
                self.config.render_settings.level(),
            );
            if let RenderState::Active(active) = &mut self.render_state {
                active.render_surface.resize(width, height);
                active.depth_texture_view =
                    active.renderer.create_depth_texture_view(&RenderSize {
                        width: width as u16,
                        height: height as u16,
                    });
            };
        }
    }

    fn render<F: FnOnce(&mut Self::ScenePainter<'_>)>(&mut self, draw_fn: F) {
        let RenderState::Active(state) = &mut self.render_state else {
            return;
        };

        let render_surface = &mut state.render_surface;

        debug_timer!(timer, feature = "log_frame_times");

        let mut encoder =
            render_surface
                .device()
                .create_command_encoder(&CommandEncoderDescriptor {
                    label: Some("Render scene"),
                });

        let image_manager = ImageManager {
            resources: &mut state.resources,
            device: render_surface.device(),
            queue: render_surface.queue(),
            cache: &mut self.cached_images,
            texture_bindings: &mut state.texture_bindings,
        };

        let mut scene_painter = VelloGpuScenePainter {
            scene: &mut self.scene,
            layer_stack: Vec::new(),
            image_manager,
            device_handle: &render_surface.device_handle,
            glyph_caching: self.config.glyph_caching,
        };
        if self.config.base_color != Color::TRANSPARENT {
            scene_painter.fill(
                peniko::Fill::NonZero,
                kurbo::Affine::IDENTITY,
                self.config.base_color,
                None,
                &kurbo::Rect::new(
                    0.,
                    0.,
                    render_surface.config.width as f64,
                    render_surface.config.height as f64,
                ),
                AntiAliasing::Enabled,
            );
        }
        // Regenerate the vello scene
        draw_fn(&mut scene_painter);
        timer.record_time("cmd");

        let Ok(texture_view) = render_surface.target_texture_view() else {
            // Skip frame in case of error getting surface texture
            render_surface.clear_surface_texture();
            self.scene.reset();
            ImageManager::new(
                &mut state.resources,
                render_surface.device(),
                render_surface.queue(),
                &mut self.cached_images,
                &mut state.texture_bindings,
            )
            .finish_frame();
            render_surface.queue().submit([encoder.finish()]);
            return;
        };

        state
            .renderer
            .render(
                &self.scene,
                &mut state.resources,
                &mut encoder,
                RenderTarget {
                    view: &texture_view,
                    depth_view: Some(&state.depth_texture_view),
                },
                state.texture_bindings.bindings(),
                RenderOptions::default(),
            )
            .expect("failed to render to texture");
        ImageManager::new(
            &mut state.resources,
            render_surface.device(),
            render_surface.queue(),
            &mut self.cached_images,
            &mut state.texture_bindings,
        )
        .finish_frame();
        render_surface.queue().submit([encoder.finish()]);
        timer.record_time("render");

        drop(texture_view);

        if render_surface.maybe_blit_and_present().is_err() {
            self.scene.reset();
            return;
        }
        timer.record_time("present");

        render_surface
            .device()
            .poll(wgpu::PollType::Poll)
            .unwrap();

        timer.record_time("wait");
        timer.print_times("vello_gpu: ");

        // Empty the Vello scene (memory optimisation)
        self.scene.reset();
    }
}

/// The present mode of the window surface: `Immediate` or `Mailbox` when the `BLITZ_PRESENT_MODE` environment variable
/// is `immediate` or `mailbox` (frames are shown without waiting for the display, to measure raw frame times), and
/// `AutoVsync` (frames follow the display's refresh) otherwise.
impl VelloGpuWindowRenderer {
    /// Draws a frame made of recorded scenes in order: `statics[0]` over the base color, `pieces[0]`, `statics[1]`,
    /// `pieces[1]`, and so on. The static scenes are rasterized into window-sized textures (the first over the base
    /// color, the others over transparency) only when `statics_changed` is true or the textures are missing or of
    /// another size or number; every other frame draws those textures as they are, so only the pieces are encoded
    /// again, and a static scene that [`simple`] accepts is encoded again every frame instead of using a texture. Each texture is drawn only over the grid cells its scene may draw on (see [`coverage`]; the whole window
    /// for the first one over an opaque base color, which then stands in for the base color fill), and a static scene that
    /// draws nothing gets no texture. Does nothing while the renderer is not active.
    pub fn render_retained(&mut self, statics: &[&anyrender::Scene], statics_changed: bool, pieces: &[(&anyrender::Scene, usize, bool)]) {
        let RenderState::Active(state) = &mut self.render_state else {
            return;
        };
        let size = (state.render_surface.config.width, state.render_surface.config.height);
        let stale = state.ui_cache.as_ref().is_none_or(|c| c.size != size || c.layers.len() != statics.len());
        if stale || statics_changed {
            let mut spare = Vec::new();
            if let Some(old) = state.ui_cache.take() {
                let same = old.size == size;
                for (view, id, _) in old.layers.into_iter().flatten() {
                    state.texture_bindings.remove(id);
                    if same {
                        spare.push(view);
                    }
                }
                if same {
                    spare.extend(old.spare);
                }
            }
            let device = state.render_surface.device().clone();
            let mut layers = Vec::new();
            for (k, scene) in statics.iter().enumerate() {
                let rects = if simple(scene) {
                    Vec::new()
                } else if k == 0 && self.config.base_color != Color::TRANSPARENT {
                    vec![kurbo::Rect::new(0.0, 0.0, size.0 as f64, size.1 as f64)]
                } else {
                    coverage(scene, size)
                };
                if rects.is_empty() {
                    layers.push(None);
                    continue;
                }
                let view = spare.pop().unwrap_or_else(|| window_texture(&device, size, "Retained UI layer"));
                let base = if k == 0 { self.config.base_color } else { Color::TRANSPARENT };
                self.render_to_view(&view, base, TargetInit::Clear(ClearSettings::default()), |painter| {
                    scene.replay(painter, kurbo::Affine::IDENTITY)
                });
                let id = ResourceId::new();
                let RenderState::Active(state) = &mut self.render_state else {
                    return;
                };
                state.texture_bindings.insert(id, view.clone());
                layers.push(Some((view, id, rects)));
            }
            let RenderState::Active(state) = &mut self.render_state else {
                return;
            };
            state.ui_cache = Some(UiCache { size, layers, spare });
        }
        let RenderState::Active(state) = &mut self.render_state else {
            return;
        };
        let layers: Vec<Option<(ResourceId, kurbo::BezPath)>> = state
            .ui_cache
            .as_ref()
            .expect("ui cache")
            .layers
            .iter()
            .map(|l| {
                l.as_ref().map(|(_, id, rects)| {
                    let mut path = kurbo::BezPath::new();
                    for r in rects {
                        path.extend(kurbo::Shape::path_elements(r, 0.0));
                    }
                    (*id, path)
                })
            })
            .collect();
        let opaque_first = self.config.base_color != Color::TRANSPARENT && layers.first().is_some_and(Option::is_some);
        let base = self.config.base_color;
        if opaque_first {
            self.config.base_color = Color::TRANSPARENT;
        }
        let stamped = self.stamp_pieces(pieces, size);
        let mut frame: Vec<RenderCommand> = Vec::new();
        for (k, layer) in layers.iter().enumerate() {
            if simple(statics[k]) {
                frame.extend(statics[k].commands.iter().cloned());
            } else if let Some((id, path)) = layer {
                let brush = peniko::ImageBrush {
                    image: *id,
                    sampler: peniko::ImageSampler::new().with_quality(peniko::ImageQuality::Low),
                };
                frame.push(image_fill(kurbo::Affine::IDENTITY, brush, path.clone()));
            }
            match (pieces.get(k), stamped.get(k)) {
                (Some((piece, open, _)), Some(Some((id, slot, onto, own)))) => {
                    frame.extend(piece.commands[..*open].iter().cloned());
                    let quality = if *own { peniko::ImageQuality::Low } else { peniko::ImageQuality::Medium };
                    let brush = peniko::ImageBrush { image: *id, sampler: peniko::ImageSampler::new().with_quality(quality) };
                    frame.push(image_fill(*onto, brush, kurbo::Shape::to_path(slot, 0.1)));
                    frame.extend((0..*open).map(|_| RenderCommand::PopLayer));
                }
                (Some((piece, _, _)), _) => frame.extend(piece.commands.iter().cloned()),
                _ => {}
            }
        }
        let frame = anyrender::Scene { commands: super::stamp::merge_layers(frame), ..anyrender::Scene::new() };
        let list = (std::env::var("BLITZ_QUADS").as_deref() != Ok("0")).then(|| super::quads::quads(&frame.commands)).flatten();
        match list {
            Some(list) => self.render_quads(&list, size),
            None => {
                let (parts, glasses) = super::quads::cut(&frame.commands);
                if glasses.is_empty() {
                    self.render(|painter| frame.replay(painter, kurbo::Affine::IDENTITY));
                } else {
                    self.render_parts(&parts, &glasses, size);
                }
            }
        }
        self.config.base_color = base;
    }

    /// Draws `parts` ([`super::quads::cut`]) into the window (`size` pixels) with Vello and presents it: the first over the
    /// base color, each next one over what is drawn, and between parts `i` and `i + 1` the blur of `glasses[i]` as the
    /// quad renderer draws a `Source::Backdrop` quad ([`super::quads::backdrop_quad`]), cut to the glass's `within` box. Does nothing while the renderer is
    /// not active, and skips the frame when the window has no texture to draw on.
    fn render_parts(&mut self, parts: &[Vec<RenderCommand>], glasses: &[super::quads::Cut], size: (u32, u32)) {
        let RenderState::Active(state) = &mut self.render_state else {
            return;
        };
        debug_timer!(timer, feature = "log_frame_times");
        let Ok(view) = state.render_surface.target_texture_view() else {
            state.render_surface.clear_surface_texture();
            return;
        };
        let base = self.config.base_color;
        for (i, part) in parts.iter().enumerate() {
            let scene = anyrender::Scene { commands: part.clone(), ..anyrender::Scene::new() };
            let (color, init) = if i == 0 { (base, TargetInit::Clear(ClearSettings::default())) } else { (Color::TRANSPARENT, TargetInit::SrcOver) };
            self.render_to_view(&view, color, init, |painter| scene.replay(painter, kurbo::Affine::IDENTITY));
            let Some(quad) = glasses.get(i).and_then(|g| Some((super::quads::backdrop_quad(&g.layer)?, g.within))).map(|(mut q, within)| {
                if let Some(r) = within {
                    q.rect = q.rect.intersect(r);
                }
                q
            }) else {
                continue;
            };
            if quad.rect.width() <= 0.0 || quad.rect.height() <= 0.0 {
                continue;
            }
            let RenderState::Active(state) = &mut self.render_state else {
                return;
            };
            let (device, queue) = (state.render_surface.device().clone(), state.render_surface.queue().clone());
            let quads = state.quads.get_or_insert_with(|| super::quads::QuadRenderer::new(&device, &queue, DEFAULT_TEXTURE_FORMAT));
            let mut encoder = device.create_command_encoder(&CommandEncoderDescriptor { label: Some("Backdrop") });
            quads.draw(&device, &queue, &mut encoder, &view, size, None, &[quad], state.texture_bindings.views());
            queue.submit([encoder.finish()]);
        }
        timer.record_time("render");
        drop(view);
        let RenderState::Active(state) = &mut self.render_state else {
            return;
        };
        if state.render_surface.maybe_blit_and_present().is_err() {
            return;
        }
        timer.record_time("present");
        let _ = state.render_surface.device().poll(wgpu::PollType::Poll);
        timer.print_times("parts: ");
    }

    /// Draws `list` with the quad renderer into the window (`size` pixels), cleared first to the base color, and presents
    /// it. Does nothing while the renderer is not active, and skips the frame when the window has no texture to draw on.
    fn render_quads(&mut self, list: &[super::quads::Quad], size: (u32, u32)) {
        let RenderState::Active(state) = &mut self.render_state else {
            return;
        };
        debug_timer!(timer, feature = "log_frame_times");
        let surface = &mut state.render_surface;
        let Ok(view) = surface.target_texture_view() else {
            surface.clear_surface_texture();
            return;
        };
        let (device, queue) = (surface.device().clone(), surface.queue().clone());
        let quads = state.quads.get_or_insert_with(|| super::quads::QuadRenderer::new(&device, &queue, DEFAULT_TEXTURE_FORMAT));
        let mut encoder = device.create_command_encoder(&CommandEncoderDescriptor { label: Some("Quads") });
        let [r, g, b, a] = self.config.base_color.premultiply().components;
        quads.draw(&device, &queue, &mut encoder, &view, size, Some([r as f64, g as f64, b as f64, a as f64]), list, state.texture_bindings.views());
        queue.submit([encoder.finish()]);
        timer.record_time("render");
        drop(view);
        if surface.maybe_blit_and_present().is_err() {
            return;
        }
        timer.record_time("present");
        let _ = device.poll(wgpu::PollType::Poll);
        timer.print_times("quads: ");
    }

    /// Keeps the drawings of the pieces marked for stamping as images in a window-sized atlas and says how to draw each
    /// one: `Some((atlas, area of the atlas, transform onto the screen, whether the image is drawn at its own scale))`,
    /// or `None` for a piece drawn from its commands. A piece's drawing is the commands between its open layer pushes and
    /// their pops, compared under [`super::stamp::normalize`] with the drawing kept for the piece at the same index:
    /// equal drawings reuse the image, moved, scaled or rotated. The image is drawn into the atlas again when the drawing
    /// holds still for a frame at another scale, rotation or fraction of a pixel than the image was made at, and at once
    /// when its scale is more than twice or less than half the image's. A piece whose drawing changed in three frames in a
    /// row is drawn from its commands until it holds still for a frame. When any image is missing or stale, every kept
    /// drawing is packed again ([`super::stamp::Shelf`]) and the atlas is redrawn in one pass, each drawing clipped to its
    /// area; drawings that do not fit are drawn from their commands. The atlas and kept drawings are dropped when the
    /// window size changes, and every piece is drawn from its commands when the environment variable `BLITZ_STAMPS` is
    /// `0` or the renderer is not active.
    fn stamp_pieces(
        &mut self,
        pieces: &[(&anyrender::Scene, usize, bool)],
        size: (u32, u32),
    ) -> Vec<Option<(ResourceId, kurbo::Rect, kurbo::Affine, bool)>> {
        use super::stamp::{Shelf, atlas_transform, bounds, linear, normalize, screen_transform};
        let none = || vec![None; pieces.len()];
        if std::env::var("BLITZ_STAMPS").as_deref() == Ok("0") {
            return none();
        }
        let RenderState::Active(state) = &mut self.render_state else {
            return none();
        };
        let cache = &mut state.stamps;
        if cache.size != size {
            if let Some((_, id)) = cache.atlas.take() {
                state.texture_bindings.remove(id);
            }
            cache.slots.clear();
            cache.shelf = None;
            cache.size = size;
        }
        cache.slots.resize_with(pieces.len(), || None);
        let mut dirty = false;
        let mut now = vec![None; pieces.len()];
        for (k, (scene, open, stamp)) in pieces.iter().enumerate() {
            let inner = &scene.commands[*open..scene.commands.len() - *open];
            let Some((origin, commands)) = stamp.then(|| normalize(inner)).flatten() else {
                cache.slots[k] = None;
                continue;
            };
            now[k] = Some(origin);
            match &mut cache.slots[k] {
                Some(slot) if slot.commands == commands => {
                    let phase = |t: kurbo::Affine| (t.translation().x.fract(), t.translation().y.fract());
                    let settled = origin == slot.last
                        && (linear(origin) != linear(slot.origin) || phase(origin) != phase(slot.origin));
                    let ratio = (origin.determinant() / slot.origin.determinant()).abs().sqrt();
                    if slot.changes >= 3 || settled || !(0.5..=2.0).contains(&ratio) {
                        slot.origin = origin;
                        slot.bounds = bounds(&slot.commands, linear(origin));
                        slot.fresh = slot.bounds.is_some();
                        dirty |= slot.fresh;
                    }
                    slot.changes = 0;
                    slot.last = origin;
                }
                old => {
                    let changes = old.as_ref().map_or(0, |s| s.changes.saturating_add(1));
                    let area = old.as_ref().and_then(|s| s.area);
                    let bounds = bounds(&commands, linear(origin));
                    let fresh = changes < 3 && bounds.is_some();
                    dirty |= fresh;
                    *old = Some(StampSlot { commands, origin, last: origin, bounds, area, fresh, changes });
                }
            }
        }
        if dirty {
            let device = state.render_surface.device().clone();
            let view = cache
                .atlas
                .get_or_insert_with(|| {
                    let view = window_texture(&device, size, "Stamp atlas");
                    let id = ResourceId::new();
                    state.texture_bindings.insert(id, view.clone());
                    (view, id)
                })
                .0
                .clone();
            let fits = |slot: &StampSlot| {
                slot.area.zip(slot.bounds).is_some_and(|(a, b)| a.width() >= b.width() && a.height() >= b.height())
            };
            let place = |shelf: &mut Shelf, b: kurbo::Rect| {
                let (w, h) = ((b.width() * 1.25).ceil(), (b.height() * 1.25).ceil());
                shelf.place(w as u32, h as u32).map(|(x, y)| kurbo::Rect::new(x as f64, y as f64, x as f64 + w, y as f64 + h))
            };
            let shelf = cache.shelf.get_or_insert_with(|| Shelf::new(size.0, size.1));
            let mut full = false;
            for slot in cache.slots.iter_mut().flatten().filter(|s| s.fresh && s.changes < 3 && !fits(s)) {
                slot.area = slot.bounds.and_then(|b| place(shelf, b));
                full |= slot.area.is_none();
            }
            if full {
                let shelf = cache.shelf.insert(Shelf::new(size.0, size.1));
                for slot in cache.slots.iter_mut().flatten() {
                    slot.area = slot.bounds.filter(|_| slot.changes < 3).and_then(|b| place(shelf, b));
                    slot.fresh = slot.area.is_some();
                }
            }
            let drawings: Vec<(kurbo::Rect, kurbo::Affine, anyrender::Scene)> = cache
                .slots
                .iter_mut()
                .flatten()
                .filter_map(|slot| {
                    if !std::mem::take(&mut slot.fresh) || slot.changes >= 3 {
                        return None;
                    }
                    let (b, area) = (slot.bounds?, slot.area?);
                    let commands = anyrender::Scene { commands: slot.commands.clone(), ..anyrender::Scene::new() };
                    Some((area, atlas_transform(slot.origin, b, area.origin()), commands))
                })
                .collect();
            let rects: Vec<RectU16> = if full {
                vec![RectU16 { x0: 0, y0: 0, x1: size.0.min(u16::MAX as u32) as u16, y1: size.1.min(u16::MAX as u32) as u16 }]
            } else {
                drawings
                    .iter()
                    .map(|(a, _, _)| RectU16 { x0: a.x0 as u16, y0: a.y0 as u16, x1: a.x1 as u16, y1: a.y1 as u16 })
                    .collect()
            };
            let clear = TargetInit::Clear(ClearSettings::Rects { color: peniko::color::AlphaColor::TRANSPARENT, rects: &rects });
            self.render_to_view(&view, Color::TRANSPARENT, clear, |painter| {
                for (area, into, commands) in &drawings {
                    painter.push_clip_layer(peniko::Fill::NonZero, kurbo::Affine::IDENTITY, area);
                    commands.replay(painter, *into);
                    painter.pop_layer();
                }
            });
        }
        let RenderState::Active(state) = &self.render_state else {
            return none();
        };
        let cache = &state.stamps;
        let atlas = cache.atlas.as_ref().map(|(_, id)| *id);
        cache
            .slots
            .iter()
            .zip(now)
            .map(|(slot, now)| {
                let slot = slot.as_ref()?;
                let (b, area, now) = (slot.bounds?, slot.area.filter(|_| slot.changes < 3)?, now?);
                let own = linear(now) == linear(slot.origin);
                let at = area.origin();
                Some((atlas?, kurbo::Rect::from_origin_size(at, b.size()), screen_transform(slot.origin, now, b, at), own))
            })
            .collect()
    }

    /// Rasterizes what `draw_fn` paints, over `base` when it is not transparent, into `view` (window-sized, in the
    /// renderer's target format), first preparing `view` as `init` says (clearing all of it, some rectangles, or none),
    /// and submits the work at once.
    fn render_to_view<F: FnOnce(&mut VelloGpuScenePainter<'_>)>(
        &mut self,
        view: &TextureView,
        base: Color,
        init: TargetInit<'_>,
        draw_fn: F,
    ) {
        let RenderState::Active(state) = &mut self.render_state else {
            return;
        };
        let render_surface = &mut state.render_surface;
        let mut encoder = render_surface
            .device()
            .create_command_encoder(&CommandEncoderDescriptor { label: Some("Render retained UI layer") });
        let mut scene_painter = VelloGpuScenePainter {
            scene: &mut self.scene,
            layer_stack: Vec::new(),
            image_manager: ImageManager {
                resources: &mut state.resources,
                device: render_surface.device(),
                queue: render_surface.queue(),
                cache: &mut self.cached_images,
                texture_bindings: &mut state.texture_bindings,
            },
            device_handle: &render_surface.device_handle,
            glyph_caching: self.config.glyph_caching,
        };
        if base != Color::TRANSPARENT {
            scene_painter.fill(
                peniko::Fill::NonZero,
                kurbo::Affine::IDENTITY,
                base,
                None,
                &kurbo::Rect::new(0., 0., render_surface.config.width as f64, render_surface.config.height as f64),
                AntiAliasing::Enabled,
            );
        }
        draw_fn(&mut scene_painter);
        state
            .renderer
            .render(
                &self.scene,
                &mut state.resources,
                &mut encoder,
                RenderTarget { view, depth_view: Some(&state.depth_texture_view) },
                state.texture_bindings.bindings(),
                {
                    let mut options = RenderOptions::default();
                    options.target_init = init;
                    options
                },
            )
            .expect("failed to render to texture");
        ImageManager::new(
            &mut state.resources,
            render_surface.device(),
            render_surface.queue(),
            &mut self.cached_images,
            &mut state.texture_bindings,
        )
        .finish_frame();
        render_surface.queue().submit([encoder.finish()]);
        self.scene.reset();
    }
}

/// Whether `scene` is cheap enough to encode again every frame instead of keeping it as a texture: at most 32 commands,
/// each a solid-color fill, a clip layer or a layer pop.
fn simple(scene: &anyrender::Scene) -> bool {
    scene.commands.len() <= 32
        && scene.commands.iter().all(|c| match c {
            RenderCommand::Fill(f) => matches!(f.brush, anyrender::Paint::Solid(_)),
            RenderCommand::PushClipLayer(_) | RenderCommand::PopLayer => true,
            _ => false,
        })
}

/// The parts of a `size` window that `scene` may draw on, as rectangles on a 64 px grid (one per run of covered cells
/// in a row): the cells under the [`super::stamp::command_bounds`] of its commands. Empty when it draws nothing.
fn coverage(scene: &anyrender::Scene, size: (u32, u32)) -> Vec<kurbo::Rect> {
    const CELL: f64 = 64.0;
    let cols = (size.0 as f64 / CELL).ceil() as usize;
    let rows = (size.1 as f64 / CELL).ceil() as usize;
    let mut hit = vec![false; cols * rows];
    let mut mark = |r: kurbo::Rect| {
        let r = r.intersect(kurbo::Rect::new(0.0, 0.0, size.0 as f64, size.1 as f64));
        if r.width() <= 0.0 || r.height() <= 0.0 {
            return;
        }
        let (c0, c1) = ((r.x0 / CELL).floor() as usize, ((r.x1 / CELL).ceil() as usize).min(cols));
        let (r0, r1) = ((r.y0 / CELL).floor() as usize, ((r.y1 / CELL).ceil() as usize).min(rows));
        for y in r0..r1 {
            for x in c0..c1 {
                hit[y * cols + x] = true;
            }
        }
    };
    for r in scene.commands.iter().filter_map(super::stamp::command_bounds) {
        mark(r);
    }
    let mut rects = Vec::new();
    for y in 0..rows {
        let mut x = 0;
        while x < cols {
            if hit[y * cols + x] {
                let start = x;
                while x < cols && hit[y * cols + x] {
                    x += 1;
                }
                rects.push(kurbo::Rect::new(start as f64 * CELL, y as f64 * CELL, x as f64 * CELL, (y + 1) as f64 * CELL));
            } else {
                x += 1;
            }
        }
    }
    rects
}

/// A fill of `shape` under `transform` with the image `brush`, anti-aliased, as a recorded command.
fn image_fill(transform: kurbo::Affine, brush: peniko::ImageBrush<ResourceId>, shape: kurbo::BezPath) -> RenderCommand {
    RenderCommand::Fill(anyrender::recording::FillCommand {
        fill: peniko::Fill::NonZero,
        transform,
        brush: anyrender::Paint::Resource(brush),
        brush_transform: None,
        shape,
        anti_aliasing: AntiAliasing::Enabled,
    })
}

/// A new `size` window-sized texture in the renderer's target format, usable as a render target and as a sampled
/// texture, labelled `label`, and a view of it.
fn window_texture(device: &wgpu::Device, size: (u32, u32), label: &'static str) -> TextureView {
    device
        .create_texture(&wgpu::TextureDescriptor {
            label: Some(label),
            size: wgpu::Extent3d { width: size.0, height: size.1, depth_or_array_layers: 1 },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: DEFAULT_TEXTURE_FORMAT,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
            view_formats: &[],
        })
        .create_view(&TextureViewDescriptor::default())
}

fn present_mode_from_env() -> PresentMode {
    match std::env::var("BLITZ_PRESENT_MODE").as_deref() {
        Ok("immediate") => PresentMode::AutoNoVsync,
        Ok("mailbox") => PresentMode::Mailbox,
        _ => PresentMode::AutoVsync,
    }
}
