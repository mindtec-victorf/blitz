use anyrender::{AntiAliasing, PaintScene as _, render_to_buffer};
use anyrender_vello_cpu::VelloCpuImageRenderer;
use blitz_dom::{Document as _, DocumentConfig, util::Color};
use blitz_paint::paint_scene;
use blitz_traits::events::{DomEvent, EventDispatchSource};
use blitz_traits::shell::{ColorScheme, Viewport};
use blitz_vibey_script::ScriptDocument;
use keyboard_types::Modifiers;
use peniko::Fill;
use peniko::kurbo::Rect;
use std::{
    fs::File,
    path::Path,
    time::{Duration, Instant},
};

/// Paints `doc` at `width` x `height` (scale 1, white background) and writes it as an RGBA PNG to `out`.
fn shot(doc: &mut ScriptDocument, width: u32, height: u32, out: &Path) {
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
            paint_scene(scene, &mut doc.inner_mut(), 1.0, width, height, 0, 0);
        },
        width,
        height,
    );
    let mut enc = png::Encoder::new(File::create(out).unwrap(), width, height);
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    enc.write_header()
        .unwrap()
        .write_image_data(&buffer)
        .unwrap();
}

/// Advances the document's single virtual clock by `ms` milliseconds from `*now_ms`: fires every JS timer due on
/// the way (resolving style and layout at each timer's time) and ends with style and layout resolved at the new
/// time, so CSS animations and transitions sit exactly `ms` further along. Updates `*now_ms`.
fn advance(doc: &mut ScriptDocument, origin: Instant, now_ms: &mut f64, ms: f64) {
    let end = *now_ms + ms.max(0.0);
    while let Some(due) = doc.next_timer_deadline() {
        let due_ms = (due - origin).as_secs_f64() * 1000.0;
        if due_ms > end {
            break;
        }
        doc.advance_clock_to(due);
        doc.poll(None);
        doc.inner_mut().resolve(due_ms.max(*now_ms) / 1000.0);
    }
    doc.advance_clock_to(origin + Duration::from_secs_f64(end / 1000.0));
    doc.poll(None);
    doc.inner_mut().resolve(end / 1000.0);
    *now_ms = end;
}

/// Writes a JSON string literal for `s` (quotes, backslashes and control characters escaped).
fn json(s: &str) -> String {
    let mut o = String::from("\"");
    for c in s.chars() {
        match c {
            '"' => o.push_str("\\\""),
            '\\' => o.push_str("\\\\"),
            c if (c as u32) < 0x20 => o.push_str(&format!("\\u{:04x}", c as u32)),
            c => o.push(c),
        }
    }
    o.push('"');
    o
}

/// Runs `script_shot <out_dir> <width> <height> <file.html> [step...]`, a capture driver for agents. The page
/// loads with its scripts executed by the Boa engine on one virtual clock that drives JS timers and CSS
/// animations together, starting at 0 ms; nothing advances unless a step says so. Steps run in order:
/// - `wait:<ms>`: advance the clock, firing due timers and moving animations and transitions forward.
/// - `settle`: advance timer by timer until no timer is due within the next 10 s, then 2000 ms more.
/// - `click:<selector>`: synthetic click at the centre of the first match, then style and layout at the current time.
/// - `waitfor:<selector>[@<max_ms>]`: advance in 50 ms ticks until the selector matches (default max 5000 ms).
/// - `eval:<js>`: run JavaScript in the page, then style and layout at the current time.
/// - `shot:<name>`: paint the viewport to `<out_dir>/<name>.png` at the current time.
/// With no `shot` step, `settle` and `shot:<stem>` run at the end. Prints one JSON object per line: `load`, one
/// per step (`op`, `arg`, `t_ms` virtual time after the step, `wall_ms`, `ok`, plus `file` for shots), then
/// `js_error` and `console` records. A step that fails (no match, timeout) reports `ok:false` and the run goes on.
fn main() {
    let args: Vec<String> = std::env::args().collect();
    let out_dir = Path::new(&args[1]);
    let width: u32 = args[2].parse().unwrap();
    let height: u32 = args[3].parse().unwrap();
    std::fs::create_dir_all(out_dir).unwrap();
    let path = Path::new(&args[4]).canonicalize().unwrap();
    let stem = path.file_stem().unwrap().to_string_lossy().to_string();
    let html = std::fs::read_to_string(&path).unwrap();
    let wall = Instant::now();
    let mut doc = ScriptDocument::from_html(
        &html,
        DocumentConfig {
            base_url: Some(url::Url::from_file_path(&path).unwrap().to_string()),
            viewport: Some(Viewport::new(width, height, 1.0, ColorScheme::Light)),
            ..Default::default()
        },
    )
    .without_timer_thread()
    .with_virtual_time();
    let origin = doc.clock_now();
    let mut now = 0.0;
    doc.execute_scripts();
    doc.inner_mut().resolve(0.0);
    println!(
        "{{\"op\":\"load\",\"t_ms\":0,\"wall_ms\":{:.1}}}",
        wall.elapsed().as_secs_f64() * 1000.0
    );
    let mut steps: Vec<String> = args[5..].to_vec();
    if !steps.iter().any(|s| s.starts_with("shot:")) {
        steps.push("settle".into());
        steps.push(format!("shot:{stem}"));
    }
    for step in &steps {
        let wall = Instant::now();
        let (op, arg) = step.split_once(':').unwrap_or((step.as_str(), ""));
        let mut ok = true;
        let mut extra = String::new();
        match op {
            "wait" => advance(&mut doc, origin, &mut now, arg.parse().unwrap_or(0.0)),
            "settle" => {
                while let Some(due) = doc.next_timer_deadline() {
                    let due_ms = (due - origin).as_secs_f64() * 1000.0;
                    if due_ms > now + 10_000.0 {
                        break;
                    }
                    let step = due_ms - now;
                    advance(&mut doc, origin, &mut now, step);
                }
                advance(&mut doc, origin, &mut now, 2000.0);
            }
            "click" => {
                let hit = doc.inner().query_selector(arg).ok().flatten();
                match hit {
                    Some(id) => {
                        let data = doc
                            .inner()
                            .get_node(id)
                            .unwrap()
                            .synthetic_click_event(Modifiers::empty());
                        doc.dispatch_dom_event(DomEvent::new(
                            id,
                            data,
                            EventDispatchSource::UserAgent,
                        ));
                        doc.inner_mut().resolve(now / 1000.0);
                    }
                    None => ok = false,
                }
            }
            "waitfor" => {
                let (sel, max) = arg
                    .rsplit_once('@')
                    .map_or((arg, 5000.0), |(s, m)| (s, m.parse().unwrap_or(5000.0)));
                let limit = now + max;
                ok = false;
                loop {
                    if doc.inner().query_selector(sel).ok().flatten().is_some() {
                        ok = true;
                        break;
                    }
                    if now >= limit {
                        break;
                    }
                    advance(&mut doc, origin, &mut now, 50.0);
                }
            }
            "eval" => {
                doc.eval(arg);
                doc.inner_mut().resolve(now / 1000.0);
            }
            "shot" => {
                let file = out_dir.join(format!("{arg}.png"));
                shot(&mut doc, width, height, &file);
                extra = format!(",\"file\":{}", json(&file.display().to_string()));
            }
            _ => ok = false,
        }
        println!(
            "{{\"op\":{},\"arg\":{},\"t_ms\":{:.0},\"wall_ms\":{:.1},\"ok\":{}{}}}",
            json(op),
            json(arg),
            now,
            wall.elapsed().as_secs_f64() * 1000.0,
            ok,
            extra
        );
    }
    for e in doc.take_js_errors() {
        println!("{{\"op\":\"js_error\",\"message\":{}}}", json(&e));
    }
    for m in doc.take_messages() {
        println!("{{\"op\":\"console\",\"message\":{}}}", json(&m));
    }
}
