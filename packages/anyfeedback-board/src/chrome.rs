use crate::{Baked, Frame, Live, View, baked_scene, live_piece, rgba};
use anyrender::{PaintScene, Scene};
use peniko::kurbo::{Affine, Rect};
use peniko::{ImageBrush, ImageData};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const SETTLE: Duration = Duration::from_millis(200);
use url::Url;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Renderer {
    Blitz,
    Servo,
    Chrome,
}

static RENDERER: AtomicU8 = AtomicU8::new(0);
static GPU: AtomicBool = AtomicBool::new(false);

/// Chooses whether Chrome draws the playing pages on the GPU (`true`) or on the CPU only (`false`, the default), from the
/// next frame asked for on.
pub fn set_chrome_gpu(gpu: bool) {
    GPU.store(gpu, Ordering::Relaxed);
}

/// Chooses the engine that draws the pages loaded from now on: `Blitz` paints them in this process, `Chrome` asks the
/// AnyFeedback server that serves them to have Chrome draw them, and `Servo` draws as `Blitz` does.
pub fn set_renderer(r: Renderer) {
    RENDERER.store(r as u8, Ordering::Relaxed);
}

/// The engine chosen with [`set_renderer`], `Blitz` until one is chosen.
pub fn renderer() -> Renderer {
    match RENDERER.load(Ordering::Relaxed) {
        1 => Renderer::Servo,
        2 => Renderer::Chrome,
        _ => Renderer::Blitz,
    }
}

/// The server origin (scheme, host and port) of `url` and the path and query of the page on it, URL-encoded.
fn split(url: &Url) -> (String, String) {
    let src = match url.query() {
        Some(q) => format!("{}?{q}", url.path()),
        None => url.path().to_string(),
    };
    (url.origin().ascii_serialization(), url::form_urlencoded::byte_serialize(src.as_bytes()).collect())
}

/// The status, the value of header `header` and the body of a GET of `url`, run on the current Tokio runtime; none
/// when the request fails. Must run on a thread that has entered a Tokio runtime but is not one of its workers.
fn get(url: &str, header: &str) -> Option<(u16, String, Vec<u8>)> {
    tokio::runtime::Handle::current()
        .block_on(async {
            let r = reqwest::get(url).await?;
            let status = r.status().as_u16();
            let value = r.headers().get(header).and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
            Ok::<_, reqwest::Error>((status, value, r.bytes().await?.to_vec()))
        })
        .ok()
}

/// The image in `bytes` (PNG or JPEG) as premultiplied RGBA, or none when it cannot be decoded.
fn decode(bytes: &[u8]) -> Option<ImageData> {
    let img = image::load_from_memory(bytes).ok()?.into_rgba8();
    let (w, h) = img.dimensions();
    Some(rgba(img.into_raw(), w, h))
}

/// The page at `url`, a page of an AnyFeedback server, of `size` (width, height) CSS px, as Chrome draws it when
/// [`renderer`] is `Chrome`: the server's `/api/render` picture of its whole viewport, stretched over the page as the
/// only command of the display list and rasterized as [`baked_scene`] does, `animated` as the server reports it. None
/// when another renderer is chosen or the server does not answer with a picture. Must run as [`get`] requires.
pub fn baked(url: &Url, size: (f64, f64)) -> Option<Baked> {
    if renderer() != Renderer::Chrome {
        return None;
    }
    let (origin, src) = split(url);
    let (status, animated, bytes) = get(&format!("{origin}/api/render?src={src}&w={}&h={}", size.0 as u32, size.1 as u32), "x-animated")?;
    if status != 200 {
        return None;
    }
    let image = decode(&bytes)?;
    let mut scene = Scene::new();
    let fit = Affine::scale_non_uniform(size.0 / image.width as f64, size.1 / image.height as f64);
    scene.draw_image(ImageBrush { image: &image, sampler: Default::default() }, fit);
    Some(baked_scene(scene, size, animated == "1"))
}

/// Starts a thread that plays the page at `url` shown in box `rect` as Chrome draws it: until stopped, while
/// [`live_piece`] finds part of it in sight for the camera and view in `view`, it asks the server's `/api/cast` for the
/// next frame of that part at the scale [`live_piece`] gives once that part and scale have held for `SETTLE` (the server waits up to a quarter second for a frame), keeping the last frame meanwhile, drawn on the GPU or the CPU as [`set_chrome_gpu`] last chose, stores
/// each frame it gets as the latest and calls `wake`; with nothing in sight it checks again every 16 ms, and after a
/// failed request it waits 250 ms. Must be given the Tokio runtime `handle` to run requests on.
pub fn spawn_live(url: Url, rect: Rect, view: Arc<Mutex<View>>, wake: Arc<dyn Fn() + Send + Sync>, handle: tokio::runtime::Handle) -> Live {
    let live = Live { stop: Arc::new(AtomicBool::new(false)), paused: Arc::new(AtomicBool::new(false)), frame: Arc::new(Mutex::new(None)), rect, scrolls: None };
    let (stop, slot) = (live.stop.clone(), live.frame.clone());
    std::thread::spawn(move || {
        let _guard = handle.enter();
        let (origin, src) = split(&url);
        let mut seq = 0u64;
        let mut last = None;
        let mut moved = Instant::now();
        while !stop.load(Ordering::Relaxed) {
            let View { cam, w, h, .. } = *view.lock().unwrap();
            let Some((scale, piece)) = live_piece(rect, cam, w, h) else {
                std::thread::sleep(Duration::from_millis(16));
                continue;
            };
            if last != Some((scale.to_bits(), piece)) {
                seq = 0;
                last = Some((scale.to_bits(), piece));
                moved = Instant::now();
            }
            if moved.elapsed() < SETTLE {
                std::thread::sleep(Duration::from_millis(16));
                continue;
            }
            let (x, y, pw, ph) = piece;
            let q = format!(
                "{origin}/api/cast?src={src}&w={}&h={}&x={}&y={}&cw={}&ch={}&scale={scale}&since={seq}&gpu={}",
                rect.width() as u32,
                rect.height() as u32,
                x as f64 / scale,
                y as f64 / scale,
                pw as f64 / scale,
                ph as f64 / scale,
                GPU.load(Ordering::Relaxed) as u8
            );
            match get(&q, "x-seq") {
                Some((200, n, bytes)) => {
                    if let Some(image) = decode(&bytes) {
                        seq = n.parse().unwrap_or(seq);
                        *slot.lock().unwrap() = Some(Arc::new(Frame::whole(image, scale, (x, y))));
                        wake();
                    }
                }
                Some((204, ..)) => {}
                _ => std::thread::sleep(Duration::from_millis(250)),
            }
        }
    });
    live
}
