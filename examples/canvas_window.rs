#[path = "common/board.rs"]
mod board;

use anyrender::{PaintScene, Scene, WindowRenderer};
use anyrender_vello_gpu::VelloGpuWindowRenderer as VelloWindowRenderer;
use blitz_dom::BaseDocument;
use blitz_html::HtmlDocument;
use anyfeedback_board::{View, spawn_loaders};
use board::{
    BOARD, Baked, Engine, fh, FW, board_size, css_path, draw_board, draw_flow, file_url, flow, grid, label, label_image, load, rects, save_local, save_png,
    stress_camera, sweep_camera,
};
use peniko::kurbo::{Affine, Circle, Rect};
use peniko::{Color, Fill};
use peniko::ImageData;
use std::collections::HashMap;
use std::sync::mpsc::channel;
use std::sync::Mutex;
use std::{path::Path, sync::Arc, time::{Duration, Instant}};
use winit::application::ApplicationHandler;
use winit::dpi::{PhysicalPosition, PhysicalSize};
use winit::event::{ElementState, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, EventLoop};
use winit::keyboard::ModifiersState;
use winit::window::{Window, WindowAttributes, WindowId};

const MIN_ZOOM: f64 = 0.02;
const MAX_ZOOM: f64 = 4.0;
const LINE_PX: f64 = 40.0;
const SWEEP_SECS: f64 = 20.0;
const CLICK_SLOP: f64 = 4.0;
const PIN_RADIUS: f64 = 8.0;

struct Camera {
    zoom: f64,
    x: f64,
    y: f64,
}

impl Camera {
    /// Multiplies the zoom (window pixels per board unit) by `factor`, clamped to `MIN_ZOOM..=MAX_ZOOM`,
    /// keeping the board point under the window pixel `(ax, ay)` fixed.
    fn zoom_at(&mut self, factor: f64, ax: f64, ay: f64) {
        let zoom = (self.zoom * factor).clamp(MIN_ZOOM, MAX_ZOOM);
        self.x += ax / self.zoom - ax / zoom;
        self.y += ay / self.zoom - ay / zoom;
        self.zoom = zoom;
    }

    /// Moves the view by `(dx, dy)` window pixels, so the board follows the pointer: the board point shown
    /// at the window's top-left corner, `(x, y)`, shifts the other way.
    fn pan(&mut self, dx: f64, dy: f64) {
        self.x -= dx / self.zoom;
        self.y -= dy / self.zoom;
    }

    /// The camera that fits a `board_w` x `board_h` board, centered, inside a `w` x `h` window with a 5%
    /// margin.
    fn fit(board_w: f64, board_h: f64, w: f64, h: f64) -> Self {
        let zoom = (w / board_w).min(h / board_h) * 0.95;
        Self {
            zoom,
            x: -(w / zoom - board_w) / 2.0,
            y: -(h / zoom - board_h) / 2.0,
        }
    }
}

struct Pin {
    screen: usize,
    x: f64,
    y: f64,
}

struct Canvas {
    files: Vec<String>,
    origins: Vec<(f64, f64)>,
    flow: Option<(std::path::PathBuf, Vec<String>)>,
    moving: Option<usize>,
    edges: Vec<(usize, usize)>,
    edge_labels: Vec<Option<Scene>>,
    decisions: Vec<(peniko::kurbo::Rect, Scene)>,
    anchors: Vec<Option<usize>>,
    labels: Vec<ImageData>,
    docs: HashMap<usize, HtmlDocument>,
    pins: Vec<Pin>,
    press: Option<PhysicalPosition<f64>>,
    engine: Engine,
    loaded: usize,
    window: Option<Arc<dyn Window>>,
    renderer: VelloWindowRenderer,
    camera: Option<Camera>,
    size: PhysicalSize<u32>,
    pointer: PhysicalPosition<f64>,
    dragging: bool,
    modifiers: ModifiersState,
    animate: bool,
    stress: bool,
    still: bool,
    dither: Option<(anyfeedback_board::dither::Dither, usize)>,
    frames: u32,
    frame_ms: f64,
    worst_ms: f64,
    gaps: Vec<f64>,
    slow: u32,
    last_frame: Option<Instant>,
    frame_interval: Option<Duration>,
    slot: Option<Instant>,
    since: Instant,
    started: Instant,
    first: bool,
}

/// The screen under window pixel `(wx, wy)` for camera `cam` on a board whose screens have their top-left
/// corners at `origins`, with the point in that screen's CSS pixels, or `None` over the gaps between screens.
/// Where screens overlap, the one drawn last wins.
fn screen_at(origins: &[(f64, f64)], cam: (f64, f64, f64), wx: f64, wy: f64) -> Option<(usize, f64, f64)> {
    let (zoom, px, py) = cam;
    let (bx, by) = (px + wx / zoom, py + wy / zoom);
    (0..origins.len()).rev().find_map(|k| {
        let (x, y) = origins[k];
        let (lx, ly) = (bx - x, by - y);
        (lx >= 0.0 && ly >= 0.0 && lx < FW && ly < fh()).then_some((k, lx, ly))
    })
}

impl Canvas {
    /// Pins the element under window pixel `at`: finds the screen and its CSS point there, hit-tests that
    /// screen's document (loading it on the screen's first pin), stores a pin at that point and prints the screen
    /// file, selector and point. Does nothing over the gaps or when no element is hit.
    fn pin_at(&mut self, at: PhysicalPosition<f64>) {
        let Some(camera) = &self.camera else {
            return;
        };
        let cam = (camera.zoom, camera.x, camera.y);
        let Some((k, x, y)) = screen_at(&self.origins, cam, at.x, at.y) else {
            return;
        };
        let file = &self.files[k];
        let doc: &BaseDocument = self
            .docs
            .entry(k)
            .or_insert_with(|| load(Path::new(file)));
        let Some(hit) = doc.hit(x as f32, y as f32) else {
            return;
        };
        let selector = css_path(doc, hit.node_id);
        println!(
            "pin: {} | {} | ponto ({x:.0}, {y:.0}) | no elemento ({:.0}, {:.0})",
            self.files[k], selector, hit.x, hit.y
        );
        self.pins.push(Pin {
            screen: k,
            x,
            y,
        });
    }

    /// Renders one frame of the board with the current camera (fitting the whole board on the first frame) as
    /// [`Engine::paint`] draws it, with the flow and the pins over it, printing how long loading took once every screen
    /// has come in once, then, once per second, prints and shows in the window title the fps, mean frame time, the longest gap
    /// between two frames, the 95th percentile of those gaps, how many gaps were over 20 ms, zoom and the number of screens drawn, and, with `animate` on, prints every gap of that second in ms on an `intervalos:` line. With `animate` on (and `still` off), the camera follows a `SWEEP_SECS` sweep from the whole board
    /// down to one screen and back across the board, and the next frame is asked for at once, to measure the
    /// sustained frame rate. With a frame interval set, frames start on a steady grid of that interval, waiting for the
    /// next slot when early and starting a new grid when more than one interval behind.
    fn redraw(&mut self) {
        let Some(window) = self.window.clone() else {
            return;
        };
        if let Some(interval) = self.frame_interval {
            let now = Instant::now();
            let due = self.slot.map(|last| last + interval).filter(|due| *due + interval > now).unwrap_or(now);
            if now < due {
                std::thread::sleep(due - now);
            }
            self.slot = Some(due);
        }
        let (w, h) = (self.size.width as f64, self.size.height as f64);
        let camera = self.camera.get_or_insert_with(|| {
            let (bw, bh) = board_size(&self.origins, &self.decisions.iter().map(|(r, _)| *r).collect::<Vec<_>>());
            Camera::fit(bw, bh, w, h)
        });
        if self.animate && !self.still {
            let (bw, bh) = board_size(&self.origins, &self.decisions.iter().map(|(r, _)| *r).collect::<Vec<_>>());
            let secs = self.started.elapsed().as_secs_f64();
            (camera.zoom, camera.x, camera.y) =
                if self.stress { stress_camera(secs, bw, bh, w, h) } else { sweep_camera((secs / SWEEP_SECS).fract(), bw, bh, w, h) };
        }
        let cam = (camera.zoom, camera.x, camera.y);
        let zoom = camera.zoom;
        let started = Instant::now();
        let mut drawn = 0;
        let secs = self.started.elapsed().as_secs_f64();
        let (engine, origins, pins, edges, edge_labels, decisions, labels, dither) =
            (&mut self.engine, &self.origins, &self.pins, &self.edges, &self.edge_labels, &self.decisions, &self.labels, &self.dither);
        let mut frame = Scene::new();
        {
            let p = &mut frame;
            drawn = engine.paint(p, cam, w, h);
            if let Some((dither, n)) = dither {
                let rects: Vec<Rect> = origins.iter().map(|&(x, y)| Rect::new(x, y, x + FW, y + fh())).collect();
                anyfeedback_board::dither::draw(p, &rects, |k| k < *n, dither, cam, w, h, secs);
            }
            draw_flow(p, origins, decisions, edges, edge_labels, labels, cam, w, h);
            for pin in pins {
                let (x, y) = origins[pin.screen];
                let (zoom, px, py) = cam;
                let center = ((x + pin.x - px) * zoom, (y + pin.y - py) * zoom);
                p.fill(
                    Fill::NonZero,
                    Affine::IDENTITY,
                    Color::from_rgb8(0xe1, 0x1d, 0x48),
                    None,
                    &Circle::new(center, PIN_RADIUS),
                    anyrender::AntiAliasing::Enabled,
                );
            }
        }
        let base = Scene::new();
        self.renderer.render_retained(&[&base], false, &[(&frame, 0, false)]);
        if self.loaded < self.engine.len() && self.engine.loaded() == self.engine.len() {
            println!("telas carregadas: {} em {:.0} ms", self.engine.len(), self.started.elapsed().as_secs_f64() * 1000.0);
        }
        self.loaded = self.engine.loaded();
        self.frame_ms += started.elapsed().as_secs_f64() * 1000.0;
        self.frames += 1;
        let now = Instant::now();
        if let Some(last) = self.last_frame.replace(now) {
            let gap = (now - last).as_secs_f64() * 1000.0;
            self.worst_ms = self.worst_ms.max(gap);
            self.gaps.push(gap);
            self.slow += u32::from(gap > 20.0);
        }
        if std::mem::take(&mut self.first) {
            println!("primeiro quadro");
        }
        let elapsed = self.since.elapsed().as_secs_f64();
        if elapsed >= 1.0 {
            if self.animate {
                let list: Vec<String> = self.gaps.iter().map(|g| format!("{g:.2}")).collect();
                println!("intervalos: {}", list.join(" "));
            }
            self.gaps.sort_by(f64::total_cmp);
            let p95 = self.gaps.get(self.gaps.len() * 95 / 100).copied().unwrap_or(0.0);
            self.gaps.clear();
            let title = format!(
                "Canvas Rust: {:.0} fps, {:.1} ms/frame, pior {:.0} ms, p95 {p95:.1} ms, {} acima de 20 ms, zoom {:.0}%, {drawn} telas desenhadas",
                self.frames as f64 / elapsed,
                self.frame_ms / self.frames as f64,
                self.worst_ms,
                std::mem::take(&mut self.slow),
                zoom * 100.0
            );
            println!("{title}");
            window.set_title(&title);
            self.frames = 0;
            self.frame_ms = 0.0;
            self.worst_ms = 0.0;
            self.since = Instant::now();
        }
        if self.animate {
            window.request_redraw();
        }
    }
}

impl ApplicationHandler for Canvas {
    /// Opens the 1600x1000 window, starts the Vello renderer on its surface and asks for the first frame.
    fn can_create_surfaces(&mut self, event_loop: &dyn ActiveEventLoop) {
        let attrs = WindowAttributes::default()
            .with_title("Canvas Rust")
            .with_surface_size(PhysicalSize::new(1600, 1000));
        let window: Arc<dyn Window> = Arc::from(event_loop.create_window(attrs).unwrap());
        self.size = window.surface_size();
        self.renderer
            .resume(Arc::new(window.clone()), self.size.width, self.size.height, || {});
        self.renderer.complete_resume();
        window.request_redraw();
        self.window = Some(window);
    }

    /// Asks for a new frame when a loader thread has sent a screen, so it shows up.
    fn proxy_wake_up(&mut self, _event_loop: &dyn ActiveEventLoop) {
        if let Some(window) = &self.window {
            window.request_redraw();
        }
    }

    /// Handles the window's events: closing exits, resizing resizes the surface, a held button drags the
    /// board, the wheel pans it, Ctrl+wheel and pinch zoom around the pointer, and any camera change asks for
    /// a new frame.
    fn window_event(&mut self, event_loop: &dyn ActiveEventLoop, _id: WindowId, event: WindowEvent) {
        let Some(window) = self.window.clone() else {
            return;
        };
        let pointer = self.pointer;
        let camera_changed = match event {
            WindowEvent::CloseRequested => {
                event_loop.exit();
                false
            }
            WindowEvent::SurfaceResized(size) => {
                self.size = size;
                self.renderer.set_size(size.width, size.height);
                true
            }
            WindowEvent::RedrawRequested => {
                self.redraw();
                false
            }
            WindowEvent::ModifiersChanged(modifiers) => {
                self.modifiers = modifiers.state();
                false
            }
            WindowEvent::PointerMoved { position, .. } => {
                self.pointer = position;
                if self.dragging
                    && let Some(camera) = &mut self.camera
                {
                    match self.moving {
                        Some(k) => {
                            let shift = ((position.x - pointer.x) / camera.zoom, (position.y - pointer.y) / camera.zoom);
                            let origin = &mut self.origins[k];
                            origin.0 += shift.0;
                            origin.1 += shift.1;
                            self.engine.set_rect(k, Rect::from_origin_size(*origin, (FW, fh())));
                            for (decision, anchor) in self.decisions.iter_mut().zip(&self.anchors) {
                                if *anchor == Some(k) {
                                    decision.0 = decision.0 + peniko::kurbo::Vec2::new(shift.0, shift.1);
                                }
                            }
                        }
                        None => camera.pan(position.x - pointer.x, position.y - pointer.y),
                    }
                    true
                } else {
                    false
                }
            }
            WindowEvent::PointerButton { state, position, .. } => {
                self.dragging = state == ElementState::Pressed;
                if self.dragging {
                    self.press = Some(position);
                    self.moving = self
                        .camera
                        .as_ref()
                        .filter(|_| self.flow.is_some() && self.modifiers.shift_key())
                        .and_then(|c| screen_at(&self.origins, (c.zoom, c.x, c.y), position.x, position.y))
                        .map(|(k, _, _)| k);
                    false
                } else {
                    if let (Some(k), Some((folder, ids))) = (self.moving.take(), &self.flow) {
                        match save_local(folder, &ids[k], self.origins[k]) {
                            Ok(()) => println!("tela {} em ({:.0}, {:.0})", ids[k], self.origins[k].0, self.origins[k].1),
                            Err(e) => eprintln!("flow.local.json: {e}"),
                        }
                    }
                    let click = self.press.take().is_some_and(|p| {
                        (p.x - position.x).abs() <= CLICK_SLOP && (p.y - position.y).abs() <= CLICK_SLOP
                    });
                    if click {
                        self.pin_at(position);
                    }
                    click
                }
            }
            WindowEvent::MouseWheel { delta, .. } => {
                let (dx, dy) = match delta {
                    MouseScrollDelta::LineDelta(x, y) => (x as f64 * LINE_PX, y as f64 * LINE_PX),
                    MouseScrollDelta::PixelDelta(p) => (p.x, p.y),
                    _ => (0.0, 0.0),
                };
                if let Some(camera) = &mut self.camera {
                    if self.modifiers.control_key() {
                        camera.zoom_at((dy / 300.0).exp(), pointer.x, pointer.y);
                    } else {
                        camera.pan(dx, dy);
                    }
                }
                true
            }
            WindowEvent::PinchGesture { delta, .. } => {
                if let Some(camera) = &mut self.camera {
                    camera.zoom_at(1.0 + delta, pointer.x, pointer.y);
                }
                true
            }
            _ => false,
        };
        if camera_changed {
            window.request_redraw();
        }
    }
}

/// Runs `canvas_window <file.html>...`: opens a window at once showing all screens on a board recorded each frame and
/// drawn on the GPU as the app draws its canvas widget (`render_retained`: quads when the frame allows, else Vello, with
/// glass blurred in both), while spare CPU cores load the screens nearest the view first (see
/// [`spawn_loaders`]): a screen not loaded yet shows as a white page, and `telas carregadas` is printed with the
/// time once all are in. Loaded screens are drawn as [`Engine::paint`] draws them: at or below `TINY` all at once as the
/// board's mosaic tiles, rebuilt at most every `MOSAIC_EVERY` while screens load or move; up to 100% as the bands of
/// their `QUARTER`, `LOD` or full-size texture that meet the view, whichever scale is the smallest sharp enough,
/// rasterized on background threads on request and kept under a memory budget (a moving camera between `LOD` and 100%
/// shows the `LOD` bands magnified); and above 100% by replaying the display lists once the camera is still (while it
/// moves, as the full-size bands magnified). New bands are uploaded within a per-frame budget, the screen showing bands
/// of another scale already on the GPU, or its `TINY` bands, meanwhile. Drag to pan, wheel to pan, Ctrl+wheel or pinch to zoom around the pointer.
/// Given a single folder holding `flow.json`, the board lays its screens out as [`flow`] places them, and
/// draws its arrows between them, and Shift+drag on a screen moves it (its arrows and the decisions placed below it
/// follow), storing its new position in the folder's `flow.local.json` on release.
/// A click without dragging pins the element under the pointer: a dot is drawn there and the screen file, the
/// CSS selector of the element, the point in the screen and the point in the element are printed. With
/// `CANVAS_PROBE=x,y` no window opens: each file is printed with the selector of the element at CSS point
/// `(x, y)` of its screen, or `html` when no element is there, separated by a tab.
/// With `CANVAS_SHOT=<file.png>` no window opens: once every screen has its resources (or has waited `LATE_WAIT`),
/// the whole board, fitted to 1600x1000 and drawn on the CPU by replaying the screens' display lists with its arrows, is saved to that PNG file.
/// With `CANVAS_FH=<px>` every screen is that many CSS px tall instead of 900 ([`board::fh`]).
/// With `CANVAS_DITHER=<n>` the first n screens show the animated dither of an agent at work.
/// With `CANVAS_ANIMATE=1` the view sweeps the board on its own, zooming in and out (with `CANVAS_ANIMATE=stress` it follows
/// [`stress_camera`] instead, and with `CANVAS_ANIMATE=still` it keeps the camera that fits the board), redrawing as fast as the GPU allows. The fps, frame time,
/// zoom and screens drawn are printed and shown in the title once per second. With `BLITZ_MAX_FPS=<n>` frames start
/// at most n times per second. A `primeiro quadro` line is printed once the
/// first frame is drawn. The wgpu backend and adapter
/// follow `WGPU_BACKEND` (e.g. `vulkan`) and `WGPU_ADAPTER_NAME`; an unset `WGPU_BACKEND` means the platform's own API.
fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (files, origins, flow_folder, overlay, anchors): (Vec<String>, _, _, (_, Vec<Option<Scene>>, Vec<_>, Vec<ImageData>), _) = match args.as_slice() {
        [folder] if Path::new(folder).join("flow.json").is_file() => {
            let f = flow(Path::new(folder));
            let files = f.files.iter().map(|p| p.to_string_lossy().into_owned()).collect();
            let labels = f.labels.iter().map(|n| label_image(n, FW, false)).collect();
            let edges = f.edges.iter().map(|&(a, b, _)| (a, b)).collect();
            let screens = f.origins.len();
            let edge_labels = f
                .edges
                .iter()
                .map(|(from, _, t)| (*from >= screens && !t.is_empty()).then(|| label(t, 240.0, true)))
                .collect();
            let decisions = f.decisions.iter().map(|(q, r)| (*r, label(q, board::DECISION_W, true))).collect();
            (files, f.origins, Some((Path::new(folder).to_path_buf(), f.ids)), (edges, edge_labels, decisions, labels), f.anchors)
        }
        _ => (args.clone(), grid(args.len()), None, (Vec::new(), Vec::new(), Vec::new(), Vec::new()), Vec::new()),
    };
    let (edges, edge_labels, decisions, labels): (Vec<(usize, usize)>, _, Vec<(peniko::kurbo::Rect, Scene)>, _) = overlay;
    let rt = tokio::runtime::Runtime::new().unwrap();
    let _guard = rt.enter();
    let started = Instant::now();
    if let Some((x, y)) = std::env::var("CANVAS_PROBE")
        .ok()
        .and_then(|v| v.split_once(',').map(|(x, y)| (x.parse::<f32>(), y.parse::<f32>())))
        .and_then(|(x, y)| Some((x.ok()?, y.ok()?)))
    {
        for file in &files {
            let doc = load(Path::new(file));
            let doc: &BaseDocument = &doc;
            let selector = doc.hit(x, y).map_or_else(|| "html".to_string(), |hit| css_path(doc, hit.node_id));
            println!("{file}	{selector}");
        }
        return;
    }
    let handle = rt.handle().clone();
    let (bw, bh) = board_size(&origins, &decisions.iter().map(|(r, _)| *r).collect::<Vec<_>>());
    let urls: Vec<_> = files.iter().map(|f| file_url(Path::new(f))).collect();
    if let Ok(shot) = std::env::var("CANVAS_SHOT") {
        let (to_screens, from_loader) = channel();
        let (w, h) = (1600u32, 1000u32);
        let c = Camera::fit(bw, bh, w as f64, h as f64);
        let cam = (c.zoom, c.x, c.y);
        let view = Arc::new(Mutex::new(View { cam, w: w as f64, h: h as f64, go: true, stop: false }));
        spawn_loaders(&urls, &rects(&origins), view, to_screens, Arc::new(|| {}), handle);
        let mut screens: Vec<Option<Baked>> = files.iter().map(|_| None).collect();
        for (k, screen) in from_loader.iter() {
            screens[k] = Some(screen);
        }
        println!("telas carregadas: {} em {:.0} ms", screens.len(), started.elapsed().as_secs_f64() * 1000.0);
        let buf = anyrender::render_to_buffer::<anyrender_vello_cpu::VelloCpuImageRenderer, _>(
            |p| {
                let texture = |_: usize| None;
                draw_board(p, &origins, texture, |k| screens[k].as_ref().map(|s| &*s.scene), cam, w as f64, h as f64);
                draw_flow(p, &origins, &decisions, &edges, &edge_labels, &labels, cam, w as f64, h as f64);
            },
            w,
            h,
        );
        save_png(Path::new(&shot), &buf, w, h);
        println!("quadro salvo em {shot}");
        return;
    }
    let event_loop = EventLoop::new().unwrap();
    let proxy = event_loop.create_proxy();
    let fit = Camera::fit(bw, bh, 1600.0, 1000.0);
    let mut engine = Engine::new(&urls, rects(&origins), (fit.zoom, fit.x, fit.y), 1600.0, 1000.0, Arc::new(move || proxy.wake_up()), handle);
    engine.background = Some(BOARD);
    let canvas = Canvas {
        files,
        origins,
        flow: flow_folder,
        moving: None,
        edges,
        edge_labels,
        decisions,
        anchors,
        labels,
        docs: HashMap::new(),
        pins: Vec::new(),
        press: None,
        engine,
        loaded: 0,
        window: None,
        renderer: VelloWindowRenderer::new(),
        camera: None,
        size: PhysicalSize::new(0, 0),
        pointer: PhysicalPosition::new(0.0, 0.0),
        dragging: false,
        modifiers: ModifiersState::empty(),
        animate: std::env::var("CANVAS_ANIMATE").is_ok_and(|v| v == "1" || v == "stress" || v == "still"),
        stress: std::env::var("CANVAS_ANIMATE").is_ok_and(|v| v == "stress"),
        still: std::env::var("CANVAS_ANIMATE").is_ok_and(|v| v == "still"),
        dither: std::env::var("CANVAS_DITHER").ok().and_then(|v| v.parse().ok()).map(|n| (anyfeedback_board::dither::Dither::new(anyfeedback_board::dither::Style::Scan), n)),
        frames: 0,
        frame_ms: 0.0,
        worst_ms: 0.0,
        gaps: Vec::new(),
        slow: 0,
        last_frame: None,
        frame_interval: std::env::var("BLITZ_MAX_FPS")
            .ok()
            .and_then(|v| v.parse::<f64>().ok())
            .filter(|fps| *fps > 0.0)
            .map(|fps| Duration::from_secs_f64(1.0 / fps)),
        slot: None,
        since: Instant::now(),
        started: Instant::now(),
        first: true,
    };
    event_loop.run_app(canvas).unwrap();
}
