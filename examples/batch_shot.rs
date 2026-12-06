use anyrender::{AntiAliasing, PaintScene as _, render_to_buffer};
use anyrender_vello_cpu::VelloCpuImageRenderer;
use blitz_dom::{DocumentConfig, util::Color};
use blitz_html::HtmlDocument;
use blitz_net::Provider;
use blitz_paint::paint_scene;
use blitz_traits::shell::{ColorScheme, Viewport};
use peniko::Fill;
use peniko::kurbo::Rect;
use std::{fs::File, path::Path, sync::Arc, time::Instant};

/// Renders each local HTML file given as `batch_shot <out_dir> <width> <height> <file.html>...`
/// to a viewport-sized `<out_dir>/<stem>.png` (linked stylesheets resolve against the file's own
/// `file://` URL), with CSS animations and transitions advanced to `SETTLE` seconds (env, default 0), and prints `file,parse_ms,assets_ms,resolve_ms,paint_ms,total_ms,doc_height` per file.
fn main() {
    let args: Vec<String> = std::env::args().collect();
    let out_dir = Path::new(&args[1]);
    let width: u32 = args[2].parse().unwrap();
    let height: u32 = args[3].parse().unwrap();
    let settle: f64 = std::env::var("SETTLE")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(0.0);
    std::fs::create_dir_all(out_dir).unwrap();
    let rt = tokio::runtime::Runtime::new().unwrap();
    let _guard = rt.enter();
    println!("file,parse_ms,assets_ms,resolve_ms,paint_ms,total_ms,doc_height");
    for file in &args[4..] {
        let path = Path::new(file).canonicalize().unwrap();
        let t0 = Instant::now();
        let html = std::fs::read_to_string(&path).unwrap();
        let base = url::Url::from_file_path(&path).unwrap().to_string();
        let net = Arc::new(Provider::new(None));
        let mut doc = HtmlDocument::from_html(
            &html,
            DocumentConfig {
                base_url: Some(base),
                net_provider: Some(Arc::clone(&net) as _),
                viewport: Some(Viewport::new(width, height, 1.0, ColorScheme::Light)),
                ..Default::default()
            },
        );
        let t1 = Instant::now();
        loop {
            doc.resolve(0.0);
            if net.is_empty() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        let t2 = Instant::now();
        doc.as_mut().resolve(0.0);
        doc.as_mut().resolve(settle);
        let t3 = Instant::now();
        let doc_height = doc.as_ref().root_element().final_layout().size.height;
        let buffer = render_to_buffer::<VelloCpuImageRenderer, _>(
            |scene| {
                scene.fill(
                    Fill::NonZero,
                    Default::default(),
                    Color::WHITE,
                    Default::default(),
                    &Rect::new(0.0, 0.0, width as f64, height as f64),
                    AntiAliasing::Enabled,
                );
                paint_scene(scene, doc.as_mut(), 1.0, width, height, 0, 0);
            },
            width,
            height,
        );
        let t4 = Instant::now();
        let stem = path.file_stem().unwrap().to_string_lossy();
        let mut enc = png::Encoder::new(
            File::create(out_dir.join(format!("{stem}.png"))).unwrap(),
            width,
            height,
        );
        enc.set_color(png::ColorType::Rgba);
        enc.set_depth(png::BitDepth::Eight);
        enc.write_header()
            .unwrap()
            .write_image_data(&buffer)
            .unwrap();
        let ms = |a: Instant, b: Instant| (b - a).as_secs_f64() * 1000.0;
        println!(
            "{},{:.1},{:.1},{:.1},{:.1},{:.1},{:.0}",
            path.display(),
            ms(t0, t1),
            ms(t1, t2),
            ms(t2, t3),
            ms(t3, t4),
            ms(t0, t4),
            doc_height
        );
    }
}
