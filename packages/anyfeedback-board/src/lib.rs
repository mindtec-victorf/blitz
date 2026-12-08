use anyrender::{ImageRenderer, PaintScene, Scene};
use anyrender_vello_cpu::VelloCpuImageRenderer;
use blitz_dom::DocumentConfig;
use blitz_html::HtmlDocument;
use blitz_net::Provider;
use blitz_paint::paint_scene;
use blitz_traits::shell::{ColorScheme, Viewport};
use peniko::kurbo::{Affine, Rect};
use peniko::{Blob, Color, Fill, ImageAlphaType, ImageBrush, ImageData, ImageFormat};
use std::collections::{HashMap, HashSet};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};
use url::Url;

pub use chrome::{Renderer, renderer, set_chrome_gpu, set_renderer};
pub use {anyrender, blitz_dom, peniko, url};

pub mod chrome;
pub mod damage;
pub mod dither;
pub mod glass;

pub const LOD: f64 = 0.5;
pub const TINY: f64 = 0.125;
pub const QUARTER: f64 = 0.25;
pub const TILE: u32 = 1024;
pub const FIRST_WAIT: Duration = Duration::from_millis(500);
pub const LATE_WAIT: Duration = Duration::from_secs(60);
const MOSAIC_EVERY: Duration = Duration::from_millis(250);
const SCALES: [f64; 4] = [TINY, QUARTER, LOD, 1.0];
pub const BAND: u32 = 1024;
pub const BAND_W: u32 = 4096;
pub const BAND_PAD: u32 = 8;
const BAND_BUDGET: usize = 256 << 20;
const BAKERS: usize = 2;
const SETTLE: Duration = Duration::from_millis(150);
const UPLOAD_BUDGET: usize = 6 << 20;
pub const LIVE_ZOOM: f64 = LOD;
pub const LIVE_MAX: usize = 4;
const LIVE_KEEP: usize = 12;
pub const LIVE_FRAME: Duration = Duration::from_millis(16);
const LIVE_LOAD: Duration = Duration::from_secs(5);
const REPAINT_SHARE: f64 = 0.6;
const CPU_RENDERERS: usize = 4;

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
/// that size times `scale` (see [`texture_size`]).
pub fn bake_one(scene: &Scene, size: (f64, f64), scale: f64) -> ImageData {
    let (w, h) = texture_size(size, scale);
    bake_piece(scene, scale, (0, 0, w, h))
}

/// The size in pixels, (width, height), of the texture of a page of `size` (width, height) CSS px rasterized at `scale`.
pub fn texture_size(size: (f64, f64), scale: f64) -> (u32, u32) {
    ((size.0 * scale) as u32, (size.1 * scale) as u32)
}

/// The pieces a `w` x `h` px texture is cut into, as (x, y, width, height) in its pixels, row by row: piece (c, r) starts
/// at (c * `BAND_W`, r * `BAND`) and spans `BAND_W` + `BAND_PAD` x `BAND` + `BAND_PAD` px, cut at the texture's edge, so
/// each one overlaps the next on its right and below by `BAND_PAD` px.
pub fn pieces(w: u32, h: u32) -> Vec<(u32, u32, u32, u32)> {
    (0..h)
        .step_by(BAND as usize)
        .flat_map(|y| {
            (0..w).step_by(BAND_W as usize).map(move |x| {
                (
                    x,
                    y,
                    (BAND_W + BAND_PAD).min(w - x),
                    (BAND + BAND_PAD).min(h - y),
                )
            })
        })
        .collect()
}

/// The [`pieces`] of the texture of a page of `size` CSS px rasterized at `scale`, each with the box it covers on the
/// page in CSS px.
pub fn pieces_at(size: (f64, f64), scale: f64) -> Vec<((u32, u32, u32, u32), Rect)> {
    let (w, h) = texture_size(size, scale);
    pieces(w, h)
        .into_iter()
        .map(|p| {
            let (x, y, pw, ph) = (p.0 as f64, p.1 as f64, p.2 as f64, p.3 as f64);
            (
                p,
                Rect::new(x / scale, y / scale, (x + pw) / scale, (y + ph) / scale),
            )
        })
        .collect()
}

/// Rasterizes the `piece` (x, y, width, height, in pixels) of the texture of `scene` at `scale` on the CPU into a
/// premultiplied RGBA image of the piece's size, with the same pixels the piece has in the whole texture.
pub fn bake_piece(scene: &Scene, scale: f64, piece: (u32, u32, u32, u32)) -> ImageData {
    let (x, y, w, h) = piece;
    let buf = render_cpu(
        |p| {
            scene.replay(
                p,
                Affine::translate((-(x as f64), -(y as f64))) * Affine::scale(scale),
            )
        },
        w,
        h,
    );
    rgba(buf, w, h)
}

/// The premultiplied RGBA pixels, `w` x `h`, of what `draw` paints on the CPU from a transparent start. Each thread
/// keeps up to `CPU_RENDERERS` renderers, of sizes rounded up to multiples of 64 px and most recently used first, so a
/// later call of a size that rounds the same way reuses one with its worker threads.
pub(crate) fn render_cpu(draw: impl FnOnce(&mut <VelloCpuImageRenderer as ImageRenderer>::ScenePainter<'_>), w: u32, h: u32) -> Vec<u8> {
    thread_local! {
        static KEPT: std::cell::RefCell<Vec<((u32, u32), VelloCpuImageRenderer)>> = const { std::cell::RefCell::new(Vec::new()) };
    }
    let size = (w.max(1).div_ceil(64) * 64, h.max(1).div_ceil(64) * 64);
    KEPT.with_borrow_mut(|kept| {
        let i = match kept.iter().position(|(s, _)| *s == size) {
            Some(i) => i,
            None => {
                kept.truncate(CPU_RENDERERS - 1);
                kept.push((size, VelloCpuImageRenderer::new(size.0, size.1)));
                kept.len() - 1
            }
        };
        let mut entry = kept.remove(i);
        entry.1.reset();
        let mut buf = vec![0u8; (size.0 * size.1 * 4) as usize];
        entry.1.render(draw, &mut buf);
        kept.insert(0, entry);
        if size.0 == w {
            buf.truncate((w * h * 4) as usize);
            return buf;
        }
        let mut out = Vec::with_capacity((w * h * 4) as usize);
        for row in buf.chunks_exact((size.0 * 4) as usize).take(h as usize) {
            out.extend_from_slice(&row[..(w * 4) as usize]);
        }
        out
    })
}

/// A `w` x `h` premultiplied RGBA image of the pixels `buf`.
/// The part (x, y, width, height, in texture pixels) of `piece` (x, y, width, height of the texture of a page rasterized
/// at `scale`) that `sheet` can paint: the box of what its fills, strokes, glyph runs, box shadows and filtered layers
/// can paint ([`damage::command_bounds`]), scaled, rounded out and cut to the piece; none when that is empty.
pub(crate) fn sheet_area(sheet: &Scene, scale: f64, piece: (u32, u32, u32, u32)) -> Option<(u32, u32, u32, u32)> {
    use anyrender::recording::RenderCommand as C;
    let paints = |c: &&C| match c {
        C::PushClipLayer(_) | C::PushMaskLayer(_) | C::PopLayer => false,
        C::PushLayer(l) => l.filter.is_some(),
        _ => true,
    };
    let b = sheet
        .commands
        .iter()
        .filter(paints)
        .filter_map(damage::command_bounds)
        .reduce(|a, b| a.union(b))?;
    let (x, y, w, h) = piece;
    let px = Rect::new((b.x0 * scale).floor(), (b.y0 * scale).floor(), (b.x1 * scale).ceil(), (b.y1 * scale).ceil())
        .intersect(Rect::new(x as f64, y as f64, (x + w) as f64, (y + h) as f64));
    (px.width() > 0.0 && px.height() > 0.0).then(|| (px.x0 as u32, px.y0 as u32, px.width() as u32, px.height() as u32))
}

pub(crate) fn rgba(buf: Vec<u8>, w: u32, h: u32) -> ImageData {
    ImageData {
        data: Blob::from(buf),
        format: ImageFormat::Rgba8,
        alpha_type: ImageAlphaType::AlphaPremultiplied,
        width: w,
        height: h,
    }
}

/// The `piece` (x, y, width, height, in pixels) of the RGBA `image`, copied into an image of its own.
pub fn cut(image: &ImageData, piece: (u32, u32, u32, u32)) -> ImageData {
    let (x, y, w, h) = piece;
    let data = image.data.data();
    let buf = (y..y + h)
        .flat_map(|row| {
            let from = ((row * image.width + x) * 4) as usize;
            data[from..from + (w * 4) as usize].iter().copied()
        })
        .collect();
    rgba(buf, w, h)
}

/// `top` composited over `under`, both straight-alpha colors.
fn over(top: Color, under: Color) -> Color {
    let (t, u) = (top.components, under.components);
    let a = t[3] + u[3] * (1.0 - t[3]);
    if a <= 0.0 {
        return Color::TRANSPARENT;
    }
    let mix = |i: usize| (t[i] * t[3] + u[i] * u[3] * (1.0 - t[3])) / a;
    Color::new([mix(0), mix(1), mix(2), a])
}

/// For each strip of `BAND` CSS px rows of a page of `size` (width, height) CSS px whose display list is `scene`, the
/// last one cut at the page's bottom: the opaque color the strip shows when everything drawn over it is a solid-color
/// fill of an axis-aligned rectangle spanning the strip's whole width and height (the page backgrounds), composited in
/// order; none when anything else (text, a stroke, a shadow, a gradient, an image, a layer with a filter, a fill not
/// covering the whole strip) reaches into it, or when the result is not opaque.
pub fn blank_strips(scene: &Scene, size: (f64, f64)) -> Vec<Option<Color>> {
    use anyrender::recording::RenderCommand as C;
    use peniko::kurbo::Shape;
    let band = BAND as f64;
    let mut strips = vec![Some(Color::TRANSPARENT); (size.1 / band).ceil() as usize];
    let strip = |i: usize| {
        Rect::new(
            0.0,
            i as f64 * band,
            size.0,
            ((i + 1) as f64 * band).min(size.1),
        )
    };
    for command in &scene.commands {
        let (bbox, solid) = match command {
            C::Fill(f) => {
                let bbox = f.transform.transform_rect_bbox(f.shape.bounding_box());
                let [_, b, c, _, _, _] = f.transform.as_coeffs();
                let shape = f.shape.bounding_box();
                let rect = b == 0.0
                    && c == 0.0
                    && (f.shape.area().abs() - shape.area()).abs() <= 1e-3 * shape.area();
                let color = match &f.brush {
                    anyrender::Paint::Solid(color) if rect => Some(*color),
                    _ => None,
                };
                (bbox, color)
            }
            C::Stroke(s) => {
                let bbox = s
                    .shape
                    .bounding_box()
                    .inflate(s.style.width * 2.0, s.style.width * 2.0);
                (s.transform.transform_rect_bbox(bbox), None)
            }
            C::GlyphRun(g) => {
                let Some(first) = g.glyphs.first() else {
                    continue;
                };
                let start = Rect::new(
                    first.x as f64,
                    first.y as f64,
                    first.x as f64,
                    first.y as f64,
                );
                let bbox = g
                    .glyphs
                    .iter()
                    .fold(start, |r, gl| r.union_pt((gl.x as f64, gl.y as f64)));
                let pad = g.font_size as f64 * 2.0;
                (
                    g.transform.transform_rect_bbox(bbox.inflate(pad, pad)),
                    None,
                )
            }
            C::BoxShadow(b) => {
                let pad = b.spread.abs() + 3.0 * b.std_dev + 1.0;
                let bbox = (b.box_shape.rect + b.offset).inflate(pad, pad);
                (b.transform.transform_rect_bbox(bbox), None)
            }
            C::PushLayer(l) if l.filter.is_some() || l.backdrop_filter.is_some() => {
                (l.transform.transform_rect_bbox(l.clip.bounding_box()), None)
            }
            _ => continue,
        };
        if bbox.y1 < 0.0 || bbox.y0 > size.1 || bbox.x1 < 0.0 || bbox.x0 > size.0 {
            continue;
        }
        let first = (bbox.y0.max(0.0) / band).floor() as usize;
        let last = ((bbox.y1 / band).ceil() as usize).min(strips.len());
        for (i, state) in strips.iter_mut().enumerate().take(last).skip(first) {
            let area = strip(i);
            let covers = bbox.x0 <= area.x0
                && bbox.y0 <= area.y0
                && bbox.x1 >= area.x1
                && bbox.y1 >= area.y1;
            *state = match (solid, *state) {
                (Some(color), Some(under)) if covers => Some(over(color, under)),
                _ if bbox.intersect(area).area() <= 0.0 && !covers => *state,
                _ => None,
            };
        }
    }
    strips
        .into_iter()
        .map(|c| c.filter(|c| c.components[3] >= 1.0))
        .collect()
}

/// The solid color of the piece of a page covering `area` (CSS px), given the page's [`blank_strips`] `strips`: the
/// color every strip `area` reaches shows, when they all show the same one.
fn solid_color(strips: &[Option<Color>], area: Rect) -> Option<Color> {
    let band = BAND as f64;
    let first = (area.y0.max(0.0) / band).floor() as usize;
    let last = ((area.y1 / band).ceil() as usize).clamp(first + 1, strips.len().max(first + 1));
    let mut colors = strips.get(first..last)?.iter();
    let color = (*colors.next()?)?;
    colors.all(|c| *c == Some(color)).then_some(color)
}

pub struct Baked {
    pub scene: Arc<Scene>,
    pub glass: Option<Arc<glass::Split>>,
    pub quarter_up: Vec<Uppers>,
    pub size: (f64, f64),
    pub tiny: ImageData,
    pub bands: Vec<ImageData>,
    pub quarter: Vec<Option<ImageData>>,
    pub blank: Vec<Option<Color>>,
    pub animated: bool,
}

pub type Uppers = Vec<Option<(ImageData, (u32, u32))>>;

/// The piece `piece` of the page whose display list is `scene` rasterized at `scale` with [`bake_piece`], with no upper
/// sheets when `glass` is none; with `glass`, its sheet 0 rasterized the same way and its upper sheets: for each glass `i`, sheet `i + 1` cut to its [`sheet_area`]
/// with the texture pixel of its top-left corner, or none when that sheet paints nothing in the piece.
pub fn bake_plate(
    scene: &Scene,
    glass: Option<&glass::Split>,
    scale: f64,
    piece: (u32, u32, u32, u32),
) -> (ImageData, Uppers) {
    let Some(split) = glass else {
        return (bake_piece(scene, scale, piece), Vec::new());
    };
    let uppers = split.sheets[1..]
        .iter()
        .map(|sheet| {
            sheet_area(sheet, scale, piece).map(|a| (bake_piece(sheet, scale, a), (a.0, a.1)))
        })
        .collect();
    (bake_piece(&split.sheets[0], scale, piece), uppers)
}

/// The pieces to draw for one screen, in order: `bases`, then, when `glass` gives the glasses of its page and the
/// page's (width, height) in CSS px and some piece has upper sheets, for each glass `i` that glass over the whole page
/// at scale 1.0 followed by sheet `i + 1` of every `uppers` entry, drawn at that entry's scale; with no glass, the
/// upper sheets follow `bases` in the same order.
pub fn with_glass<'a>(
    bases: Vec<Piece<'a>>,
    glass: Option<(&'a [anyrender_vello_gpu::quads::Cut], (u32, u32))>,
    uppers: Vec<(&'a Uppers, f64)>,
) -> Vec<Piece<'a>> {
    let glass = glass.filter(|_| !uppers.is_empty());
    let n = uppers.iter().map(|(u, _)| u.len()).max().unwrap_or(0);
    let mut out = bases;
    for i in 0..n {
        if let Some((cuts, size)) = glass {
            if let Some(cut) = cuts.get(i) {
                out.push((Tex::Glass(cut, size), 1.0, (0, 0)));
            }
        }
        for &(u, scale) in &uppers {
            if let Some(Some((image, at))) = u.get(i) {
                out.push((Tex::Image(image), scale, *at));
            }
        }
    }
    out
}

/// The [`pieces_at`] `QUARTER` scale of a page of `size` CSS px whose display list is `scene` and whose
/// [`blank_strips`] are `blank`, each rasterized with [`bake_plate`] for `glass`, or none for a piece whose area is
/// blank.
pub fn quarter_pieces(
    scene: &Scene,
    size: (f64, f64),
    blank: &[Option<Color>],
    glass: Option<&glass::Split>,
) -> Vec<Option<(ImageData, Uppers)>> {
    pieces_at(size, QUARTER)
        .into_iter()
        .map(|(piece, area)| {
            solid_color(blank, area)
                .is_none()
                .then(|| bake_plate(scene, glass, QUARTER, piece))
        })
        .collect()
}

/// Settles `doc`, a page of `size` (width, height) CSS px, with [`settle`], records its paint with [`paint`] and returns
/// it as [`baked_scene`] does, `animated` telling whether the page still runs animations or transitions once settled.
pub fn baked(doc: &mut HtmlDocument, size: (f64, f64)) -> Baked {
    settle(doc);
    let animated = doc.is_animating();
    baked_scene(paint(doc, size), size, animated)
}

/// The page of `size` (width, height) CSS px whose display list is `scene`, with its `TINY` texture and its `QUARTER`
/// pieces rasterized: the display list as `scene`, its [`glass::split`] as `glass` when it has a glass, the `TINY`
/// texture of the whole scene as `tiny`, its [`pieces`] as `bands`, the [`quarter_pieces`] as `quarter` and their upper
/// sheets as `quarter_up`, the page's [`blank_strips`] as `blank` and `animated` as given.
pub fn baked_scene(scene: Scene, size: (f64, f64), animated: bool) -> Baked {
    let tiny = bake_one(&scene, size, TINY);
    let blank = blank_strips(&scene, size);
    let glass = glass::BLUR.then(|| glass::split(&scene)).filter(|s| !s.glasses.is_empty()).map(Arc::new);
    let (quarter, quarter_up) = quarter_pieces(&scene, size, &blank, glass.as_deref())
        .into_iter()
        .map(|q| match q {
            Some((image, up)) => (Some(image), up),
            None => (None, Vec::new()),
        })
        .unzip();
    Baked {
        bands: pieces(tiny.width, tiny.height)
            .into_iter()
            .map(|p| cut(&tiny, p))
            .collect(),
        quarter,
        quarter_up,
        glass,
        tiny,
        blank,
        scene: Arc::new(scene),
        size,
        animated,
    }
}

pub struct Frame {
    pub sheets: Vec<Option<(ImageData, (u32, u32))>>,
    pub glasses: Vec<anyrender_vello_gpu::quads::Cut>,
    pub scale: f64,
    pub at: (u32, u32),
    pub size: (u32, u32),
}

impl Frame {
    /// The frame of one image `image` covering the piece at pixel `at` of the page rasterized at `scale`.
    pub fn whole(image: ImageData, scale: f64, at: (u32, u32)) -> Frame {
        let size = (image.width, image.height);
        Frame { sheets: vec![Some((image, at))], glasses: Vec::new(), scale, at, size }
    }

    /// The pieces that draw the frame, in order: the image of sheet 0, then for each glass `i` the glass over the
    /// frame's piece (`size` pixels at `at`) followed by the image of sheet `i + 1`; a sheet that paints nothing has no
    /// image.
    pub fn pieces(&self) -> impl Iterator<Item = Piece<'_>> {
        let image = |k: usize| self.sheets[k].as_ref().map(|(image, at)| (Tex::Image(image), self.scale, *at));
        image(0).into_iter().chain(self.glasses.iter().enumerate().flat_map(move |(i, g)| {
            std::iter::once((Tex::Glass(g, self.size), self.scale, self.at)).chain(image(i + 1))
        }))
    }
}

pub struct Live {
    stop: Arc<AtomicBool>,
    paused: Arc<AtomicBool>,
    frame: Arc<Mutex<Option<Arc<Frame>>>>,
    rect: Rect,
    scrolls: Option<std::sync::mpsc::Sender<((f64, f64), f64, f64)>>,
}

impl Live {
    /// Hands a wheel turn of (`dx`, `dy`) CSS px at the point `at` of the page (CSS px from its top-left corner) to the
    /// thread playing the screen, which applies it with [`scroll_at`] before its next recording and records one at once.
    /// A screen played by Chrome ([`chrome::spawn_live`]) does not scroll, and a stopped one ignores it.
    pub fn scroll(&self, at: (f64, f64), dx: f64, dy: f64) {
        if let Some(tx) = &self.scrolls {
            let _ = tx.send((at, dx, dy));
        }
    }
}

/// The part of a page shown in box `rect` (board units, its size the page's size in CSS px) that a `w` x `h` view sees
/// at camera `(zoom, pan_x, pan_y)`, as the scale to rasterize it at (the smallest of `TINY`, `QUARTER`, `LOD` and 1.0
/// that is at least `zoom`, `zoom` itself above 1.0) and the piece `(x, y, width, height)` in pixels of the page at that scale, or
/// none when no part of the page is in view.
pub fn live_piece(rect: Rect, cam: (f64, f64, f64), w: f64, h: f64) -> Option<(f64, (u32, u32, u32, u32))> {
    let (zoom, px, py) = cam;
    let seen = rect.intersect(Rect::new(px, py, px + w / zoom, py + h / zoom));
    if seen.width() <= 0.0 || seen.height() <= 0.0 {
        return None;
    }
    let scale = tier(zoom).map_or(zoom, |t| SCALES[t]);
    let (x0, y0) = (((seen.x0 - rect.x0) * scale).floor(), ((seen.y0 - rect.y0) * scale).floor());
    let (x1, y1) = (((seen.x1 - rect.x0) * scale).ceil(), ((seen.y1 - rect.y0) * scale).ceil());
    Some((scale, (x0 as u32, y0 as u32, (x1 - x0).max(1.0) as u32, (y1 - y0).max(1.0) as u32)))
}

/// Records the paint of `doc`, a page of `size` (width, height) CSS px, over white, keeping only the elements that meet
/// `within`, a rectangle in CSS px of the page.
pub fn paint_within(doc: &mut HtmlDocument, size: (f64, f64), within: Rect) -> Scene {
    let mut scene = Scene::new();
    let area = within.intersect(Rect::new(0.0, 0.0, size.0, size.1));
    scene.fill(Fill::NonZero, Affine::IDENTITY, Color::WHITE, None, &area, anyrender::AntiAliasing::Enabled);
    blitz_paint::paint_scene_within(&mut scene, doc.as_mut(), 1.0, size.0 as u32, size.1 as u32, within);
    scene
}

/// The border box in CSS px of the first element of `doc` matching the CSS `selector`, as laid out at its current scroll;
/// `None` when the selector does not parse or matches nothing. The layout must be resolved before.
pub fn element_box(doc: &HtmlDocument, selector: &str) -> Option<Rect> {
    let d = doc.as_ref();
    let node = d.get_node(d.query_selector(selector).ok()??)?;
    let p = node.absolute_position(0.0, 0.0);
    let size = node.final_layout().size;
    Some(Rect::from_origin_size((p.x as f64, p.y as f64), (size.width as f64, size.height as f64)))
}

/// Scrolls `doc` as a wheel turned at the viewport point `at` (CSS px) does in a browser: by `dx`, `dy` CSS px (positive
/// to the right and down) on the element under `at`, passing what it cannot take to its nearest ancestor that can still
/// scroll that way and finally to the page itself, each clamped to its scroll range; with no element under `at` the page
/// itself scrolls. The layout must be resolved before.
pub fn scroll_at(doc: &mut HtmlDocument, at: (f64, f64), dx: f64, dy: f64) {
    let d = doc.as_mut();
    match d.hit(at.0 as f32, at.1 as f32) {
        Some(hit) => d.scroll_node_by(hit.node_id, -dx, -dy),
        None => d.scroll_viewport_by(-dx, -dy),
    }
}

/// Starts a thread that opens the page at `url` as [`open`] does with the size of `rect`, its box on the board, waiting
/// up to `LIVE_LOAD` for its resources, inside the Tokio runtime `handle`, and a second thread that rasterizes what the
/// first records, so one frame is rasterized while the next is resolved and recorded. Until stopped, while
/// [`live_piece`] finds part of the page in sight for the camera and view in `view` and the screen is not paused, the
/// first thread resolves its style and layout at the seconds the page has played (the time it spent in sight and not
/// paused since it opened), records with [`paint_within`] only the part in sight and hands the
/// recording to the second, waiting while the second is still busy with the one before; it does so at most once every
/// `LIVE_FRAME` while the piece covers at least a quarter of the view, every two while it covers at least a twentieth,
/// and every four otherwise. When the piece and scale are those of the previous recording and
/// [`damage::changed_area`] finds the changes cover less than `REPAINT_SHARE` of it, the second thread rasterizes only
/// those areas again over the previous frame ([`damage::repaint`]), and a recording with no change gives no frame;
/// otherwise it rasterizes the whole piece on the CPU. The recording is cut at its glasses ([`glass::split`]) and each
/// sheet is rasterized on its own, as above, against the same sheet of the previous recording when the number of sheets
/// and the sheet's part of the piece ([`sheet_area`], the whole piece for sheet 0) are unchanged: sheet 0 opaque, the
/// others transparent over their part only. Each new frame ([`Frame`]) is stored as the latest and `wake` is called.
/// While no part is in sight the first thread only waits. A wheel turn handed over with [`Live::scroll`] ends the wait
/// at once: the first thread applies it, and every other turn that arrived meanwhile, with [`scroll_at`] (after
/// resolving the layout) and records the next frame without waiting.
pub fn spawn_live(
    url: Url,
    rect: Rect,
    view: Arc<Mutex<View>>,
    wake: Arc<dyn Fn() + Send + Sync>,
    handle: tokio::runtime::Handle,
) -> Live {
    let size = (rect.width(), rect.height());
    let (scrolls, wheel) = std::sync::mpsc::channel::<((f64, f64), f64, f64)>();
    let live = Live { stop: Arc::new(AtomicBool::new(false)), paused: Arc::new(AtomicBool::new(false)), frame: Arc::new(Mutex::new(None)), rect, scrolls: Some(scrolls) };
    let (stop, paused, slot) = (live.stop.clone(), live.paused.clone(), live.frame.clone());
    let (tx, rx) = std::sync::mpsc::sync_channel::<(Scene, f64, (u32, u32, u32, u32), Rect)>(1);
    std::thread::spawn(move || {
        type Kept = (Scene, Option<((u32, u32, u32, u32), Vec<u8>)>);
        let mut last: Option<((u32, u32, u32, u32), f64, Vec<Kept>)> = None;
        while let Ok((scene, scale, piece, seen)) = rx.recv() {
            let cut = if glass::BLUR { glass::split(&scene) } else { glass::Split { sheets: vec![scene], glasses: Vec::new() } };
            let mut old = last
                .take()
                .filter(|(p, s, kept)| *p == piece && *s == scale && kept.len() == cut.sheets.len())
                .map(|(.., kept)| kept);
            let mut changed = old.is_none();
            let mut kept: Vec<Kept> = Vec::with_capacity(cut.sheets.len());
            for (i, sheet) in cut.sheets.into_iter().enumerate() {
                let area = if i == 0 { Some(piece) } else { sheet_area(&sheet, scale, piece) };
                let before = old.as_mut().map(|o| std::mem::replace(&mut o[i], (Scene::new(), None)));
                let Some(a) = area else {
                    changed |= before.is_some_and(|(_, px)| px.is_some());
                    kept.push((sheet, None));
                    continue;
                };
                let (ax, ay, aw, ah) = a;
                let pixels = match before {
                    Some((old_scene, Some((old_a, mut pixels)))) if old_a == a => {
                        let view = Rect::new(ax as f64 / scale, ay as f64 / scale, (ax + aw) as f64 / scale, (ay + ah) as f64 / scale).intersect(seen);
                        match damage::changed_area(&old_scene, &sheet) {
                            Some(areas) if areas.is_empty() => pixels,
                            Some(areas)
                                if areas.iter().map(|r| r.intersect(view).area() * scale * scale).sum::<f64>()
                                    < (aw as f64) * (ah as f64) * REPAINT_SHARE =>
                            {
                                damage::repaint(&mut pixels, aw, ah, &sheet, scale, (ax, ay), &areas);
                                changed = true;
                                pixels
                            }
                            _ => {
                                changed = true;
                                bake_piece(&sheet, scale, a).data.data().to_vec()
                            }
                        }
                    }
                    _ => {
                        changed = true;
                        bake_piece(&sheet, scale, a).data.data().to_vec()
                    }
                };
                kept.push((sheet, Some((a, pixels))));
            }
            if changed {
                let sheets = kept
                    .iter()
                    .map(|(_, px)| px.as_ref().map(|((ax, ay, aw, ah), pixels)| (rgba(pixels.clone(), *aw, *ah), (*ax, *ay))))
                    .collect();
                let (x, y, pw, ph) = piece;
                let frame = Frame { sheets, glasses: cut.glasses, scale, at: (x, y), size: (pw, ph) };
                *slot.lock().unwrap() = Some(Arc::new(frame));
                wake();
            }
            last = Some((piece, scale, kept));
        }
    });
    std::thread::spawn(move || {
        let _guard = handle.enter();
        let (mut doc, _) = open(&url, size, LIVE_LOAD);
        let (mut clock, mut tick) = (Duration::ZERO, Instant::now());
        while !stop.load(Ordering::Relaxed) {
            let began = Instant::now();
            let View { cam, w, h, .. } = *view.lock().unwrap();
            let mut every = LIVE_FRAME;
            let sight = live_piece(rect, cam, w, h).filter(|_| !paused.load(Ordering::Relaxed));
            if sight.is_some() {
                clock += began - tick;
            }
            tick = began;
            let turns: Vec<_> = wheel.try_iter().collect();
            if !turns.is_empty() {
                doc.as_mut().resolve(clock.as_secs_f64());
                for (at, dx, dy) in turns {
                    scroll_at(&mut doc, at, dx, dy);
                }
            }
            if let Some((scale, piece)) = sight {
                let (x, y, pw, ph) = piece;
                let share = pw as f64 * ph as f64 * (cam.0 / scale).powi(2) / (w * h).max(1.0);
                every = LIVE_FRAME * if share >= 0.25 { 1 } else if share >= 0.05 { 2 } else { 4 };
                let seen = Rect::new(x as f64 / scale, y as f64 / scale, (x + pw) as f64 / scale, (y + ph) as f64 / scale);
                doc.as_mut().resolve(clock.as_secs_f64());
                let scene = paint_within(&mut doc, size, seen);
                if tx.send((scene, scale, piece, seen)).is_err() {
                    break;
                }
            }
            if let Ok((at, dx, dy)) = wheel.recv_timeout(every.saturating_sub(began.elapsed())) {
                doc.as_mut().resolve(clock.as_secs_f64());
                scroll_at(&mut doc, at, dx, dy);
            }
        }
    });
    live
}

impl Drop for Live {
    /// Stops the thread playing the screen.
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// The index in `TINY`, `QUARTER`, `LOD`, 1.0 of the smallest scale at least `zoom`, or none above 100%, where the
/// display list is replayed.
pub fn tier(zoom: f64) -> Option<usize> {
    SCALES.iter().position(|&s| zoom <= s)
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

/// Whether `image` may be drawn this frame, given the ids in `resident` of the images already on the GPU and the bytes
/// `spent` on uploads so far this frame: yes when it is resident, when nothing has been spent yet or when it fits in
/// what is left of `UPLOAD_BUDGET`, adding its size to `spent` and its id to `resident` when it is not resident.
pub fn affordable(image: &ImageData, resident: &mut HashSet<u64>, spent: &mut usize) -> bool {
    let size = image.data.len();
    if resident.contains(&image.data.id()) {
        return true;
    }
    if *spent > 0 && *spent + size > UPLOAD_BUDGET {
        return false;
    }
    *spent += size;
    resident.insert(image.data.id());
    true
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

#[derive(Clone, Copy)]
pub enum Tex<'a> {
    Image(&'a ImageData),
    Solid(Color, (u32, u32)),
    Glass(&'a anyrender_vello_gpu::quads::Cut, (u32, u32)),
}

/// A piece of a screen's texture to draw: what covers it, the scale the texture was rasterized at and the pixel of the
/// texture the piece's top-left corner is.
pub type Piece<'a> = (Tex<'a>, f64, (u32, u32));

/// Draws every screen, in its box `rects[k]`, visible in a `view_w` x `view_h` view for camera `(zoom, pan_x, pan_y)`
/// over `background` (when given): as the pieces `texture(k)` returns for it, in that order, else by replaying the
/// display list `scene(k)` returns, else, for a screen not loaded yet, as a white page. A piece is an image of texture
/// pixels (`Tex::Image`), a solid color over (width, height) texture pixels (`Tex::Solid`), or a glass (`Tex::Glass`):
/// its layer, recorded in the page's CSS px, opened with its backdrop filter and closed at once under the screen's
/// placement, inside a clip of the piece's (width, height) texture pixels and a clip of the glass's `within` box. Returns how many screens were drawn.
#[allow(clippy::too_many_arguments)]
pub fn draw_board<'a, I: IntoIterator<Item = Piece<'a>>>(
    painter: &mut impl PaintScene,
    rects: &[Rect],
    texture: impl Fn(usize) -> I,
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
        let mut drawn = false;
        for (tex, scale, (x, y)) in texture(k) {
            let place = at * Affine::scale(zoom / scale) * Affine::translate((x as f64, y as f64));
            match tex {
                Tex::Image(image) => painter.draw_image(
                    ImageBrush {
                        image,
                        sampler: Default::default(),
                    },
                    place,
                ),
                Tex::Solid(color, (w, h)) => painter.fill(
                    Fill::NonZero,
                    place,
                    color,
                    None,
                    &Rect::new(0.0, 0.0, w as f64, h as f64),
                    anyrender::AntiAliasing::Enabled,
                ),
                Tex::Glass(l, (w, h)) => {
                    let page = at * Affine::scale(zoom);
                    painter.push_clip_layer(Fill::NonZero, place, &Rect::new(0.0, 0.0, w as f64, h as f64));
                    if let Some(r) = l.within {
                        painter.push_clip_layer(Fill::NonZero, page, &r);
                    }
                    let g = &l.layer;
                    painter.push_layer(g.fill, g.blend, g.alpha, page * g.transform, &g.clip, None, g.backdrop_filter.clone());
                    painter.pop_layer();
                    if l.within.is_some() {
                        painter.pop_layer();
                    }
                    painter.pop_layer();
                }
            }
            drawn = true;
        }
        if drawn {
            continue;
        }
        if let Some(scene) = scene(k) {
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
                if let Some(page) = chrome::baked(&urls[k], size(k)) {
                    if out.send((k, page)).is_err() {
                        break;
                    }
                    wake();
                    continue;
                }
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

type Key = (usize, usize, usize);

struct Job {
    key: Key,
    scene: Arc<Scene>,
    glass: Option<Arc<glass::Split>>,
    scale: f64,
    piece: (u32, u32, u32, u32),
}

#[derive(Default)]
struct Jobs {
    queue: Vec<Job>,
    busy: HashSet<Key>,
    stop: bool,
}

/// Starts `BAKERS` threads that rasterize the pieces queued in `jobs` with [`bake_piece`], taking each
/// from the end of the queue and keeping its key in `busy` until the engine receives it, sending each as `(key, scene,
/// image)` to `out` and then calling `wake`. The threads wait on the condition variable while the queue is empty and
/// stop once `stop` is set or `out` is closed.
fn spawn_bakers(
    jobs: Arc<(Mutex<Jobs>, Condvar)>,
    out: Sender<(Key, Arc<Scene>, ImageData, Uppers)>,
    wake: Arc<dyn Fn() + Send + Sync>,
) {
    for _ in 0..BAKERS {
        let (jobs, out, wake) = (jobs.clone(), out.clone(), wake.clone());
        std::thread::spawn(move || {
            loop {
                let job = {
                    let mut state = jobs.0.lock().unwrap();
                    loop {
                        if state.stop {
                            return;
                        }
                        if let Some(job) = state.queue.pop() {
                            state.busy.insert(job.key);
                            break job;
                        }
                        state = jobs.1.wait(state).unwrap();
                    }
                };
                let (image, up) = bake_plate(&job.scene, job.glass.as_deref(), job.scale, job.piece);
                if out.send((job.key, job.scene, image, up)).is_err() {
                    return;
                }
                wake();
            }
        });
    }
}

pub struct Engine {
    urls: Vec<Url>,
    live: HashMap<usize, Live>,
    scrolled: HashSet<usize>,
    rects: Vec<Rect>,
    screens: Vec<Option<Baked>>,
    loaded: usize,
    from_loader: Receiver<(usize, Baked)>,
    view: Arc<Mutex<View>>,
    tiles: HashMap<(i64, i64), ImageData>,
    stale: HashSet<(i64, i64)>,
    mosaic_at: Instant,
    mosaic_wake: bool,
    bands: HashMap<Key, (ImageData, u64, Uppers)>,
    band_bytes: usize,
    frame: u64,
    jobs: Arc<(Mutex<Jobs>, Condvar)>,
    from_baker: Receiver<(Key, Arc<Scene>, ImageData, Uppers)>,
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
    /// `view_w` x `view_h` view first, and the threads that rasterize texture pieces on request ([`spawn_bakers`]). `wake`
    /// is called whenever a screen or a piece is ready, so the caller can ask for a frame that shows it.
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
        let jobs = Arc::new((Mutex::new(Jobs::default()), Condvar::new()));
        let (baker_outbox, from_baker) = channel();
        spawn_bakers(jobs.clone(), baker_outbox, wake.clone());
        Self {
            urls: urls.to_vec(),
            live: HashMap::new(),
            scrolled: HashSet::new(),
            stale: rects.iter().flat_map(|&r| tiles_of(r)).collect(),
            screens: rects.iter().map(|_| None).collect(),
            rects,
            loaded: 0,
            from_loader,
            view,
            tiles: HashMap::new(),
            mosaic_at: Instant::now(),
            mosaic_wake: false,
            bands: HashMap::new(),
            band_bytes: 0,
            frame: 0,
            jobs,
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

    /// How many screens have come in from the loaders at least once, `TINY` texture and `QUARTER` pieces included, as of
    /// the last [`Engine::paint`].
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
    /// its own that waits for the page's linked resources up to `LATE_WAIT` and then calls the engine's `wake`; a screen
    /// playing its animations stops and starts again from the new page when next chosen. The
    /// version already loaded stays on the board, at its own size, until the new one arrives; a version whose size no
    /// longer matches the screen's box when it arrives is dropped.
    pub fn reload(&mut self, k: usize, url: Url, rect: Rect) {
        self.set_rect(k, rect);
        self.live.remove(&k);
        self.urls[k] = url.clone();
        let (out, wake, handle) = (
            self.to_screens.clone(),
            self.wake.clone(),
            self.handle.clone(),
        );
        let size = (rect.width(), rect.height());
        std::thread::spawn(move || {
            let _guard = handle.enter();
            let page = chrome::baked(&url, size).unwrap_or_else(|| baked(&mut open(&url, size, LATE_WAIT).0, size));
            if out.send((k, page)).is_ok() {
                wake();
            }
        });
    }

    /// Drops the piece `key` from the cache, if there, forgetting that its image is on the GPU.
    fn drop_band(&mut self, key: Key) {
        if let Some((image, _, _)) = self.bands.remove(&key) {
            self.band_bytes -= image.data.len();
            self.resident.remove(&image.data.id());
        }
    }

    /// Stores the pieces the bakers have finished for the current version of their screen, marking them used in `frame`.
    fn receive_bands(&mut self) {
        while let Ok((key, scene, image, up)) = self.from_baker.try_recv() {
            self.jobs.0.lock().unwrap().busy.remove(&key);
            if self.screens[key.0]
                .as_ref()
                .is_some_and(|s| Arc::ptr_eq(&s.scene, &scene))
            {
                self.drop_band(key);
                self.band_bytes += image.data.len();
                self.bands.insert(key, (image, self.frame, up));
            }
        }
    }

    /// Drops the least recently used pieces not used in the current frame until the cache holds at most `BAND_BUDGET`
    /// bytes or only pieces of the current frame are left.
    fn evict_bands(&mut self) {
        if self.band_bytes <= BAND_BUDGET {
            return;
        }
        let mut old: Vec<_> = self
            .bands
            .iter()
            .filter(|(_, (_, used, _))| *used != self.frame)
            .map(|(&key, &(_, used, _))| (used, key))
            .collect();
        old.sort_unstable();
        for (_, key) in old {
            if self.band_bytes <= BAND_BUDGET {
                break;
            }
            self.drop_band(key);
        }
    }

    /// Chooses which of the screens `shown` play at camera `cam` in a `view_w` x `view_h` view: among those whose page is
    /// at its current size, the ones scrolled with [`Engine::scroll`] and, at zoom `LIVE_ZOOM` or above, those marked
    /// `animated`; the scrolled ones first, then the nearest the view's centre, `LIVE_MAX` at most. A screen stopped here
    /// is no longer scrolled. Starts [`spawn_live`] for a chosen screen not yet playing, pauses the playing screens no longer
    /// chosen and resumes those chosen again, stops the screens whose box changed and, while more than `LIVE_KEEP`
    /// remain, the paused ones farthest from the view's centre, and returns the latest [`Frame`] of each remaining screen
    /// that has one.
    fn play(&mut self, shown: &[usize], cam: (f64, f64, f64), view_w: f64, view_h: f64) -> HashMap<usize, Arc<Frame>> {
        let (zoom, px, py) = cam;
        let (cx, cy) = (px + view_w / zoom / 2.0, py + view_h / zoom / 2.0);
        let mut chosen: Vec<usize> = shown
            .iter()
            .copied()
            .filter(|&k| {
                let size = (self.rects[k].width(), self.rects[k].height());
                self.screens[k].as_ref().is_some_and(|s| s.size == size && (self.scrolled.contains(&k) || (s.animated && zoom >= LIVE_ZOOM)))
            })
            .collect();
        let far = |k: &usize| {
            let c = self.rects[*k].center();
            (c.x - cx).powi(2) + (c.y - cy).powi(2)
        };
        let scrolled = &self.scrolled;
        chosen.sort_by(|a, b| scrolled.contains(b).cmp(&scrolled.contains(a)).then(far(a).total_cmp(&far(b))));
        chosen.truncate(LIVE_MAX);
        self.live.retain(|k, live| live.rect == self.rects[*k]);
        for (k, live) in &self.live {
            live.paused.store(!chosen.contains(k), Ordering::Relaxed);
        }
        if self.live.len() > LIVE_KEEP {
            let mut idle: Vec<usize> = self.live.keys().copied().filter(|k| !chosen.contains(k)).collect();
            idle.sort_by(|a, b| far(b).total_cmp(&far(a)));
            for k in idle.into_iter().take(self.live.len() - LIVE_KEEP) {
                self.live.remove(&k);
            }
        }
        for &k in &chosen {
            self.start_live(k);
        }
        let live = &self.live;
        self.scrolled.retain(|k| live.contains_key(k));
        self.live
            .iter()
            .filter_map(|(&k, live)| live.frame.lock().unwrap().clone().map(|f| (k, f)))
            .collect()
    }

    /// Starts playing screen `k` ([`spawn_live`], or [`chrome::spawn_live`] while Chrome draws the pages) unless it is
    /// playing already.
    fn start_live(&mut self, k: usize) {
        if !self.live.contains_key(&k)
            && let Some(url) = self.urls.get(k)
        {
            let play = if chrome::renderer() == chrome::Renderer::Chrome { chrome::spawn_live } else { spawn_live };
            let live = play(url.clone(), self.rects[k], self.view.clone(), self.wake.clone(), self.handle.clone());
            self.live.insert(k, live);
        }
    }

    /// Scrolls screen `k` as a wheel turned at the point `at` of its page (CSS px from its top-left corner) does, by
    /// `dx`, `dy` CSS px ([`scroll_at`]): marks it scrolled, so [`Engine::play`] keeps it playing, starts playing it when
    /// it is not, resumes it and hands it the turn ([`Live::scroll`]). Does nothing for a screen that has not come in or
    /// whose page is not at its box's size.
    pub fn scroll(&mut self, k: usize, at: (f64, f64), dx: f64, dy: f64) {
        let size = self.rects.get(k).map(|r| (r.width(), r.height()));
        if !self.screens.get(k).and_then(Option::as_ref).is_some_and(|s| Some(s.size) == size) {
            return;
        }
        self.scrolled.insert(k);
        self.start_live(k);
        let live = &self.live[&k];
        live.paused.store(false, Ordering::Relaxed);
        live.scroll(at, dx, dy);
    }

    /// Draws one frame of the board into `painter` for camera `cam` (`(zoom, pan_x, pan_y)`, the board point at the
    /// view's top-left corner in board units) in a `view_w` x `view_h` view, over `background` when set. First passes
    /// the camera and view on to the loaders (letting them start), stores the screens they have finished, replacing the
    /// earlier version of a screen sent again and dropping its pieces, and stores the pieces the bakers have finished. At
    /// or below `TINY` zoom the playing screens are paused and the board is drawn as its mosaic after rebuilding the tiles that changed: all of them when
    /// there are none yet, otherwise, once `MOSAIC_EVERY` has passed since the last rebuild finished, as many per frame as
    /// fit in `UPLOAD_BUDGET` (at least one), calling the engine's `wake` while some are left and, for a rebuild put off,
    /// once it is due; the bakers' queue is emptied. Above it, each visible screen is drawn as [`draw_board`] draws it at
    /// the scale [`tier`] picks for the zoom [`texture_zoom`] gives for the time the camera has been still (calling `wake`
    /// once that time reaches `SETTLE`, so a camera that stops above 100% gets a frame that replays the display lists),
    /// with the latest [`Frame`] of each screen [`Engine::play`] chooses drawn over its pieces:
    /// above 100% by replaying its display list; otherwise as the [`pieces`] of its texture at that scale that meet the
    /// view. A piece whose page area [`blank_strips`] finds blank is drawn as a solid fill of its color, never
    /// rasterized. A `QUARTER` piece is the screen's own, from [`quarter_pieces`], never cached nor baked on request. A piece in the cache is drawn when [`affordable`] allows it (calling `wake` when one was put off); a piece
    /// missing from the cache is queued for the bakers, those in view first, unless one is baking it. Pieces within a
    /// quarter of the view's size around it are queued and kept too. Where a piece in view is not drawn, the pieces of
    /// the nearest scale (the larger on a tie) that are all cached and on the GPU are drawn under it, or else the screen's
    /// `TINY` pieces that [`affordable`] allows; a screen left with nothing to draw shows as a white page. Finally the cache drops the least recently used pieces not used this frame while it holds more than
    /// `BAND_BUDGET` bytes. Returns how many screens are in view.
    pub fn paint(
        &mut self,
        painter: &mut impl PaintScene,
        cam: (f64, f64, f64),
        view_w: f64,
        view_h: f64,
    ) -> usize {
        let (zoom, px, py) = cam;
        {
            let mut view = self.view.lock().unwrap();
            (view.cam, view.w, view.h, view.go) = (cam, view_w, view_h, true);
        }
        self.frame += 1;
        while let Ok((k, screen)) = self.from_loader.try_recv() {
            if screen.size != (self.rects[k].width(), self.rects[k].height()) {
                continue;
            }
            let old = self.screens[k].replace(screen);
            self.stale.extend(tiles_of(self.rects[k]));
            if let Some(old) = old {
                for t in old.bands.iter().chain(old.quarter.iter().flatten()) {
                    self.resident.remove(&t.data.id());
                }
                let gone: Vec<Key> = self
                    .bands
                    .keys()
                    .filter(|key| key.0 == k)
                    .copied()
                    .collect();
                for key in gone {
                    self.drop_band(key);
                }
            } else {
                self.loaded += 1;
            }
        }
        self.receive_bands();
        let mut spent = 0;
        if zoom <= TINY {
            for live in self.live.values() {
                live.paused.store(true, Ordering::Relaxed);
            }
            self.jobs.0.lock().unwrap().queue.clear();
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
        let view = Rect::new(px, py, px + view_w / zoom, py + view_h / zoom);
        let near = view.inflate(view.width() / 4.0, view.height() / 4.0);
        let meets = |a: Rect, b: Rect| a.x0 <= b.x1 && a.y0 <= b.y1 && a.x1 >= b.x0 && a.y1 >= b.y0;
        let busy = self.jobs.0.lock().unwrap().busy.clone();
        let (mut now, mut soon) = (Vec::new(), Vec::new());
        let mut plan = HashMap::new();
        let mut behind = false;
        let shown = visible(&self.rects, cam, view_w, view_h);
        let playing = self.play(&shown, cam, view_w, view_h);
        for &k in &shown {
            let (Some(screen), Some(t)) = (&self.screens[k], tier(pick)) else {
                continue;
            };
            let origin = self.rects[k].origin().to_vec2();
            let layout = |u: usize| pieces_at(screen.size, SCALES[u]);
            let mut draw = Vec::new();
            let mut under = Vec::new();
            for (p, (piece, area)) in layout(t).into_iter().enumerate() {
                let local = area;
                let area = area + origin;
                if !meets(area, near) {
                    continue;
                }
                let key = (k, t, p);
                let in_view = meets(area, view);
                if let Some(color) = solid_color(&screen.blank, local) {
                    if in_view {
                        draw.push((t, p, (piece.0, piece.1), Some((color, (piece.2, piece.3)))));
                    }
                    continue;
                }
                let hit = match t {
                    1 => screen.quarter[p].as_ref(),
                    _ => self.bands.get_mut(&key).map(|(image, used, _)| {
                        *used = self.frame;
                        &*image
                    }),
                };
                if let Some(image) = hit {
                    if !in_view {
                        continue;
                    }
                    if affordable(image, &mut self.resident, &mut spent) {
                        draw.push((t, p, (piece.0, piece.1), None));
                        continue;
                    }
                    behind = true;
                } else {
                    if !busy.contains(&key) {
                        let job = Job {
                            key,
                            scene: screen.scene.clone(),
                            glass: screen.glass.clone(),
                            scale: SCALES[t],
                            piece,
                        };
                        if in_view { &mut now } else { &mut soon }.push(job);
                    }
                    if !in_view {
                        continue;
                    }
                }
                let gap = area.intersect(view) - origin;
                let mut tiers: Vec<usize> = (1..SCALES.len()).filter(|&u| u != t).collect();
                let far = |u: &usize| ((SCALES[*u] / SCALES[t]).ln().abs(), -SCALES[*u]);
                tiers.sort_by(|a, b| far(a).partial_cmp(&far(b)).unwrap());
                let (bands, resident) = (&self.bands, &self.resident);
                let stand_in = tiers.into_iter().find_map(|u| {
                    let cover: Vec<_> = layout(u)
                        .into_iter()
                        .enumerate()
                        .filter(|(_, (_, a))| meets(*a, gap))
                        .map(|(q, (piece, _))| (u, q, (piece.0, piece.1), None))
                        .collect();
                    cover
                        .iter()
                        .all(|&(u, q, _, _)| {
                            match u {
                                1 => screen.quarter[q].as_ref(),
                                _ => bands.get(&(k, u, q)).map(|(i, _, _)| i),
                            }
                            .is_some_and(|i| resident.contains(&i.data.id()))
                        })
                        .then_some(cover)
                });
                let stand_in = stand_in.unwrap_or_else(|| {
                    layout(0)
                        .into_iter()
                        .enumerate()
                        .filter(|(_, (_, a))| meets(*a, gap))
                        .map(|(q, (piece, _))| (0, q, (piece.0, piece.1), None))
                        .collect()
                });
                for s in stand_in {
                    if !under.contains(&s) {
                        under.push(s);
                    }
                }
            }
            under.retain(|&(u, q, _, _)| match u {
                0 => {
                    let fits = affordable(&screen.bands[q], &mut self.resident, &mut spent);
                    behind |= !fits;
                    fits
                }
                _ => {
                    if let Some((_, used, _)) = self.bands.get_mut(&(k, u, q)) {
                        *used = self.frame;
                    }
                    true
                }
            });
            under.extend(draw);
            plan.insert(k, under);
        }
        {
            let mut jobs = self.jobs.0.lock().unwrap();
            now.extend(soon);
            now.reverse();
            jobs.queue = now;
        }
        self.jobs.1.notify_all();
        if behind {
            (self.wake)();
        }
        let (screens, bands) = (&self.screens, &self.bands);
        let texture = |k: usize| {
            let mut uppers = Vec::new();
            let bases = plan
                .get(&k)
                .into_iter()
                .flatten()
                .map(|&(t, p, at, solid)| {
                    let screen = screens[k].as_ref().unwrap();
                    let tex = match (t, solid) {
                        (_, Some((color, size))) => Tex::Solid(color, size),
                        (0, None) => Tex::Image(&screen.bands[p]),
                        (1, None) => {
                            uppers.push((&screen.quarter_up[p], SCALES[t]));
                            Tex::Image(screen.quarter[p].as_ref().unwrap())
                        }
                        _ => {
                            let (image, _, up) = &bands[&(k, t, p)];
                            uppers.push((up, SCALES[t]));
                            Tex::Image(image)
                        }
                    };
                    (tex, SCALES[t], at)
                })
                .collect();
            let glass = screens[k].as_ref().and_then(|s| s.glass.as_ref()).map(|g| {
                let r = self.rects[k];
                (&g.glasses[..], (r.width().ceil() as u32, r.height().ceil() as u32))
            });
            with_glass(bases, glass, uppers)
                .into_iter()
                .chain(playing.get(&k).into_iter().flat_map(|f| f.pieces()))
        };
        let replay = tier(pick).is_none();
        let scene = |k: usize| screens[k].as_ref().filter(|_| replay).map(|s| &*s.scene);
        let shown = draw_board(
            painter,
            &self.rects,
            texture,
            scene,
            cam,
            view_w,
            view_h,
            self.background,
        );
        self.evict_bands();
        shown
    }
}

impl Drop for Engine {
    /// Tells the loader, baker and playing threads to stop.
    fn drop(&mut self) {
        self.live.clear();
        if let Ok(mut view) = self.view.lock() {
            view.stop = true;
        }
        if let Ok(mut jobs) = self.jobs.0.lock() {
            jobs.stop = true;
        }
        self.jobs.1.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn glass_cmd(clip: Rect) -> anyrender::recording::LayerCommand {
        use anyrender::filters::{Filter, FilterEffect};
        use peniko::kurbo::Shape;
        anyrender::recording::LayerCommand {
            fill: Fill::NonZero,
            blend: peniko::BlendMode::default(),
            alpha: 1.0,
            transform: Affine::IDENTITY,
            clip: clip.to_path(0.1),
            filter: None,
            backdrop_filter: Some(Arc::new(Filter::single(FilterEffect::blur(8.0), clip))),
        }
    }

    #[test]
    fn draw_board_puts_the_glass_between_the_sheets() {
        use anyrender::recording::RenderCommand as C;
        let img = rgba(vec![255; 4 * 4 * 4], 4, 4);
        let glass = anyrender_vello_gpu::quads::Cut { layer: glass_cmd(Rect::new(10.0, 10.0, 60.0, 40.0)), within: None };
        let pieces = vec![
            (Tex::Image(&img), 1.0, (0, 0)),
            (Tex::Glass(&glass, (200, 100)), 1.0, (0, 0)),
            (Tex::Image(&img), 1.0, (10, 20)),
        ];
        let mut rec = Scene::new();
        draw_board(&mut rec, &[Rect::new(0.0, 0.0, 200.0, 100.0)], |_| pieces.clone(), |_| None, (2.0, 0.0, 0.0), 400.0, 300.0, None);
        let kinds: Vec<&str> = rec.commands.iter().map(|c| match c {
            C::Fill(_) => "fill",
            C::PushClipLayer(_) => "clip",
            C::PushLayer(l) if l.backdrop_filter.is_some() => "glass",
            C::PopLayer => "pop",
            _ => "other",
        }).collect();
        assert_eq!(kinds, ["fill", "clip", "glass", "pop", "pop", "fill"]);
        let C::PushLayer(l) = &rec.commands[2] else { unreachable!() };
        assert_eq!(l.transform, Affine::scale(2.0));
    }

    #[test]
    fn static_sheets_draw_by_index_across_bands() {
        let img = |n: u8| rgba(vec![n; 4 * 4 * 4], 4, 4);
        let (a0, b0, a1, b1) = (img(1), img(2), img(3), img(4));
        let glass = anyrender_vello_gpu::quads::Cut { layer: glass_cmd(Rect::new(0.0, 0.0, 100.0, 300.0)), within: None };
        let glasses = [glass];
        let ua: Uppers = vec![Some((a1.clone(), (0, 0)))];
        let ub: Uppers = vec![Some((b1.clone(), (0, 100)))];
        let bases = vec![(Tex::Image(&a0), 1.0, (0, 0)), (Tex::Image(&b0), 1.0, (0, 100))];
        let out = with_glass(bases, Some((&glasses[..], (100, 300))), vec![(&ua, 1.0), (&ub, 1.0)]);
        let tags: Vec<String> = out
            .iter()
            .map(|(t, _, at)| match t {
                Tex::Image(i) => format!("img{}@{}", i.data.data()[0], at.1),
                Tex::Glass(..) => "glass".into(),
                Tex::Solid(..) => "solid".into(),
            })
            .collect();
        assert_eq!(tags, ["img1@0", "img2@100", "glass", "img3@0", "img4@100"]);
        let no_blur = with_glass(vec![(Tex::Image(&a0), 1.0, (0, 0))], None, vec![(&ua, 1.0)]);
        assert_eq!(no_blur.len(), 2);
    }

    #[test]
    fn a_sheet_is_cut_to_its_bounds() {
        let mut sheet = Scene::new();
        sheet.push_clip_layer(Fill::NonZero, Affine::IDENTITY, &Rect::new(0.0, 0.0, 1440.0, 1280.0));
        sheet.commands.push(anyrender::recording::RenderCommand::PushLayer(anyrender::recording::LayerCommand { backdrop_filter: None, ..glass_cmd(Rect::new(200.0, 300.0, 300.0, 350.0)) }));
        sheet.fill(Fill::NonZero, Affine::IDENTITY, Color::WHITE, None, &Rect::new(200.0, 300.0, 300.0, 350.0), anyrender::AntiAliasing::Enabled);
        sheet.pop_layer();
        sheet.pop_layer();
        assert_eq!(sheet_area(&sheet, 1.0, (0, 0, 1440, 1280)), Some((198, 298, 104, 54)));
        assert_eq!(sheet_area(&sheet, 1.0, (0, 600, 1440, 600)), None);
    }

    /// `tier` picks the smallest scale sharp enough for the zoom and replays the display list above 100%.
    #[test]
    fn tier_picks_the_smallest_sharp_scale() {
        assert_eq!(tier(0.05), Some(0));
        assert_eq!(tier(0.2), Some(1));
        assert_eq!(tier(0.3), Some(2));
        assert_eq!(tier(0.8), Some(3));
        assert_eq!(tier(1.5), None);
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

    /// Uploads stop at `UPLOAD_BUDGET` once one has been made, and resident images are always drawn.
    #[test]
    fn uploads_stay_within_the_frame_budget() {
        let img = |bytes: usize| rgba(vec![0u8; bytes], 1, 1);
        let (small, big, other) = (img(8), img(UPLOAD_BUDGET), img(UPLOAD_BUDGET));
        let mut resident = HashSet::from([small.data.id()]);
        let mut spent = 0;
        assert!(affordable(&big, &mut resident, &mut spent));
        assert_eq!(spent, UPLOAD_BUDGET);
        assert!(!affordable(&other, &mut resident, &mut spent));
        assert!(affordable(&small, &mut resident, &mut spent));
        assert!(!resident.contains(&other.data.id()));
    }

    /// A page of diagonal stripes and circles at fractional positions, `size` CSS px, over white.
    fn stripes(size: (f64, f64)) -> Scene {
        let mut scene = Scene::new();
        let aa = anyrender::AntiAliasing::Enabled;
        scene.fill(
            Fill::NonZero,
            Affine::IDENTITY,
            Color::WHITE,
            None,
            &Rect::new(0.0, 0.0, size.0, size.1),
            aa,
        );
        let mut y = -size.0;
        while y < size.1 {
            let band = peniko::kurbo::BezPath::from_vec(vec![
                peniko::kurbo::PathEl::MoveTo((0.0, y).into()),
                peniko::kurbo::PathEl::LineTo((size.0, y + size.0 * 0.7).into()),
                peniko::kurbo::PathEl::LineTo((size.0, y + size.0 * 0.7 + 13.3).into()),
                peniko::kurbo::PathEl::LineTo((0.0, y + 13.3).into()),
                peniko::kurbo::PathEl::ClosePath,
            ]);
            scene.fill(
                Fill::NonZero,
                Affine::IDENTITY,
                Color::from_rgb8(200, 30, 60),
                None,
                &band,
                aa,
            );
            let circle = peniko::kurbo::Circle::new((size.0 * 0.37, y + 51.7), 17.3);
            scene.fill(
                Fill::NonZero,
                Affine::IDENTITY,
                Color::from_rgb8(20, 90, 200),
                None,
                &circle,
                aa,
            );
            y += 97.1;
        }
        scene
    }

    /// The pieces cover a texture exactly once apart from their `BAND_PAD` overlaps, none is larger than
    /// `BAND_W` + `BAND_PAD` x `BAND` + `BAND_PAD`, and a 1440x20000 page at 100% is cut into pieces under 8192 px.
    #[test]
    fn pieces_cover_the_texture() {
        assert_eq!(
            pieces(5000, 2100),
            vec![
                (0, 0, BAND_W + BAND_PAD, BAND + BAND_PAD),
                (BAND_W, 0, 5000 - BAND_W, BAND + BAND_PAD),
                (0, BAND, BAND_W + BAND_PAD, BAND + BAND_PAD),
                (BAND_W, BAND, 5000 - BAND_W, BAND + BAND_PAD),
                (0, 2 * BAND, BAND_W + BAND_PAD, 2100 - 2 * BAND),
                (BAND_W, 2 * BAND, 5000 - BAND_W, 2100 - 2 * BAND),
            ]
        );
        for &scale in &SCALES {
            let all = pieces_at((1440.0, 20000.0), scale);
            assert!(all.iter().all(|((_, _, w, h), _)| *w <= 8192 && *h <= 8192));
            let bottom = all.last().unwrap().1;
            assert!((bottom.y1 - 20000.0).abs() <= 1.0 / scale);
        }
    }

    /// Each piece rasterized on its own has the pixels it has in the whole texture.
    #[test]
    fn pieces_match_the_whole_texture() {
        let size = (300.0, 2500.0);
        let scene = stripes(size);
        let whole = bake_one(&scene, size, 1.0);
        let mut worst = 0u8;
        for piece in pieces(whole.width, whole.height) {
            let alone = bake_piece(&scene, 1.0, piece);
            let cut = cut(&whole, piece);
            for (a, b) in alone.data.data().iter().zip(cut.data.data()) {
                worst = worst.max(a.abs_diff(*b));
            }
        }
        assert!(
            worst <= 2,
            "pieces differ from the whole texture by {worst}"
        );
    }

    /// A view across the seams of a screen drawn from its pieces matches the same view drawn from its whole texture,
    /// over a black background that would show through a gap, and the bottom of a 1440x20000 screen is drawn.
    #[test]
    fn seams_do_not_show() {
        let render = |size: (f64, f64), scale: f64, cam: (f64, f64, f64), whole: bool| {
            let scene = stripes(size);
            let rects = [Rect::new(0.0, 0.0, size.0, size.1)];
            let (w, h) = texture_size(size, scale);
            let images: Vec<_> = if whole {
                vec![(bake_one(&scene, size, scale), (0, 0))]
            } else {
                pieces(w, h)
                    .into_iter()
                    .map(|p| (bake_piece(&scene, scale, p), (p.0, p.1)))
                    .collect()
            };
            render_cpu(
                |p| {
                    let texture = |_| images.iter().map(|(i, at)| (Tex::Image(i), scale, *at));
                    draw_board(
                        p,
                        &rects,
                        texture,
                        |_| None,
                        cam,
                        300.0,
                        200.0,
                        Some(Color::BLACK),
                    );
                },
                300,
                200,
            )
        };
        for (scale, zoom) in [(LOD, 0.37), (LOD, 0.9), (1.0, 1.73), (QUARTER, 0.2)] {
            let seam = BAND as f64 / scale;
            let cam = (zoom, 13.3, seam - 77.7 / zoom);
            let (pieces, whole) = (
                render((300.0, 5000.0), scale, cam, false),
                render((300.0, 5000.0), scale, cam, true),
            );
            let row_diff = |y: usize| {
                let at = y * 300 * 4..(y + 1) * 300 * 4;
                let sum: u32 = pieces[at.clone()]
                    .iter()
                    .zip(&whole[at])
                    .map(|(a, b)| a.abs_diff(*b) as u32)
                    .sum();
                sum as f64 / (300.0 * 4.0)
            };
            let worst = (0..200).map(row_diff).fold(0.0, f64::max);
            assert!(
                worst <= 3.0,
                "seam at {scale} shown at {zoom} differs by {worst} per channel"
            );
        }
        let buf = render(
            (1440.0, 20000.0),
            QUARTER,
            (0.2, 0.0, 20000.0 - 600.0),
            false,
        );
        let row = |y: usize| &buf[y * 300 * 4..(y + 1) * 300 * 4];
        assert!(
            row(10).chunks(4).any(|px| px[0] > 100),
            "bottom of a 1440x20000 screen is not drawn"
        );
        assert!(row(190).chunks(4).all(|px| px[..3] == [0, 0, 0]));
    }

    /// Strips reached only by full-width solid fills are blank in their composited color; a strip with a smaller fill
    /// or a stroke is not, and a piece over blank strips of one color is solid and matches its rasterized pixels.
    #[test]
    fn blank_strips_skip_the_background() {
        let size = (300.0, 5000.0);
        let aa = anyrender::AntiAliasing::Enabled;
        let gray = Color::from_rgb8(240, 241, 242);
        let mut scene = Scene::new();
        scene.fill(
            Fill::NonZero,
            Affine::IDENTITY,
            Color::WHITE,
            None,
            &Rect::new(0.0, 0.0, size.0, size.1),
            aa,
        );
        scene.fill(
            Fill::NonZero,
            Affine::IDENTITY,
            gray,
            None,
            &Rect::new(0.0, 0.0, size.0, size.1),
            aa,
        );
        scene.fill(
            Fill::NonZero,
            Affine::IDENTITY,
            Color::BLACK,
            None,
            &Rect::new(10.0, 100.0, 50.0, 140.0),
            aa,
        );
        let line = peniko::kurbo::Line::new((0.0, 3000.0), (300.0, 3000.0));
        scene.stroke(
            &peniko::kurbo::Stroke::new(1.0),
            Affine::IDENTITY,
            Color::BLACK,
            None,
            &line,
            aa,
        );
        let strips = blank_strips(&scene, size);
        assert_eq!(strips.len(), 5);
        assert_eq!(strips[0], None);
        assert_eq!(strips[1], Some(gray));
        assert_eq!(strips[2], None);
        assert_eq!(strips[4], Some(gray));
        let piece = pieces_at(size, LOD)[1];
        assert_eq!(solid_color(&strips, piece.1), None);
        let piece = pieces_at(size, 1.0)[1];
        assert_eq!(solid_color(&strips, piece.1), None);
        let piece = pieces_at(size, 1.0)[3];
        let color = solid_color(&strips, piece.1).unwrap();
        let pixels = bake_piece(&scene, 1.0, piece.0);
        let rgba = color.to_rgba8();
        assert!(
            pixels
                .data
                .data()
                .chunks(4)
                .all(|px| px == [rgba.r, rgba.g, rgba.b, rgba.a])
        );
    }

    /// A page's `QUARTER` pieces are all baked up front, matching [`bake_piece`], except the blank ones; a board at
    /// `QUARTER` zoom draws them without queuing work for the bakers or filling the cache, and they stay with the screen
    /// when the cache is over its budget.
    #[test]
    fn quarter_pieces_are_baked_and_kept() {
        let size = (300.0, 9000.0);
        let aa = anyrender::AntiAliasing::Enabled;
        let mut scene = stripes((300.0, 4000.0));
        scene.fill(
            Fill::NonZero,
            Affine::IDENTITY,
            Color::WHITE,
            None,
            &Rect::new(0.0, 4000.0, size.0, size.1),
            aa,
        );
        let blank = blank_strips(&scene, size);
        let quarter: Vec<_> = quarter_pieces(&scene, size, &blank, None)
            .into_iter()
            .map(|q| q.map(|(image, up)| {
                assert!(up.is_empty());
                image
            }))
            .collect();
        let layout = pieces_at(size, QUARTER);
        assert_eq!(quarter.len(), 3);
        assert!(quarter[0].is_some() && quarter[2].is_none());
        let first = quarter[0].as_ref().unwrap();
        assert_eq!(
            first.data.data(),
            bake_piece(&scene, QUARTER, layout[0].0).data.data()
        );
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let rect = Rect::new(0.0, 0.0, size.0, size.1);
        let cam = (QUARTER, 0.0, 0.0);
        let mut engine = Engine::new(
            &[],
            vec![rect],
            cam,
            800.0,
            3000.0,
            Arc::new(|| {}),
            runtime.handle().clone(),
        );
        let tiny = bake_one(&scene, size, TINY);
        let screen = Baked {
            bands: pieces(tiny.width, tiny.height)
                .into_iter()
                .map(|p| cut(&tiny, p))
                .collect(),
            tiny,
            quarter_up: vec![Vec::new(); quarter.len()],
            quarter,
            glass: None,
            blank,
            scene: Arc::new(scene),
            size,
            animated: false,
        };
        engine.to_screens.send((0, screen)).unwrap();
        engine.paint(&mut Scene::new(), cam, 800.0, 3000.0);
        assert_eq!(engine.loaded(), 1);
        assert!(engine.jobs.0.lock().unwrap().queue.is_empty());
        assert!(engine.bands.is_empty());
        let id = |q: usize| {
            engine.screen(0).unwrap().quarter[q]
                .as_ref()
                .unwrap()
                .data
                .id()
        };
        assert!(engine.resident.contains(&id(0)));
        engine.band_bytes = usize::MAX / 2;
        engine.evict_bands();
        assert!(engine.screen(0).unwrap().quarter[1].is_some());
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

    /// Writes `html` to a fresh file under the temporary folder and returns its `file:` URL.
    fn page(name: &str, html: &str) -> Url {
        let path = std::env::temp_dir().join(format!("anyfeedback-board-{name}-{}.html", std::process::id()));
        std::fs::write(&path, html).unwrap();
        Url::from_file_path(path).unwrap()
    }

    #[test]
    fn an_element_box_is_where_the_selector_lays_out() {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let handle = runtime.handle().clone();
        let url = page("boxed", "<body style='margin:0'><div style='height:100px'></div><p id=b style='margin:0 0 0 10px;width:50px;height:20px'></p></body>");
        let (found, none, bad) = std::thread::spawn(move || {
            let _g = handle.enter();
            let doc = load(&url, (200.0, 400.0));
            (element_box(&doc, "#b"), element_box(&doc, "img"), element_box(&doc, "[[["))
        })
        .join()
        .unwrap();
        assert_eq!(found, Some(Rect::new(10.0, 100.0, 60.0, 120.0)));
        assert_eq!((none, bad), (None, None));
    }

    #[test]
    fn a_wheel_scrolls_the_box_under_it_then_the_page() {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let handle = runtime.handle().clone();
        let tall = page("tall", "<body style='margin:0'><div id=box style='height:100px;overflow:auto'><div style='height:300px'></div></div><div style='height:900px'></div></body>");
        let size = (200.0, 400.0);
        let (inner, page_y, end) = std::thread::spawn(move || {
            let _g = handle.enter();
            let mut doc = load(&tall, size);
            let inner = |doc: &HtmlDocument| {
                let d = doc.as_ref();
                d.get_element_by_id("box").map(|id| d.get_node(id).unwrap().scroll_offset().y).unwrap()
            };
            scroll_at(&mut doc, (10.0, 50.0), 0.0, 150.0);
            let first = inner(&doc);
            scroll_at(&mut doc, (10.0, 300.0), 0.0, 250.0);
            let page_y = doc.as_ref().viewport_scroll().y;
            scroll_at(&mut doc, (10.0, 300.0), 0.0, 5000.0);
            (first, page_y, doc.as_ref().viewport_scroll().y)
        })
        .join()
        .unwrap();
        assert_eq!((inner, page_y, end), (150.0, 250.0, 600.0));
    }

    #[test]
    fn a_scrolled_live_screen_shows_the_part_scrolled_to() {
        let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build().unwrap();
        let tall = page("scrolled", "<body style='margin:0'><div style='height:100px;background:#f00'></div><div style='height:400px;background:#00f'></div></body>");
        let view = Arc::new(Mutex::new(View { cam: (1.0, 0.0, 0.0), w: 200.0, h: 100.0, go: true, stop: false }));
        let live = spawn_live(tall, Rect::new(0.0, 0.0, 200.0, 100.0), view, Arc::new(|| {}), runtime.handle().clone());
        let top = |live: &Live| {
            live.frame.lock().unwrap().clone().and_then(|f| f.sheets[0].as_ref().map(|(image, _)| image.data.data()[..4].to_vec()))
        };
        let until = Instant::now() + Duration::from_secs(10);
        while top(&live).is_none() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(top(&live), Some(vec![255, 0, 0, 255]));
        live.scroll((10.0, 10.0), 0.0, 150.0);
        let until = Instant::now() + Duration::from_secs(10);
        while top(&live) != Some(vec![0, 0, 255, 255]) && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(top(&live), Some(vec![0, 0, 255, 255]));
    }

    #[test]
    fn a_screen_scrolled_on_the_board_plays_scrolled_even_without_animations() {
        let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build().unwrap();
        let tall = page("board-scroll", "<body style='margin:0'><div style='height:100px;background:#f00'></div><div style='height:400px;background:#00f'></div></body>");
        let rect = Rect::new(0.0, 0.0, 200.0, 100.0);
        let mut engine = Engine::new(&[tall], vec![rect], (0.3, 0.0, 0.0), 200.0, 100.0, Arc::new(|| {}), runtime.handle().clone());
        let until = Instant::now() + Duration::from_secs(10);
        while engine.loaded() == 0 && Instant::now() < until {
            engine.paint(&mut Scene::new(), (0.3, 0.0, 0.0), 200.0, 100.0);
            std::thread::sleep(Duration::from_millis(10));
        }
        engine.paint(&mut Scene::new(), (0.3, 0.0, 0.0), 200.0, 100.0);
        assert!(engine.live.is_empty());
        engine.scroll(0, (10.0, 10.0), 0.0, 150.0);
        let top = |engine: &Engine| {
            engine.live.get(&0).and_then(|l| l.frame.lock().unwrap().clone()).and_then(|f| f.sheets[0].as_ref().map(|(image, _)| image.data.data()[..4].to_vec()))
        };
        let until = Instant::now() + Duration::from_secs(10);
        while top(&engine) != Some(vec![0, 0, 255, 255]) && Instant::now() < until {
            engine.paint(&mut Scene::new(), (0.3, 0.0, 0.0), 200.0, 100.0);
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(top(&engine), Some(vec![0, 0, 255, 255]));
    }

    #[test]
    fn live_piece_is_the_part_in_view_at_the_texture_scale() {
        let rect = Rect::new(100.0, 100.0, 1540.0, 1000.0);
        assert_eq!(live_piece(rect, (0.2, 0.0, 0.0), 400.0, 300.0), Some((0.25, (0, 0, 360, 225))));
        assert_eq!(live_piece(rect, (2.0, 200.0, 200.0), 400.0, 300.0), Some((2.0, (200, 200, 400, 300))));
        assert_eq!(live_piece(rect, (1.0, 5000.0, 0.0), 400.0, 300.0), None);
    }

    #[test]
    fn an_endless_animation_marks_the_screen_animated_and_plays_frames() {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let _guard = runtime.enter();
        let moving = page("moving", "<style>@keyframes m{to{transform:translateX(100px)}}div{width:20px;height:20px;background:red;animation:m 1s linear infinite}</style><div></div>");
        let still = page("still", "<div style='width:20px;height:20px;background:red'></div>");
        let size = (200.0, 100.0);
        let handle = runtime.handle().clone();
        let (a, b) = std::thread::spawn({
            let (moving, still) = (moving.clone(), still.clone());
            move || {
                let _g = handle.enter();
                (baked(&mut load(&moving, size), size).animated, baked(&mut load(&still, size), size).animated)
            }
        })
        .join()
        .unwrap();
        assert!(a);
        assert!(!b);
        let frames = Arc::new(Mutex::new(0usize));
        let count = frames.clone();
        let view = Arc::new(Mutex::new(View { cam: (1.0, 0.0, 0.0), w: 200.0, h: 100.0, go: true, stop: false }));
        let live = spawn_live(moving, Rect::new(0.0, 0.0, 200.0, 100.0), view, Arc::new(move || *count.lock().unwrap() += 1), runtime.handle().clone());
        let until = Instant::now() + Duration::from_secs(10);
        while *frames.lock().unwrap() < 3 && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(*frames.lock().unwrap() >= 3);
        let frame = live.frame.lock().unwrap().clone().unwrap();
        assert_eq!((frame.scale, frame.at, frame.size, frame.sheets.len()), (1.0, (0, 0), (200, 100), 1));
    }
}