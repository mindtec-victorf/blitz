use anyfeedback_board::{bake_piece, damage, open, paint_within};
use peniko::kurbo::Rect;
use std::{io::Write, time::{Duration, Instant}};

/// Opens the page given as `live_probe <url> <width> <height> <secs> <y0> <y1> <out.ppm>` as the live thread does,
/// for `secs` seconds, once every 16 ms, resolves it and rasterizes the rows `y0..y1` again where its display list changed
/// (the whole piece every frame when `FULL` is set), prints the mean time of each step, the share of pixels painted and
/// how far the last frame is from painting it whole, and writes the whole painting as a PPM image.
fn main() {
    let a: Vec<String> = std::env::args().collect();
    let (w, h, secs): (f64, f64, f64) = (a[2].parse().unwrap(), a[3].parse().unwrap(), a[4].parse().unwrap());
    let (y0, y1): (u32, u32) = (a[5].parse().unwrap(), a[6].parse().unwrap());
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
    let _g = rt.enter();
    let (mut doc, _) = open(&url::Url::parse(&a[1]).unwrap(), (w, h), Duration::from_secs(5));
    let start = Instant::now();
    let seen = Rect::new(0.0, y0 as f64, w, y1 as f64);
    let piece = (0, y0, w as u32, y1 - y0);
    let partial = std::env::var("FULL").is_err();
    let (mut frames, mut changed, mut res, mut rec, mut pnt, mut px) = (0u32, 0u32, 0.0, 0.0, 0.0, 0u64);
    let mut last: Option<(anyfeedback_board::anyrender::Scene, Vec<u8>)> = None;
    while start.elapsed().as_secs_f64() < secs {
        let t = Instant::now();
        doc.as_mut().resolve(start.elapsed().as_secs_f64());
        let t1 = Instant::now();
        let scene = paint_within(&mut doc, (w, h), seen);
        let t2 = Instant::now();
        let areas = last.as_ref().filter(|_| partial).and_then(|(old, _)| damage::changed_area(old, &scene));
        let pixels = match (areas, last.take()) {
            (Some(a), Some((_, mut pixels))) => {
                if !a.is_empty() { changed += 1; }
                px += damage::repaint(&mut pixels, piece.2, piece.3, &scene, 1.0, (0, y0), &a);
                pixels
            }
            _ => { changed += 1; px += (piece.2 * piece.3) as u64; bake_piece(&scene, 1.0, piece).data.data().to_vec() }
        };
        last = Some((scene, pixels));
        res += (t1 - t).as_secs_f64();
        rec += (t2 - t1).as_secs_f64();
        pnt += t2.elapsed().as_secs_f64();
        frames += 1;
        std::thread::sleep(Duration::from_millis(16).saturating_sub(t.elapsed()));
    }
    let n = frames as f64;
    println!("quadros {frames} (mudaram {changed})  resolve {:.1} ms  record {:.1} ms  raster {:.2} ms  pixels/quadro {:.0}%", res * 1e3 / n, rec * 1e3 / n, pnt * 1e3 / n, px as f64 / n / (piece.2 * piece.3) as f64 * 100.0);
    let (scene, pixels) = last.unwrap();
    let whole = bake_piece(&scene, 1.0, piece);
    let diff = whole.data.data().iter().zip(&pixels).filter(|(a, b)| a.abs_diff(**b) > 2).count();
    println!("bytes diferentes da pintura completa: {diff}");
    let img = whole;
    let mut f = std::fs::File::create(&a[7]).unwrap();
    write!(f, "P6 {} {} 255\n", img.width, img.height).unwrap();
    let px: Vec<u8> = img.data.data().chunks(4).flat_map(|p| [p[0], p[1], p[2]]).collect();
    f.write_all(&px).unwrap();
}
