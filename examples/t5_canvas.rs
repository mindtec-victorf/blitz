#[path = "common/board.rs"]
mod board;

use anyrender::{ImageRenderer, Scene};
use anyrender_vello::VelloImageRenderer;
use anyrender_vello_cpu::VelloCpuImageRenderer;
use board::{LOD, bake, board_size, draw_board, grid, record, sweep_camera};
use std::{path::Path, time::Instant};

const VW: u32 = 1920;
const VH: u32 = 1080;

/// Renders `frames` camera frames of the board with renderer `R` (using baked textures `lod` when given), writing the first, middle and last frame as
/// `<out>/<tag>-<n>.png` and printing `tag,frames,avg_ms,p95_ms,max_ms,avg_screens_drawn`.
fn bench<R: ImageRenderer>(
    tag: &str,
    scenes: &[Scene],
    lod: Option<&[peniko::ImageData]>,
    frames: usize,
    out: &Path,
) {
    let origins = grid(scenes.len());
    let (bw, bh) = board_size(&origins, &[]);
    let mut r = R::new(VW, VH);
    let mut buf = Vec::new();
    let mut times = Vec::new();
    let mut drawn_total = 0;
    for i in 0..frames {
        let cam = sweep_camera(i as f64 / frames as f64, bw, bh, VW as f64, VH as f64);
        let t = Instant::now();
        let mut drawn = 0;
        let texture = |k: usize| lod.filter(|_| cam.0 <= LOD).map(|t| (anyfeedback_board::Tex::Image(&t[k]), LOD, (0, 0)));
        r.render_to_vec(|p| drawn = draw_board(p, &origins, texture, |k| scenes.get(k), cam, VW as f64, VH as f64), &mut buf);
        times.push(t.elapsed().as_secs_f64() * 1000.0);
        drawn_total += drawn;
        if i == 0 || i == frames / 2 || i == frames - 1 {
            let mut enc = png::Encoder::new(
                std::fs::File::create(out.join(format!("{tag}-{i}.png"))).unwrap(),
                VW,
                VH,
            );
            enc.set_color(png::ColorType::Rgba);
            enc.set_depth(png::BitDepth::Eight);
            enc.write_header().unwrap().write_image_data(&buf).unwrap();
        }
    }
    let warm = &mut times[2..].to_vec();
    warm.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let avg = warm.iter().sum::<f64>() / warm.len() as f64;
    println!(
        "{tag},{frames},{avg:.1},{:.1},{:.1},{:.1}",
        warm[warm.len() * 95 / 100],
        warm[warm.len() - 1],
        drawn_total as f64 / frames as f64
    );
}

/// Runs `t5_canvas <out_dir> <frames> <file.html>...`: records each screen's display list once (printing load
/// time), then benchmarks pan/zoom over a board of all screens on the GPU (Vello) and on the CPU (Vello CPU), first replaying
/// display lists at every zoom and then with textures baked at `LOD` scale for zoomed-out frames,
/// reporting per-frame times including readback of the 1920x1080 frame.
fn main() {
    let args: Vec<String> = std::env::args().collect();
    let out = Path::new(&args[1]);
    std::fs::create_dir_all(out).unwrap();
    let frames: usize = args[2].parse().unwrap();
    let rt = tokio::runtime::Runtime::new().unwrap();
    let _guard = rt.enter();
    let t = Instant::now();
    let scenes: Vec<Scene> = args[3..]
        .iter()
        .map(|f| record(&Path::new(f).canonicalize().unwrap()))
        .collect();
    println!(
        "loaded_and_recorded,{},{:.0}ms",
        scenes.len(),
        t.elapsed().as_secs_f64() * 1000.0
    );
    println!("renderer,frames,avg_ms,p95_ms,max_ms,avg_screens_drawn");
    bench::<VelloImageRenderer>("gpu", &scenes, None, frames, out);
    bench::<VelloCpuImageRenderer>("cpu", &scenes, None, frames.min(30), out);
    let t = Instant::now();
    let tex = bake(&scenes);
    println!(
        "baked_textures,{},{:.0}ms",
        tex.len(),
        t.elapsed().as_secs_f64() * 1000.0
    );
    bench::<VelloImageRenderer>("gpu_lod", &scenes, Some(&tex), frames, out);
    bench::<VelloCpuImageRenderer>("cpu_lod", &scenes, Some(&tex), frames.min(30), out);
}
