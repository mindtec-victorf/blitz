use anyrender::{PaintScene, Scene};
use anyrender_vello_cpu::VelloCpuImageRenderer;
use blitz_dom::DocumentConfig;
use blitz_html::HtmlDocument;
use blitz_net::Provider;
use blitz_paint::paint_scene;
use blitz_traits::shell::{ColorScheme, Viewport};
use peniko::kurbo::{Affine, Rect};
use peniko::{Blob, Color, Fill, ImageAlphaType, ImageBrush, ImageData, ImageFormat};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use url::Url;

pub use {anyrender, blitz_dom, peniko, url};

pub mod dither;

pub const LOD: f64 = 0.5;
pub const TINY: f64 = 0.125;
pub const QUARTER: f64 = 0.25;
pub const TILE: u32 = 1024;
pub const FIRST_WAIT: Duration = Duration::from_millis(500);
pub const LATE_WAIT: Duration = Duration::from_secs(60);
const MOSAIC_EVERY: Duration = Duration::from_millis(250);
const FULL_CACHE: usize = 16;
const SETTLE: Duration = Duration::from_millis(150);
const UPLOAD_BUDGET: usize = 6 << 20;

/// The text of the page at `url`: the file it names for a `file:` URL, otherwise the body of a GET request run on the
/// current Tokio runtime. An unreadable page, or one answered with an error status, comes back empty after its URL and
/// the reason are printed to stderr. Must run on a thread that has entered a Tokio runtime but is not one of its workers.
pub fn read_html(url: &Url) -> String {
    let text = if url.scheme() == "file" {
        url.to_file_path()
            .map_err(|()| "not a file path".to_string())
            .and_then(|path| std::fs::read_to_string(path).map_err(|e| e.to_string()))
    } else {
        tokio::runtime::Handle::current()
            .block_on(async {
                reqwest::get(url.clone())
                    .await?
                    .error_for_status()?
                    .text()
                    .await
            })
            .map_err(|e| e.to_string())
    };
    text.unwrap_or_else(|e| {
        eprintln!("{url}: {e}");
        String::new()
    })
}

/// Reads the page at `url` with [`read_html`], parses it as a document with a `size` (width, height) CSS px viewport
/// whose relative links resolve against `url`, and resolves it until its linked resources have all arrived or `wait` has
/// passed (counting from the start of the read). Returns the document and the provider fetching its resources, which is
/// empty once none is still on the way. Must run as [`read_html`] requires.
pub fn open(url: &Url, size: (f64, f64), wait: Duration) -> (HtmlDocument, Arc<Provider>) {
    let started = Instant::now();
    let html = read_html(url);
    let net = Arc::new(Provider::new(None));
    let mut doc = HtmlDocument::from_html(
        &html,
        DocumentConfig {
            base_url: Some(url.to_string()),
            net_provider: Some(Arc::clone(&net) as _),
            viewport: Some(Viewport::new(
                size.0 as u32,
                size.1 as u32,
                1.0,
                ColorScheme::Light,
            )),
            ..Default::default()
        },
    );
    loop {
        doc.resolve(0.0);
        if net.is_empty() || started.elapsed() >= wait {
            break;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    (doc, net)
}

/// Opens the page at `url` with [`open`], waiting for all its linked resources, and resolves style and layout with
/// animations settled as [`settle`] settles them. Must run as [`read_html`] requires.
pub fn load(url: &Url, size: (f64, f64)) -> HtmlDocument {
    let (mut doc, _) = open(url, size, Duration::MAX);
    settle(&mut doc);
    doc
}

/// Resolves style and layout of `doc` with its animations settled at 5 s and the transitions their ending starts
/// settled at 10 s.
pub fn settle(doc: &mut HtmlDocument) {
    doc.as_mut().resolve(0.0);
    doc.as_mut().resolve(5.0);
    doc.as_mut().resolve(10.0);
}

/// Records the viewport paint of `doc` over a white page of `size` (width, height) CSS px into a reusable display list.
pub fn paint(doc: &mut HtmlDocument, size: (f64, f64)) -> Scene {
    let mut scene = Scene::new();
    scene.fill(
        Fill::NonZero,
        Affine::IDENTITY,
        Color::WHITE,
        None,
        &Rect::new(0.0, 0.0, size.0, size.1),
        anyrender::AntiAliasing::Enabled,
    );
    paint_scene(
        &mut scene,
        doc.as_mut(),
        1.0,
        size.0 as u32,
        size.1 as u32,
        0,
        0,
    );
    scene
}

/// Rasterizes `scene`, a page of `size` (width, height) CSS px, on the CPU at `scale` into a premultiplied RGBA image of
/// that size times `scale`.
pub fn bake_one(scene: &Scene, size: (f64, f64), scale: f64) -> ImageData {
    let (w, h) = ((size.0 * scale) as u32, (size.1 * scale) as u32);
    let buf = anyrender::render_to_buffer::<VelloCpuImageRenderer, _>(
        |p| scene.replay(p, Affine::scale(scale)),
        w,
        h,
    );
    ImageData {
        data: Blob::from(buf),
        format: ImageFormat::Rgba8,
        alpha_type: ImageAlphaType::AlphaPremultiplied,
        width: w,
        height: h,
    }
}

pub struct Baked {
    pub scene: Arc<Scene>,
    pub size: (f64, f64),
    pub tiny: ImageData,
    pub quarter: ImageData,
    pub lod: ImageData,
}

impl Baked {
    /// The texture [`tier`] picks for this screen at camera `zoom`, given its full-size texture `full` when there is one.
    pub fn texture<'a>(
        &'a self,
        zoom: f64,
        full: Option<&'a ImageData>,
    ) -> Option<(&'a ImageData, f64)> {
        tier(
            zoom,
            [Some(&self.tiny), Some(&self.quarter), Some(&self.lod), full],
        )
    }
}

/// Settles `doc`, a page of `size` (width, height) CSS px, with [`settle`], records its paint with [`paint`] and
/// rasterizes its `TINY`, `QUARTER` and `LOD` textures, returning the display list as `scene` and the textures as `tiny`,
/// `quarter` and `lod`.
pub fn baked(doc: &mut HtmlDocument, size: (f64, f64)) -> Baked {
    settle(doc);
    let scene = paint(doc, size);
    Baked {
        tiny: bake_one(&scene, size, TINY),
        quarter: bake_one(&scene, size, QUARTER),
        lod: bake_one(&scene, size, LOD),
        scene: Arc::new(scene),
        size,
    }
}

/// The texture to draw a screen with at camera `zoom`, with the scale it was rasterized at, from its `textures`
/// rasterized at `TINY`, `QUARTER`, `LOD` and 1.0: none above 100%, where the display list is replayed; otherwise
/// the smallest present one whose scale is at least `zoom`, or, when none is, the largest present one.
pub fn tier(zoom: f64, textures: [Option<&ImageData>; 4]) -> Option<(&ImageData, f64)> {
    if zoom > 1.0 {
        return None;
    }
    let tiers: Vec<_> = textures
        .into_iter()
        .zip([TINY, QUARTER, LOD, 1.0])
        .collect();
    let wanted = tiers.iter().position(|&(_, s)| zoom <= s).unwrap_or(3);
    tiers[wanted..]
        .iter()
        .find_map(|&(t, s)| t.map(|t| (t, s)))
        .or_else(|| {
            tiers[..wanted]
                .iter()
                .rev()
                .find_map(|&(t, s)| t.map(|t| (t, s)))
        })
}

/// The zoom to pick a screen's texture for, at camera `zoom`, when the camera has not moved for `still`: `zoom` itself,
/// except while `still` is shorter than `SETTLE`, where it is 100% above 100% and `LOD` between `LOD` and 100%, so a
/// moving camera magnifies the full-size texture or the `LOD` one, and only a settled one gets the full-size texture
/// between `LOD` and 100% or replays the display list above it.
pub fn texture_zoom(zoom: f64, still: Duration) -> f64 {
    match zoom {
        _ if still >= SETTLE => zoom,
        z if z > 1.0 => 1.0,
        z => z.min(LOD),
    }
}

/// Of the textures `wanted` (the one to draw) and `others` (the rest of the same screen), each with the scale it was
/// rasterized at, the one to draw this frame given the ids in `resident` of the images already on the GPU and the
/// bytes `spent` on uploads so far this frame: `wanted` when it is resident, when nothing has been spent yet or when it
/// fits in what is left of `UPLOAD_BUDGET` (adding its size to `spent` and its id to `resident`); otherwise the resident
/// one whose scale is nearest `wanted`'s (the larger on a tie), or, when none is resident, `wanted` anyway, uploaded
/// as above. Also returns whether `wanted` was put off for a resident stand-in.
pub fn affordable<'a>(
    wanted: (&'a ImageData, f64),
    others: impl IntoIterator<Item = (&'a ImageData, f64)>,
    resident: &mut HashSet<u64>,
    spent: &mut usize,
) -> ((&'a ImageData, f64), bool) {
    let (image, scale) = wanted;
    let size = image.data.len();
    if resident.contains(&image.data.id()) {
        return (wanted, false);
    }
    if *spent > 0 && *spent + size > UPLOAD_BUDGET {
        let far = |s: f64| ((s / scale).ln().abs(), -s);
        let stand_in = others
            .into_iter()
            .filter(|(t, _)| resident.contains(&t.data.id()))
            .min_by(|a, b| far(a.1).partial_cmp(&far(b.1)).unwrap());
        if let Some(stand_in) = stand_in {
            return (stand_in, true);
        }
    }
    *spent += size;
    resident.insert(image.data.id());
    (wanted, false)
}

/// The mosaic tiles, as `(column, row)`, that the screen whose box in board units is `rect` overlaps: tile `(tx, ty)`
/// covers the board from `(tx, ty) * TILE / TINY` on, `TILE / TINY` board units square.
pub fn tiles_of(rect: Rect) -> impl Iterator<Item = (i64, i64)> {
    let span = TILE as f64 / TINY;
    let (x0, y0) = (
        (rect.x0 / span).floor() as i64,
        (rect.y0 / span).floor() as i64,
    );
    let (x1, y1) = (
        (rect.x1 / span).floor() as i64,
        (rect.y1 / span).floor() as i64,
    );
    (x0..=x1).flat_map(move |tx| (y0..=y1).map(move |ty| (tx, ty)))
}

/// Mosaic tile `(tx, ty)` (see [`tiles_of`]) of a board whose screens have the boxes `rects`: a transparent `TILE` x
/// `TILE` premultiplied RGBA image holding, at `TINY` scale, the `tiny(k)` texture of every screen `k` it overlaps, or a
/// white page the size of the screen's box for a screen without one, later screens over earlier ones.
pub fn mosaic_tile<'a>(
    tile: (i64, i64),
    rects: &[Rect],
    tiny: impl Fn(usize) -> Option<&'a ImageData>,
) -> ImageData {
    let side = TILE as i64;
    let mut buf = vec![0u8; (side * side * 4) as usize];
    for (k, &rect) in rects.iter().enumerate() {
        if !tiles_of(rect).any(|t| t == tile) {
            continue;
        }
        let (left, top) = (
            (rect.x0 * TINY).round() as i64 - tile.0 * side,
            (rect.y0 * TINY).round() as i64 - tile.1 * side,
        );
        let source = tiny(k);
        let (w, h) = source.map_or(
            ((rect.width() * TINY) as i64, (rect.height() * TINY) as i64),
            |s| (s.width as i64, s.height as i64),
        );
        let (x0, x1) = (left.max(0), (left + w).min(side));
        if x0 >= x1 {
            continue;
        }
        for y in top.max(0)..(top + h).min(side) {
            let row = &mut buf[((y * side + x0) * 4) as usize..((y * side + x1) * 4) as usize];
            match source {
                Some(s) => {
                    let from = (((y - top) * w + x0 - left) * 4) as usize;
                    row.copy_from_slice(&s.data.data()[from..from + row.len()]);
                }
                None => row.fill(255),
            }
        }
    }
    ImageData {
        data: Blob::from(buf),
        format: ImageFormat::Rgba8,
        alpha_type: ImageAlphaType::AlphaPremultiplied,
        width: TILE,
        height: TILE,
    }
}

/// Fills a `view_w` x `view_h` view with `background`, when given.
fn fill_background(
    painter: &mut impl PaintScene,
    background: Option<Color>,
    view_w: f64,
    view_h: f64,
) {
    if let Some(color) = background {
        painter.fill(
            Fill::NonZero,
            Affine::IDENTITY,
            color,
            None,
            &Rect::new(0.0, 0.0, view_w, view_h),
            anyrender::AntiAliasing::Enabled,
        );
    }
}

/// Draws `background` (when given) over a `view_w` x `view_h` view and, over it, each mosaic tile of `tiles` (keyed as
/// [`tiles_of`] names them) that is in view for camera `(zoom, pan_x, pan_y)`.
pub fn draw_mosaic(
    painter: &mut impl PaintScene,
    tiles: &HashMap<(i64, i64), ImageData>,
    cam: (f64, f64, f64),
    view_w: f64,
    view_h: f64,
    background: Option<Color>,
) {
    let (zoom, px, py) = cam;
    fill_background(painter, background, view_w, view_h);
    let span = TILE as f64 / TINY;
    for (&(tx, ty), image) in tiles {
        let (sx, sy) = (
            (tx as f64 * span - px) * zoom,
            (ty as f64 * span - py) * zoom,
        );
        if sx > view_w || sy > view_h || sx + span * zoom < 0.0 || sy + span * zoom < 0.0 {
            continue;
        }
        painter.draw_image(
            ImageBrush {
                image,
                sampler: Default::default(),
            },
            Affine::translate((sx, sy)) * Affine::scale(zoom / TINY),
        );
    }
}

/// The indexes of the screens, whose boxes in board units are `rects`, that intersect a `view_w` x `view_h` view for
/// camera `(zoom, pan_x, pan_y)` (the board point at the view's top-left corner, in board units).
pub fn visible(rects: &[Rect], cam: (f64, f64, f64), view_w: f64, view_h: f64) -> Vec<usize> {
    let (zoom, px, py) = cam;
    let view = Rect::new(px, py, px + view_w / zoom, py + view_h / zoom);
    (0..rects.len())
        .filter(|&k| {
            let r = rects[k];
            r.x0 <= view.x1 && r.y0 <= view.y1 && r.x1 >= view.x0 && r.y1 >= view.y0
        })
        .collect()
}

/// Draws every screen, in its box `rects[k]`, visible in a `view_w` x `view_h` view for camera `(zoom, pan_x, pan_y)`
/// over `background` (when given): as the texture `texture(k)` returns for it together with the scale it was rasterized
/// at, else by replaying the display list `scene(k)` returns, else, for a screen not loaded yet, as a white page.
/// Returns how many screens were drawn.
#[allow(clippy::too_many_arguments)]
pub fn draw_board<'a>(
    painter: &mut impl PaintScene,
    rects: &[Rect],
    texture: impl Fn(usize) -> Option<(&'a ImageData, f64)>,
    scene: impl Fn(usize) -> Option<&'a Scene>,
    cam: (f64, f64, f64),
    view_w: f64,
    view_h: f64,
    background: Option<Color>,
) -> usize {
    let (zoom, px, py) = cam;
    fill_background(painter, background, view_w, view_h);
    let shown = visible(rects, cam, view_w, view_h);
    for &k in &shown {
        let r = rects[k];
        let at = Affine::translate(((r.x0 - px) * zoom, (r.y0 - py) * zoom));
        if let Some((image, scale)) = texture(k) {
            painter.draw_image(
                ImageBrush {
                    image,
                    sampler: Default::default(),
                },
                at * Affine::scale(zoom / scale),
            );
        } else if let Some(scene) = scene(k) {
            scene.replay(painter, at * Affine::scale(zoom));
        } else {
            painter.fill(
                Fill::NonZero,
                at * Affine::scale(zoom),
                Color::WHITE,
                None,
                &Rect::new(0.0, 0.0, r.width(), r.height()),
                anyrender::AntiAliasing::Enabled,
            );
        }
    }
    shown.len()
}

/// Camera at fraction `t` (0 to 1) of a sweep over a `board_w` x `board_h` board seen in a `view_w` x `view_h`
/// view: zoom goes from 0.06 (whole board) to 1.0 (one screen) and back while the view pans from the board's
/// top-left corner across to its right edge and halfway down. Returns `(zoom, pan_x, pan_y)`, the board point
/// at the view's top-left corner in board units.
pub fn sweep_camera(
    t: f64,
    board_w: f64,
    board_h: f64,
    view_w: f64,
    view_h: f64,
) -> (f64, f64, f64) {
    let zoom = 0.06 + 0.94 * (0.5 - 0.5 * (t * std::f64::consts::TAU).cos());
    (
        zoom,
        t * (board_w - view_w / zoom).max(0.0),
        0.5 * t * (board_h - view_h / zoom).max(0.0),
    )
}

/// The camera of the stress run `secs` seconds after it starts, on a `board_w` x `board_h` board seen through a
/// `view_w` x `view_h` view, as (zoom, left, top) with left and top in board units. The zoom swings geometrically
/// between 5% and 150% every 3 s while the view centre runs over the middle 90% of the board, across in 5 s and down
/// in 3.7 s.
pub fn stress_camera(
    secs: f64,
    board_w: f64,
    board_h: f64,
    view_w: f64,
    view_h: f64,
) -> (f64, f64, f64) {
    let tau = std::f64::consts::TAU;
    let k = 0.5 - 0.5 * (tau * secs / 3.0).cos();
    let zoom = (0.05f64.ln() + k * (1.5f64 / 0.05).ln()).exp();
    let cx = board_w * (0.5 + 0.45 * (tau * secs / 5.0).sin());
    let cy = board_h * (0.5 + 0.45 * (tau * secs / 3.7).sin());
    (zoom, cx - view_w / (2.0 * zoom), cy - view_h / (2.0 * zoom))
}

#[derive(Clone, Copy)]
pub struct View {
    pub cam: (f64, f64, f64),
    pub w: f64,
    pub h: f64,
    pub go: bool,
    pub stop: bool,
}

/// Starts one thread per spare CPU core that loads every screen of `urls` (in the boxes `rects`, whose size is the
/// page's viewport) inside the Tokio runtime `handle`, sending each as `(index, screen)` to `out` and then calling `wake`.
/// The threads wait until `view` lets them start (`go`). Each thread takes next the screen not yet taken whose centre is
/// nearest the centre of the view in `view`, so the screens in sight load first, and sends it once its resources have
/// arrived or after `FIRST_WAIT`, whichever comes first. A screen sent with resources still on the way is sent again
/// once they have all arrived or `LATE_WAIT` has passed, checked between the screens the thread takes next and, once
/// none is left, every 5 ms. The threads stop once they have nothing left to send, `out` is closed or `view` says `stop`.
pub fn spawn_loaders(
    urls: &[Url],
    rects: &[Rect],
    view: Arc<Mutex<View>>,
    out: Sender<(usize, Baked)>,
    wake: Arc<dyn Fn() + Send + Sync>,
    handle: tokio::runtime::Handle,
) {
    let left = Arc::new(Mutex::new((0..urls.len()).collect::<Vec<_>>()));
    let urls: Arc<Vec<Url>> = Arc::new(urls.to_vec());
    let rects: Arc<Vec<Rect>> = Arc::new(rects.to_vec());
    let workers = std::thread::available_parallelism()
        .map_or(4, |n| n.get())
        .saturating_sub(1)
        .max(1);
    for _ in 0..workers {
        let (left, urls, rects, view, out, wake, handle) = (
            left.clone(),
            urls.clone(),
            rects.clone(),
            view.clone(),
            out.clone(),
            wake.clone(),
            handle.clone(),
        );
        std::thread::spawn(move || {
            let _guard = handle.enter();
            let stopped = || view.lock().unwrap().stop;
            while !view.lock().unwrap().go {
                if stopped() {
                    return;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            let size = |k: usize| (rects[k].width(), rects[k].height());
            let mut late: Vec<(usize, HtmlDocument, Arc<Provider>, Instant)> = Vec::new();
            while !stopped() {
                let mut i = 0;
                while i < late.len() {
                    late[i].1.resolve(0.0);
                    if late[i].2.is_empty() || late[i].3.elapsed() >= LATE_WAIT {
                        let (k, mut doc, _, _) = late.swap_remove(i);
                        if out.send((k, baked(&mut doc, size(k)))).is_err() {
                            return;
                        }
                        wake();
                    } else {
                        i += 1;
                    }
                }
                let next = {
                    let View {
                        cam: (zoom, px, py),
                        w,
                        h,
                        ..
                    } = *view.lock().unwrap();
                    let (cx, cy) = (px + w / zoom / 2.0, py + h / zoom / 2.0);
                    let far = |k: usize| {
                        let c = rects[k].center();
                        (c.x - cx).powi(2) + (c.y - cy).powi(2)
                    };
                    let mut left = left.lock().unwrap();
                    let nearest =
                        (0..left.len()).min_by(|&a, &b| far(left[a]).total_cmp(&far(left[b])));
                    nearest.map(|i| left.swap_remove(i))
                };
                let Some(k) = next else {
                    if late.is_empty() {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                let (mut doc, net) = open(&urls[k], size(k), FIRST_WAIT);
                if out.send((k, baked(&mut doc, size(k)))).is_err() {
                    break;
                }
                wake();
                if !net.is_empty() {
                    late.push((k, doc, net, Instant::now()));
                }
            }
        });
    }
}

pub struct Engine {
    rects: Vec<Rect>,
    screens: Vec<Option<Baked>>,
    loaded: usize,
    from_loader: Receiver<(usize, Baked)>,
    view: Arc<Mutex<View>>,
    tiles: HashMap<(i64, i64), ImageData>,
    stale: HashSet<(i64, i64)>,
    mosaic_at: Instant,
    mosaic_wake: bool,
    full: HashMap<usize, ImageData>,
    full_order: VecDeque<usize>,
    pending: HashSet<usize>,
    to_baker: Sender<(usize, Arc<Scene>, (f64, f64))>,
    from_baker: Receiver<(usize, Arc<Scene>, ImageData)>,
    to_screens: Sender<(usize, Baked)>,
    cam: (f64, f64, f64),
    moved_at: Instant,
    settle_due: Option<Instant>,
    wake: Arc<dyn Fn() + Send + Sync>,
    handle: tokio::runtime::Handle,
    pub background: Option<Color>,
    resident: HashSet<u64>,
}

impl Engine {
    /// A board of the pages at `urls`, page `k` shown in the box `rects[k]` (board units, its size being the page's
    /// viewport in CSS px), with no background. Starts its loader threads ([`spawn_loaders`], on the Tokio runtime
    /// `handle`), which wait for the first [`Engine::paint`] and load the screens nearest the camera `cam` in a
    /// `view_w` x `view_h` view first, and a thread that rasterizes full-size textures on request. `wake` is called
    /// whenever a screen or a full-size texture is ready, so the caller can ask for a frame that shows it.
    pub fn new(
        urls: &[Url],
        rects: Vec<Rect>,
        cam: (f64, f64, f64),
        view_w: f64,
        view_h: f64,
        wake: Arc<dyn Fn() + Send + Sync>,
        handle: tokio::runtime::Handle,
    ) -> Self {
        let view = Arc::new(Mutex::new(View {
            cam,
            w: view_w,
            h: view_h,
            go: false,
            stop: false,
        }));
        let (to_screens, from_loader) = channel();
        spawn_loaders(
            urls,
            &rects,
            view.clone(),
            to_screens.clone(),
            wake.clone(),
            handle.clone(),
        );
        let (to_baker, baker_inbox) = channel::<(usize, Arc<Scene>, (f64, f64))>();
        let (baker_outbox, from_baker) = channel();
        let baker_wake = wake.clone();
        std::thread::spawn(move || {
            for (k, scene, size) in baker_inbox {
                let image = bake_one(&scene, size, 1.0);
                if baker_outbox.send((k, scene, image)).is_err() {
                    break;
                }
                baker_wake();
            }
        });
        Self {
            stale: rects.iter().flat_map(|&r| tiles_of(r)).collect(),
            screens: rects.iter().map(|_| None).collect(),
            rects,
            loaded: 0,
            from_loader,
            view,
            tiles: HashMap::new(),
            mosaic_at: Instant::now(),
            mosaic_wake: false,
            full: HashMap::new(),
            full_order: VecDeque::new(),
            pending: HashSet::new(),
            to_baker,
            from_baker,
            to_screens,
            cam,
            moved_at: Instant::now(),
            settle_due: None,
            wake,
            handle,
            background: None,
            resident: HashSet::new(),
        }
    }

    /// How many screens the board has.
    pub fn len(&self) -> usize {
        self.rects.len()
    }

    /// Whether the board has no screens.
    pub fn is_empty(&self) -> bool {
        self.rects.is_empty()
    }

    /// How many screens have come in from the loaders at least once, as of the last [`Engine::paint`].
    pub fn loaded(&self) -> usize {
        self.loaded
    }

    /// The boxes of the screens, in board units.
    pub fn rects(&self) -> &[Rect] {
        &self.rects
    }

    /// Screen `k` as last loaded, if it has come in.
    pub fn screen(&self, k: usize) -> Option<&Baked> {
        self.screens.get(k)?.as_ref()
    }

    /// Moves screen `k` to the box `rect`, marking the mosaic tiles under its old and new place to be rebuilt. The screen
    /// keeps the content it has, drawn at its own size from the box's top-left corner.
    pub fn set_rect(&mut self, k: usize, rect: Rect) {
        self.stale.extend(tiles_of(self.rects[k]));
        self.stale.extend(tiles_of(rect));
        self.rects[k] = rect;
    }

    /// Shows screen `k` in the box `rect` and loads it again from `url` with `rect`'s size as its viewport, on a thread of
    /// its own that waits for the page's linked resources up to `LATE_WAIT` and then calls the engine's `wake`. The
    /// version already loaded stays on the board, at its own size, until the new one arrives; a version whose size no
    /// longer matches the screen's box when it arrives is dropped.
    pub fn reload(&mut self, k: usize, url: Url, rect: Rect) {
        self.set_rect(k, rect);
        let (out, wake, handle) = (
            self.to_screens.clone(),
            self.wake.clone(),
            self.handle.clone(),
        );
        let size = (rect.width(), rect.height());
        std::thread::spawn(move || {
            let _guard = handle.enter();
            let (mut doc, _) = open(&url, size, LATE_WAIT);
            if out.send((k, baked(&mut doc, size))).is_ok() {
                wake();
            }
        });
    }

    /// Stores the full-size textures the baker thread has finished for the current version of their screen, asks it for
    /// each loaded screen in `shown` that has neither a texture nor a pending request, and keeps at most `FULL_CACHE`
    /// textures (or all of `shown`, when more are visible) by dropping the least recently added ones not in `shown`.
    fn cache_full(&mut self, shown: &[usize]) {
        while let Ok((k, scene, image)) = self.from_baker.try_recv() {
            self.pending.remove(&k);
            if self.screens[k]
                .as_ref()
                .is_some_and(|s| Arc::ptr_eq(&s.scene, &scene))
            {
                self.full.insert(k, image);
                self.full_order.push_back(k);
            }
        }
        for &k in shown {
            if let Some(screen) = &self.screens[k]
                && !self.full.contains_key(&k)
                && self.pending.insert(k)
            {
                let _ = self.to_baker.send((k, screen.scene.clone(), screen.size));
            }
        }
        let cap = FULL_CACHE.max(shown.len());
        let mut i = 0;
        while self.full_order.len() > cap && i < self.full_order.len() {
            let k = self.full_order[i];
            if shown.contains(&k) {
                i += 1;
            } else {
                self.full_order.remove(i);
                if let Some(t) = self.full.remove(&k) {
                    self.resident.remove(&t.data.id());
                }
            }
        }
    }

    /// Draws one frame of the board into `painter` for camera `cam` (`(zoom, pan_x, pan_y)`, the board point at the
    /// view's top-left corner in board units) in a `view_w` x `view_h` view, over `background` when set. First passes
    /// the camera and view on to the loaders (letting them start), and stores the screens they have finished, replacing
    /// the earlier version and full-size texture of a screen sent again. At or below `TINY` zoom the board is drawn as
    /// its mosaic after rebuilding the tiles that changed: all of them when there are none yet, otherwise, once
    /// `MOSAIC_EVERY` has passed since the last rebuild finished, as many per frame as fit in `UPLOAD_BUDGET` (at least
    /// one), calling the engine's `wake` while some are left and, for a rebuild put off, once it is due. Otherwise each
    /// visible screen is drawn as [`draw_board`] draws it, with the texture [`Baked::texture`] picks at the zoom
    /// [`texture_zoom`] gives for the time the camera has been still (calling `wake` once that time reaches `SETTLE`, so
    /// a camera that stops above 100% gets a frame that replays the display lists), using the full-size textures
    /// [`Engine::cache_full`] keeps above `LOD`, and limited by [`affordable`] to the textures already on the GPU plus
    /// what fits in `UPLOAD_BUDGET` this frame, calling `wake` when a texture was put off so a later frame uploads it.
    /// Returns how many screens are in view.
    pub fn paint(
        &mut self,
        painter: &mut impl PaintScene,
        cam: (f64, f64, f64),
        view_w: f64,
        view_h: f64,
    ) -> usize {
        let zoom = cam.0;
        {
            let mut view = self.view.lock().unwrap();
            (view.cam, view.w, view.h, view.go) = (cam, view_w, view_h, true);
        }
        while let Ok((k, screen)) = self.from_loader.try_recv() {
            if screen.size != (self.rects[k].width(), self.rects[k].height()) {
                continue;
            }
            let old = self.screens[k].replace(screen);
            self.stale.extend(tiles_of(self.rects[k]));
            if let Some(old) = old {
                for t in [old.tiny, old.quarter, old.lod]
                    .iter()
                    .chain(self.full.get(&k))
                {
                    self.resident.remove(&t.data.id());
                }
                self.full.remove(&k);
                self.full_order.retain(|&f| f != k);
            } else {
                self.loaded += 1;
            }
        }
        let mut spent = 0;
        if zoom <= TINY {
            if !self.stale.is_empty()
                && (self.tiles.is_empty() || self.mosaic_at.elapsed() >= MOSAIC_EVERY)
            {
                let all = self.tiles.is_empty();
                while let Some(&tile) = self.stale.iter().next()
                    && (all || spent + (TILE * TILE * 4) as usize <= UPLOAD_BUDGET)
                {
                    self.stale.remove(&tile);
                    let screens = &self.screens;
                    let image =
                        mosaic_tile(tile, &self.rects, |k| screens[k].as_ref().map(|s| &s.tiny));
                    spent += image.data.len();
                    self.tiles.insert(tile, image);
                }
                if self.stale.is_empty() {
                    self.mosaic_at = Instant::now();
                    self.mosaic_wake = false;
                } else {
                    (self.wake)();
                }
            } else if !self.stale.is_empty() && !std::mem::replace(&mut self.mosaic_wake, true) {
                let (wake, wait) = (
                    self.wake.clone(),
                    MOSAIC_EVERY.saturating_sub(self.mosaic_at.elapsed()),
                );
                std::thread::spawn(move || {
                    std::thread::sleep(wait);
                    wake();
                });
            }
            draw_mosaic(painter, &self.tiles, cam, view_w, view_h, self.background);
            return visible(&self.rects, cam, view_w, view_h).len();
        }
        if cam != self.cam {
            (self.cam, self.moved_at) = (cam, Instant::now());
        }
        let still = self.moved_at.elapsed();
        let pick = texture_zoom(zoom, still);
        if pick < zoom && self.settle_due.is_none_or(|due| due <= Instant::now()) {
            let due = self.moved_at + SETTLE;
            self.settle_due = Some(due);
            let wake = self.wake.clone();
            std::thread::spawn(move || {
                std::thread::sleep(due.saturating_duration_since(Instant::now()));
                wake();
            });
        }
        if pick > LOD {
            self.cache_full(&visible(&self.rects, cam, view_w, view_h));
        }
        let mut picks = HashMap::new();
        let mut behind = false;
        for k in visible(&self.rects, cam, view_w, view_h) {
            let Some(screen) = &self.screens[k] else {
                continue;
            };
            let full = self.full.get(&k);
            let Some(wanted) = screen.texture(pick, full) else {
                continue;
            };
            let others = [
                Some((&screen.tiny, TINY)),
                Some((&screen.quarter, QUARTER)),
                Some((&screen.lod, LOD)),
                full.map(|f| (f, 1.0)),
            ];
            let (chosen, late) = affordable(
                wanted,
                others.into_iter().flatten(),
                &mut self.resident,
                &mut spent,
            );
            behind |= late;
            picks.insert(k, chosen);
        }
        if behind {
            (self.wake)();
        }
        let screens = &self.screens;
        let texture = |k: usize| picks.get(&k).copied();
        let scene = |k: usize| screens[k].as_ref().map(|s| &*s.scene);
        draw_board(
            painter,
            &self.rects,
            texture,
            scene,
            cam,
            view_w,
            view_h,
            self.background,
        )
    }
}

impl Drop for Engine {
    /// Tells the loader threads to stop; the baker thread stops once its inbox closes with the engine.
    fn drop(&mut self) {
        if let Ok(mut view) = self.view.lock() {
            view.stop = true;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `tier` picks the smallest texture sharp enough for the zoom, falls back to the nearest one present, and
    /// replays the display list above 100%.
    #[test]
    fn tier_picks_the_smallest_sharp_texture() {
        let img = |w| ImageData {
            data: Blob::from(vec![0u8; 4]),
            format: ImageFormat::Rgba8,
            alpha_type: ImageAlphaType::AlphaPremultiplied,
            width: w,
            height: 1,
        };
        let (t, l, f) = (img(1), img(2), img(3));
        let scale = |z, t, l, f| tier(z, [t, None, l, f]).map(|(_, s)| s);
        assert_eq!(scale(0.05, Some(&t), Some(&l), Some(&f)), Some(TINY));
        assert_eq!(scale(0.3, Some(&t), Some(&l), Some(&f)), Some(LOD));
        assert_eq!(scale(0.8, Some(&t), Some(&l), None), Some(LOD));
        assert_eq!(scale(0.05, None, Some(&l), None), Some(LOD));
        assert_eq!(scale(1.5, Some(&t), Some(&l), Some(&f)), None);
        assert_eq!(
            tier(0.2, [Some(&t), Some(&l), Some(&f), None]).map(|(_, s)| s),
            Some(QUARTER)
        );
    }

    /// A screen lands in the tiles it overlaps at `TINY` scale, a missing texture shows as white at the screen's own size,
    /// and pixels outside every screen stay transparent.
    #[test]
    fn mosaic_copies_screens_into_their_tiles() {
        let span = TILE as f64 / TINY;
        let (fw, fh) = (1440.0, 900.0);
        assert_eq!(
            tiles_of(Rect::new(0.0, 0.0, fw, fh)).collect::<Vec<_>>(),
            vec![(0, 0)]
        );
        assert_eq!(
            tiles_of(Rect::new(span - 10.0, 0.0, span - 10.0 + fw, fh)).collect::<Vec<_>>(),
            vec![(0, 0), (1, 0)]
        );
        let (w, h) = ((fw * TINY) as u32, (fh * TINY) as u32);
        let red = ImageData {
            data: Blob::from([255u8, 0, 0, 255].repeat((w * h) as usize)),
            format: ImageFormat::Rgba8,
            alpha_type: ImageAlphaType::AlphaPremultiplied,
            width: w,
            height: h,
        };
        let rects = [
            Rect::new(80.0, 0.0, 80.0 + fw, fh),
            Rect::new(span - 80.0, 0.0, span - 80.0 + 400.0, fh),
        ];
        let pixel = |img: &ImageData, x: u32, y: u32| {
            img.data.data()[((y * TILE + x) * 4) as usize..][..4].to_vec()
        };
        let first = mosaic_tile((0, 0), &rects, |k| (k == 0).then_some(&red));
        assert_eq!(pixel(&first, 10, 5), vec![255, 0, 0, 255]);
        assert_eq!(pixel(&first, 9, 5), vec![0, 0, 0, 0]);
        assert_eq!(pixel(&first, TILE - 1, 5), vec![255, 255, 255, 255]);
        let second = mosaic_tile((1, 0), &rects, |_| None);
        assert_eq!(pixel(&second, 0, 5), vec![255, 255, 255, 255]);
        assert_eq!(
            pixel(&second, (400.0 * TINY) as u32 - 10, 5),
            vec![0, 0, 0, 0]
        );
    }

    /// A moving camera picks textures as at 100% above 100% and as at `LOD` between `LOD` and 100%; a still one, or
    /// a moving one at or below `LOD`, at its zoom.
    #[test]
    fn moving_camera_magnifies_instead_of_replaying() {
        assert_eq!(texture_zoom(1.5, Duration::ZERO), 1.0);
        assert_eq!(texture_zoom(0.8, Duration::ZERO), LOD);
        assert_eq!(texture_zoom(1.5, SETTLE), 1.5);
        assert_eq!(texture_zoom(0.8, SETTLE), 0.8);
        assert_eq!(texture_zoom(0.3, Duration::ZERO), 0.3);
    }

    /// Uploads stop at `UPLOAD_BUDGET` once one has been made, a texture over budget gives way to the resident one of
    /// nearest scale, and a screen with nothing resident is uploaded anyway.
    #[test]
    fn uploads_stay_within_the_frame_budget() {
        let img = |bytes: usize| ImageData {
            data: Blob::from(vec![0u8; bytes]),
            format: ImageFormat::Rgba8,
            alpha_type: ImageAlphaType::AlphaPremultiplied,
            width: 1,
            height: 1,
        };
        let (tiny, lod, full, other) = (img(4), img(8), img(UPLOAD_BUDGET), img(UPLOAD_BUDGET));
        let mut resident = HashSet::from([tiny.data.id(), lod.data.id()]);
        let mut spent = 0;
        let others = [(&tiny, TINY), (&lod, LOD)];
        let (pick, late) = affordable((&full, 1.0), others, &mut resident, &mut spent);
        assert!(std::ptr::eq(pick.0, &full) && !late);
        assert_eq!(spent, UPLOAD_BUDGET);
        let (pick, late) = affordable((&other, 1.0), others, &mut resident, &mut spent);
        assert!(std::ptr::eq(pick.0, &lod) && late);
        let (pick, late) = affordable((&other, 1.0), [], &mut resident, &mut spent);
        assert!(std::ptr::eq(pick.0, &other) && !late);
        assert!(resident.contains(&other.data.id()));
    }

    /// Only the screens whose boxes meet the view are visible.
    #[test]
    fn visible_keeps_the_screens_in_view() {
        let rects = [
            Rect::new(0.0, 0.0, 100.0, 100.0),
            Rect::new(500.0, 0.0, 600.0, 100.0),
            Rect::new(-300.0, 0.0, -200.0, 50.0),
        ];
        assert_eq!(visible(&rects, (1.0, 50.0, 0.0), 400.0, 300.0), vec![0]);
        assert_eq!(
            visible(&rects, (0.5, -400.0, 0.0), 2400.0, 300.0),
            vec![0, 1, 2]
        );
    }
}
