#[path = "common/board.rs"]
mod board;

use anyrender::{PaintScene, Scene, WindowRenderer};
use anyrender_vello_gpu::VelloGpuWindowRenderer as VelloWindowRenderer;
use blitz_dom::BaseDocument;
use blitz_html::HtmlDocument;
use board::{
    Baked, FH, FW, LOD, TINY, bake_one, baked, draw_mosaic, mosaic_tile, open, tiles_of, board_size, css_path, draw_board, draw_flow, flow, grid, label, label_image, load, save_local, save_png,
    sweep_camera, visible,
};
use peniko::kurbo::{Affine, Circle};
use peniko::{Color, Fill};
use peniko::ImageData;
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::Mutex;
use std::{path::Path, sync::Arc, time::Instant};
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
const FULL_CACHE: usize = 16;
const CLICK_SLOP: f64 = 4.0;
const PIN_RADIUS: f64 = 8.0;
const FIRST_WAIT: std::time::Duration = std::time::Duration::from_millis(500);
const LATE_WAIT: std::time::Duration = std::time::Duration::from_secs(60);
const MOSAIC_EVERY: std::time::Duration = std::time::Duration::from_millis(250);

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
    screens: Vec<Option<Baked>>,
    loaded: usize,
    from_loader: Receiver<(usize, Baked)>,
    view: Arc<Mutex<View>>,
    tiles: HashMap<(i64, i64), ImageData>,
    stale: HashSet<(i64, i64)>,
    mosaic_at: Instant,
    full: HashMap<usize, ImageData>,
    full_order: VecDeque<usize>,
    pending: HashSet<usize>,
    to_baker: Sender<(usize, Arc<Scene>)>,
    from_baker: Receiver<(usize, Arc<Scene>, ImageData)>,
    window: Option<Arc<dyn Window>>,
    renderer: VelloWindowRenderer,
    camera: Option<Camera>,
    size: PhysicalSize<u32>,
    pointer: PhysicalPosition<f64>,
    dragging: bool,
    modifiers: ModifiersState,
    animate: bool,
    frames: u32,
    frame_ms: f64,
    worst_ms: f64,
    last_frame: Option<Instant>,
    since: Instant,
    started: Instant,
    first: bool,
}

/// The camera `(zoom, pan_x, pan_y)` and the `width` x `height` window size the loader threads read to pick the
/// next screen to load, and whether they may start loading.
type View = ((f64, f64, f64), f64, f64, bool);

/// Starts one thread per spare CPU core that loads every screen of `files` (laid out at `origins`) inside the
/// Tokio runtime `handle`, sending each as `(index, screen)` to `out` and then calling `wake`. The threads wait until
/// `view` lets them start. Each thread takes next the screen not yet taken whose centre is nearest the centre of the
/// view in `view`, so the screens in sight load first, and sends it once its resources have arrived or after
/// `FIRST_WAIT`, whichever comes first. A screen sent with resources still on the way is sent again once they have
/// all arrived or `LATE_WAIT` has passed, checked between the screens the thread takes next and, once none is left,
/// every 5 ms. The threads stop once they have nothing left to send or `out` is closed.
fn spawn_loaders(
    files: &[String],
    origins: &[(f64, f64)],
    view: Arc<Mutex<View>>,
    out: Sender<(usize, Baked)>,
    wake: Arc<dyn Fn() + Send + Sync>,
    handle: tokio::runtime::Handle,
) {
    let left = Arc::new(Mutex::new((0..files.len()).collect::<Vec<_>>()));
    let files: Arc<Vec<String>> = Arc::new(files.to_vec());
    let origins: Arc<Vec<(f64, f64)>> = Arc::new(origins.to_vec());
    let workers = std::thread::available_parallelism().map_or(4, |n| n.get()).saturating_sub(1).max(1);
    for _ in 0..workers {
        let (left, files, origins, view, out, wake, handle) =
            (left.clone(), files.clone(), origins.clone(), view.clone(), out.clone(), wake.clone(), handle.clone());
        std::thread::spawn(move || {
            let _guard = handle.enter();
            while !view.lock().unwrap().3 {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            let mut late: Vec<(usize, HtmlDocument, Arc<blitz_net::Provider>, Instant)> = Vec::new();
            loop {
                let mut i = 0;
                while i < late.len() {
                    late[i].1.resolve(0.0);
                    if late[i].2.is_empty() || late[i].3.elapsed() >= LATE_WAIT {
                        let (k, mut doc, _, _) = late.swap_remove(i);
                        if out.send((k, baked(&mut doc))).is_err() {
                            return;
                        }
                        wake();
                    } else {
                        i += 1;
                    }
                }
                let next = {
                    let ((zoom, px, py), w, h, _) = *view.lock().unwrap();
                    let (cx, cy) = (px + w / zoom / 2.0, py + h / zoom / 2.0);
                    let far = |k: usize| {
                        let (x, y) = origins[k];
                        (x + FW / 2.0 - cx).powi(2) + (y + FH / 2.0 - cy).powi(2)
                    };
                    let mut left = left.lock().unwrap();
                    let nearest = (0..left.len()).min_by(|&a, &b| far(left[a]).total_cmp(&far(left[b])));
                    nearest.map(|i| left.swap_remove(i))
                };
                let Some(k) = next else {
                    if late.is_empty() {
                        break;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(5));
                    continue;
                };
                let (mut doc, net) = open(&Path::new(&files[k]).canonicalize().unwrap(), FIRST_WAIT);
                if out.send((k, baked(&mut doc))).is_err() {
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

/// The screen under window pixel `(wx, wy)` for camera `cam` on a board whose screens have their top-left
/// corners at `origins`, with the point in that screen's CSS pixels, or `None` over the gaps between screens.
/// Where screens overlap, the one drawn last wins.
fn screen_at(origins: &[(f64, f64)], cam: (f64, f64, f64), wx: f64, wy: f64) -> Option<(usize, f64, f64)> {
    let (zoom, px, py) = cam;
    let (bx, by) = (px + wx / zoom, py + wy / zoom);
    (0..origins.len()).rev().find_map(|k| {
        let (x, y) = origins[k];
        let (lx, ly) = (bx - x, by - y);
        (lx >= 0.0 && ly >= 0.0 && lx < FW && ly < FH).then_some((k, lx, ly))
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
            .or_insert_with(|| load(&Path::new(file).canonicalize().unwrap()));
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

    /// Stores the full-size textures the baker thread has finished for the current version of their screen, asks it for each loaded screen in `shown` that
    /// has neither a texture nor a pending request, and keeps at most `FULL_CACHE` textures (or all of `shown`, when
    /// more are visible) by dropping the least recently added ones that are not in `shown`.
    fn cache_full(&mut self, shown: &[usize]) {
        while let Ok((k, scene, image)) = self.from_baker.try_recv() {
            self.pending.remove(&k);
            if self.screens[k].as_ref().is_some_and(|s| Arc::ptr_eq(&s.scene, &scene)) {
                self.full.insert(k, image);
                self.full_order.push_back(k);
            }
        }
        for &k in shown {
            if let Some(screen) = &self.screens[k]
                && !self.full.contains_key(&k)
                && self.pending.insert(k)
            {
                let _ = self.to_baker.send((k, screen.scene.clone()));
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
                self.full.remove(&k);
            }
        }
    }

    /// Stores the screens the loader threads have finished, replacing the earlier version and full-size texture of a
    /// screen sent again (printing how long loading took once every screen has come in once) and renders one frame of the board with the current camera (fitting the whole board on the first frame),
    /// passing that camera and the window size on to the loader threads, and drawing the board as its mosaic at or
    /// below `TINY` zoom after rebuilding the tiles that changed (at most every `MOSAIC_EVERY`, but at once when there
    /// are none yet),
    /// then, once per second, prints and shows in the window title the fps, mean frame time, the longest gap
    /// between two frames, zoom and the number of screens drawn. With `animate` on, the camera follows a `SWEEP_SECS` sweep from the whole board
    /// down to one screen and back across the board, and the next frame is asked for at once, to measure the
    /// sustained frame rate.
    fn redraw(&mut self) {
        let Some(window) = self.window.clone() else {
            return;
        };
        let (w, h) = (self.size.width as f64, self.size.height as f64);
        let camera = self.camera.get_or_insert_with(|| {
            let (bw, bh) = board_size(&self.origins, &self.decisions.iter().map(|(r, _)| *r).collect::<Vec<_>>());
            Camera::fit(bw, bh, w, h)
        });
        if self.animate {
            let (bw, bh) = board_size(&self.origins, &self.decisions.iter().map(|(r, _)| *r).collect::<Vec<_>>());
            let t = (self.started.elapsed().as_secs_f64() / SWEEP_SECS).fract();
            (camera.zoom, camera.x, camera.y) = sweep_camera(t, bw, bh, w, h);
        }
        let cam = (camera.zoom, camera.x, camera.y);
        let zoom = camera.zoom;
        *self.view.lock().unwrap() = (cam, w, h, true);
        while let Ok((k, screen)) = self.from_loader.try_recv() {
            let again = self.screens[k].replace(screen).is_some();
            self.stale.extend(tiles_of(self.origins[k]));
            if again {
                self.full.remove(&k);
                self.full_order.retain(|&f| f != k);
                continue;
            }
            self.loaded += 1;
            if self.loaded == self.screens.len() {
                println!("telas carregadas: {} em {:.0} ms", self.loaded, self.started.elapsed().as_secs_f64() * 1000.0);
            }
        }
        let started = Instant::now();
        let far = zoom <= TINY;
        if far && !self.stale.is_empty() && (self.tiles.is_empty() || self.mosaic_at.elapsed() >= MOSAIC_EVERY) {
            for tile in std::mem::take(&mut self.stale) {
                let screens = &self.screens;
                self.tiles.insert(tile, mosaic_tile(tile, &self.origins, |k| screens[k].as_ref().map(|s| &s.tiny)));
            }
            self.mosaic_at = Instant::now();
        }
        if zoom > LOD && zoom <= 1.0 {
            self.cache_full(&visible(&self.origins, cam, w, h));
        }
        let mut drawn = 0;
        let (screens, origins, full) = (&self.screens, &self.origins, &self.full);
        let texture = |k: usize| {
            let s = screens[k].as_ref()?;
            s.texture(zoom, full.get(&k))
        };
        let scene = |k: usize| screens[k].as_ref().map(|s| &*s.scene);
        let (pins, edges, edge_labels, decisions, labels, tiles) =
            (&self.pins, &self.edges, &self.edge_labels, &self.decisions, &self.labels, &self.tiles);
        self.renderer.render(|p| {
            if far {
                draw_mosaic(p, tiles, cam, w, h);
                drawn = visible(origins, cam, w, h).len();
            } else {
                drawn = draw_board(p, origins, texture, scene, cam, w, h);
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
        });
        self.frame_ms += started.elapsed().as_secs_f64() * 1000.0;
        self.frames += 1;
        let now = Instant::now();
        if let Some(last) = self.last_frame.replace(now) {
            self.worst_ms = self.worst_ms.max((now - last).as_secs_f64() * 1000.0);
        }
        if std::mem::take(&mut self.first) {
            println!("primeiro quadro");
        }
        let elapsed = self.since.elapsed().as_secs_f64();
        if elapsed >= 1.0 {
            let title = format!(
                "Canvas Rust: {:.0} fps, {:.1} ms/frame, pior {:.0} ms, zoom {:.0}%, {drawn} telas desenhadas",
                self.frames as f64 / elapsed,
                self.frame_ms / self.frames as f64,
                self.worst_ms,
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
                            self.stale.extend(tiles_of(self.origins[k]));
                            let origin = &mut self.origins[k];
                            origin.0 += shift.0;
                            origin.1 += shift.1;
                            self.stale.extend(tiles_of(*origin));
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

/// Runs `canvas_window <file.html>...`: opens a window at once showing all screens on a board drawn by Vello on
/// the GPU straight to the window surface, while spare CPU cores load the screens nearest the view first (see
/// [`spawn_loaders`]): a screen not loaded yet shows as a white page, and `telas carregadas` is printed with the
/// time once all are in. Loaded screens are drawn zoomed out as their `TINY`, `QUARTER` or `LOD` textures, whichever is the
/// smallest sharp enough (see [`board::tier`]), and at or below `TINY` all at once as the board's mosaic tiles (see
/// [`board::mosaic_tile`]), rebuilt at most every `MOSAIC_EVERY` while screens load or move, between `LOD` and 100% as full-size textures
/// rasterized once per visible screen on a background thread (showing the `LOD` texture until it is ready)
/// and kept for the last `FULL_CACHE` screens, and above 100% by replaying
/// the display lists. Drag to pan, wheel to pan, Ctrl+wheel or pinch to zoom around the pointer.
/// Given a single folder holding `flow.json`, the board lays its screens out as [`flow`] places them, and
/// draws its arrows between them, and Shift+drag on a screen moves it (its arrows and the decisions placed below it
/// follow), storing its new position in the folder's `flow.local.json` on release.
/// A click without dragging pins the element under the pointer: a dot is drawn there and the screen file, the
/// CSS selector of the element, the point in the screen and the point in the element are printed. With
/// `CANVAS_PROBE=x,y` no window opens: each file is printed with the selector of the element at CSS point
/// `(x, y)` of its screen, or `html` when no element is there, separated by a tab.
/// With `CANVAS_SHOT=<file.png>` no window opens: once every screen has its resources (or has waited `LATE_WAIT`),
/// the whole board, fitted to 1600x1000 and drawn on the CPU from the textures with its arrows, is saved to that PNG file.
/// With `CANVAS_ANIMATE=1` the view sweeps the board on its own, zooming in and out, redrawing as fast as the GPU allows. The fps, frame time,
/// zoom and screens drawn are printed and shown in the title once per second. A `primeiro quadro` line is printed once the
/// first frame is drawn. The wgpu backend and adapter
/// follow `WGPU_BACKEND` (e.g. `dx12`) and `WGPU_ADAPTER_NAME`; on Windows an unset `WGPU_BACKEND` means `dx12`,
/// because Vulkan on Intel integrated GPUs starts slowly and at times not at all.
fn main() {
    if cfg!(windows) && std::env::var_os("WGPU_BACKEND").is_none() {
        unsafe { std::env::set_var("WGPU_BACKEND", "dx12") };
    }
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
            let doc = load(&Path::new(file).canonicalize().unwrap());
            let doc: &BaseDocument = &doc;
            let selector = doc.hit(x, y).map_or_else(|| "html".to_string(), |hit| css_path(doc, hit.node_id));
            println!("{file}	{selector}");
        }
        return;
    }
    let handle = rt.handle().clone();
    let (bw, bh) = board_size(&origins, &decisions.iter().map(|(r, _)| *r).collect::<Vec<_>>());
    let (to_screens, from_loader) = channel();
    if let Ok(shot) = std::env::var("CANVAS_SHOT") {
        let (w, h) = (1600u32, 1000u32);
        let c = Camera::fit(bw, bh, w as f64, h as f64);
        let cam = (c.zoom, c.x, c.y);
        let view = Arc::new(Mutex::new((cam, w as f64, h as f64, true)));
        spawn_loaders(&files, &origins, view, to_screens, Arc::new(|| {}), handle);
        let mut screens: Vec<Option<Baked>> = files.iter().map(|_| None).collect();
        for (k, screen) in from_loader.iter() {
            screens[k] = Some(screen);
        }
        println!("telas carregadas: {} em {:.0} ms", screens.len(), started.elapsed().as_secs_f64() * 1000.0);
        let buf = anyrender::render_to_buffer::<anyrender_vello_cpu::VelloCpuImageRenderer, _>(
            |p| {
                let texture = |k: usize| screens[k].as_ref().and_then(|s| s.texture(c.zoom, None));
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
    let view = Arc::new(Mutex::new(((fit.zoom, fit.x, fit.y), 1600.0, 1000.0, false)));
    spawn_loaders(&files, &origins, view.clone(), to_screens, Arc::new(move || proxy.wake_up()), handle);
    let (to_baker, baker_inbox) = channel::<(usize, Arc<Scene>)>();
    let (baker_outbox, from_baker) = channel();
    std::thread::spawn(move || {
        for (k, scene) in baker_inbox {
            let image = bake_one(&scene, 1.0);
            if baker_outbox.send((k, scene, image)).is_err() {
                break;
            }
        }
    });
    let screens = files.iter().map(|_| None).collect();
    let stale = origins.iter().flat_map(|&o| tiles_of(o)).collect();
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
        screens,
        loaded: 0,
        from_loader,
        view,
        tiles: HashMap::new(),
        stale,
        mosaic_at: Instant::now(),
        full: HashMap::new(),
        full_order: VecDeque::new(),
        pending: HashSet::new(),
        to_baker,
        from_baker,
        window: None,
        renderer: VelloWindowRenderer::new(),
        camera: None,
        size: PhysicalSize::new(0, 0),
        pointer: PhysicalPosition::new(0.0, 0.0),
        dragging: false,
        modifiers: ModifiersState::empty(),
        animate: std::env::var("CANVAS_ANIMATE").is_ok_and(|v| v == "1"),
        frames: 0,
        frame_ms: 0.0,
        worst_ms: 0.0,
        last_frame: None,
        since: Instant::now(),
        started: Instant::now(),
        first: true,
    };
    event_loop.run_app(canvas).unwrap();
}
