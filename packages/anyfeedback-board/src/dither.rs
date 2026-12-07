use anyrender::PaintScene;
use peniko::kurbo::{Affine, Rect};
use peniko::{Blob, ImageAlphaType, ImageBrush, ImageData, ImageFormat, ImageQuality, ImageSampler};

const FPS: f64 = 20.0;
const FRAMES: usize = 80;
const BAYER: [u8; 64] = [
    0, 32, 8, 40, 2, 34, 10, 42, 48, 16, 56, 24, 50, 18, 58, 26, 12, 44, 4, 36, 14, 46, 6, 38, 60, 28, 52, 20, 62, 30, 54, 22, 3, 35, 11, 43, 1, 33, 9,
    41, 51, 19, 59, 27, 49, 17, 57, 25, 15, 47, 7, 39, 13, 45, 5, 37, 63, 31, 55, 23, 61, 29, 53, 21,
];

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Style {
    Scan,
    Sonar,
    Rain,
}

pub struct Dither {
    landscape: Vec<ImageData>,
    portrait: Vec<ImageData>,
}

/// Pseudo-random value in 0..1 for `n`, the same hash the web canvas uses.
fn hash(n: f64) -> f64 {
    let x = (n * 12.9898).sin() * 43758.5453;
    x - x.floor()
}

/// Brightness (0 to 1) of the cell at `u`, `v` (0 to 1 across and down the screen) at `t` seconds: a soft band sweeping
/// down for `Scan`, three rings growing from just above the centre for `Sonar`, and falling streaks per column for `Rain`.
fn field(style: Style, u: f64, v: f64, t: f64) -> f64 {
    match style {
        Style::Sonar => {
            let (dx, dy) = ((u - 0.5) * 1.5, v - 0.42);
            let d = (dx * dx + dy * dy).sqrt();
            (0..3)
                .map(|k| {
                    let r = ((t * 0.5 + k as f64 / 3.0) % 1.0) * 1.15;
                    (-(d - r).powi(2) * 340.0).exp() * (1.0 - r / 1.15)
                })
                .sum::<f64>()
                * 1.1
        }
        Style::Rain => {
            let col = (u * 70.0).floor();
            let speed = 0.25 * (1.0 + (hash(col + 1.0) * 2.7).floor());
            let head = ((t * speed + hash(col * 7.13)) % 1.0) * 1.5 - 0.25;
            if v <= head { (-(head - v) * 7.0).exp() * (0.55 + 0.45 * hash(col * 3.7)) } else { 0.0 }
        }
        Style::Scan => {
            let band = (t * 0.325) % 1.3 - 0.15;
            let d = v - band;
            (-d * d * 260.0).exp() * 0.8 * (0.75 + 0.25 * (u * 18.0 + t * std::f64::consts::PI).sin())
        }
    }
}

/// Frame `i` of the 4 second loop as a `w` x `h` premultiplied RGBA image of the ordered (Bayer 8x8) dither: cells whose
/// brightness beats their threshold are rgba(13, 153, 255, 150), laid over a white veil whose alpha swings between 0 and
/// 0.5 once per loop.
fn frame(style: Style, w: usize, h: usize, i: usize) -> ImageData {
    let t = i as f64 / FPS;
    let veil = 0.25 - 0.25 * (std::f64::consts::TAU * i as f64 / FRAMES as f64).cos();
    let dot = 150.0 / 255.0;
    let lit = [13.0, 153.0, 255.0].map(|c: f64| (c * dot + 255.0 * veil * (1.0 - dot)).round() as u8);
    let lit_a = ((dot + veil * (1.0 - dot)) * 255.0).round() as u8;
    let bare = (255.0 * veil).round() as u8;
    let mut px = Vec::with_capacity(w * h * 4);
    for y in 0..h {
        let row = (y & 7) << 3;
        for x in 0..w {
            let th = (BAYER[row | (x & 7)] as f64 + 0.5) / 64.0;
            if field(style, x as f64 / w as f64, y as f64 / h as f64, t) > th {
                px.extend_from_slice(&[lit[0], lit[1], lit[2], lit_a]);
            } else {
                px.extend_from_slice(&[bare, bare, bare, bare]);
            }
        }
    }
    ImageData { data: Blob::from(px), format: ImageFormat::Rgba8, alpha_type: ImageAlphaType::AlphaPremultiplied, width: w as u32, height: h as u32 }
}

impl Dither {
    /// Precomputes the overlay shown over a screen while an agent works on it: the 80 frames (20 per second, 4 second
    /// loop) of `style` in both orientations, 240x150 for landscape screens and 120x240 for portrait ones.
    pub fn new(style: Style) -> Self {
        Dither {
            landscape: (0..FRAMES).map(|i| frame(style, 240, 150, i)).collect(),
            portrait: (0..FRAMES).map(|i| frame(style, 120, 240, i)).collect(),
        }
    }
}

/// Paints the frame of `dither` due at `secs` seconds over every screen `k` of `rects` (board units) for which
/// `working(k)` is true and that the camera `cam` = (zoom, left, top) shows in a `view_w` x `view_h` view, stretched over
/// the whole screen with nearest-neighbour sampling so its cells stay square; portrait screens use the portrait frames.
/// Returns how many were painted.
pub fn draw(painter: &mut impl PaintScene, rects: &[Rect], working: impl Fn(usize) -> bool, dither: &Dither, cam: (f64, f64, f64), view_w: f64, view_h: f64, secs: f64) -> usize {
    let (zoom, px, py) = cam;
    let i = (secs * FPS).floor() as usize % FRAMES;
    let mut n = 0;
    for (k, r) in rects.iter().enumerate() {
        let (x, y) = ((r.x0 - px) * zoom, (r.y0 - py) * zoom);
        if !working(k) || x > view_w || y > view_h || x + r.width() * zoom < 0.0 || y + r.height() * zoom < 0.0 {
            continue;
        }
        let image = if r.height() > r.width() { &dither.portrait[i] } else { &dither.landscape[i] };
        let sampler = ImageSampler { quality: ImageQuality::Low, ..Default::default() };
        let scale = Affine::scale_non_uniform(r.width() * zoom / image.width as f64, r.height() * zoom / image.height as f64);
        painter.draw_image(ImageBrush { image, sampler }, Affine::translate((x, y)) * scale);
        n += 1;
    }
    n
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The scan band lights cells near its centre and none far from it, and frames have the requested size.
    #[test]
    fn scan_frame_lights_the_band() {
        let f = frame(Style::Scan, 240, 150, 10);
        assert_eq!((f.width, f.height), (240, 150));
        let band = ((10.0 / FPS) * 0.325) % 1.3 - 0.15;
        let row = |y: usize| f.data.data()[y * 240 * 4..(y + 1) * 240 * 4].chunks(4).filter(|p| p[1] > p[0]).count();
        assert!(row((band * 150.0) as usize) > 60);
        assert_eq!(row(((band + 0.4) * 150.0).min(149.0) as usize), 0);
    }
}
