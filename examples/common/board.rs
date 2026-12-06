#![allow(dead_code)]

use anyrender::{PaintScene, Scene};
use anyrender_vello_cpu::VelloCpuImageRenderer;
use blitz_dom::{BaseDocument, DocumentConfig, NodeId, util::Color};
use blitz_html::HtmlDocument;
use blitz_net::Provider;
use blitz_paint::paint_scene;
use blitz_traits::shell::{ColorScheme, Viewport};
use peniko::kurbo::{Affine, BezPath, Point, Rect, Stroke, Vec2};
use peniko::{Blob, Fill, ImageAlphaType, ImageBrush, ImageData, ImageFormat};
use std::{path::Path, sync::Arc};

pub const FW: f64 = 1440.0;
pub const FH: f64 = 900.0;
pub const GAP: f64 = 240.0;
pub const COLS: usize = 8;
pub const LOD: f64 = 0.5;

/// Loads the HTML file at `path` as a 1440x900 document, fetches its linked resources and resolves style and
/// layout with animations settled at 5 s and the transitions their ending starts settled at 10 s. Must run inside a
/// Tokio runtime.
pub fn load(path: &Path) -> HtmlDocument {
    let html = std::fs::read_to_string(path).unwrap();
    let net = Arc::new(Provider::new(None));
    let mut doc = HtmlDocument::from_html(
        &html,
        DocumentConfig {
            base_url: Some(url::Url::from_file_path(path).unwrap().to_string()),
            net_provider: Some(Arc::clone(&net) as _),
            viewport: Some(Viewport::new(FW as u32, FH as u32, 1.0, ColorScheme::Light)),
            ..Default::default()
        },
    );
    loop {
        doc.resolve(0.0);
        if net.is_empty() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    doc.as_mut().resolve(0.0);
    doc.as_mut().resolve(5.0);
    doc.as_mut().resolve(10.0);
    doc
}

/// A CSS selector for the DOM element `node_id` of `doc` stands for (itself, or the element holding it when it is
/// an anonymous box or a pseudo-element): `#id` for the nearest ancestor-or-self with an `id`
/// attribute, then `tag:nth-child(n)` for each element below it down to `node_id`, joined with ` > `, or a
/// path from a bare `html` when no ancestor has an `id`.
pub fn css_path(doc: &BaseDocument, node_id: NodeId) -> String {
    let mut parts = Vec::new();
    let mut current = doc.nearest_non_anonymous_ancestor(node_id);
    while let Some(node) = current.and_then(|id| doc.get_node(id)) {
        let Some(el) = node.element_data() else {
            current = node.parent;
            continue;
        };
        if let Some(id) = el
            .attrs
            .iter()
            .find(|a| &*a.name.local == "id" && !a.value.is_empty())
            .map(|a| a.value.as_str())
        {
            parts.push(format!("#{id}"));
            break;
        }
        let tag = el.name.local.to_string();
        let Some(parent) = node.parent.and_then(|p| doc.get_node(p)).filter(|p| p.element_data().is_some()) else {
            parts.push(tag);
            break;
        };
        let index = parent
            .children
            .iter()
            .filter(|&&c| doc.get_node(c).is_some_and(|n| n.element_data().is_some()))
            .position(|&c| c == node.id)
            .map_or(1, |i| i + 1);
        parts.push(format!("{tag}:nth-child({index})"));
        current = node.parent;
    }
    parts.reverse();
    parts.join(" > ")
}

/// Writes the RGBA pixels `rgba` of a `width` x `height` image to a PNG file at `path`.
/// Panics when the file cannot be written.
pub fn save_png(path: &Path, rgba: &[u8], width: u32, height: u32) {
    let mut encoder = png::Encoder::new(std::fs::File::create(path).unwrap(), width, height);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    encoder.write_header().unwrap().write_image_data(rgba).unwrap();
}

/// Records `text` as a one-line label in a 600-weight 28 px system font, grey, on no background, laid out in a
/// `width` x 60 viewport (left-aligned, or centred when `centered`) and clipped there, into a reusable display
/// list holding one image: the label rasterized once on the CPU at twice its size, so replaying it draws a
/// texture instead of glyphs. The text is shown as written, never as markup. Must run inside a Tokio runtime.
pub fn label(text: &str, width: f64, centered: bool) -> Scene {
    let escaped = text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
    let html = format!(
        "<html><body style=\"margin:0;font:600 28px system-ui,sans-serif;color:#5b5f6b;white-space:nowrap;text-align:{}\">{escaped}</body></html>",
        if centered { "center" } else { "left" }
    );
    let mut doc = HtmlDocument::from_html(
        &html,
        DocumentConfig {
            viewport: Some(Viewport::new(width as u32, 60, 1.0, ColorScheme::Light)),
            ..Default::default()
        },
    );
    doc.as_mut().resolve(0.0);
    let mut scene = Scene::new();
    paint_scene(&mut scene, doc.as_mut(), 1.0, width as u32, 60, 0, 0);
    let (w, h) = (width as u32 * 2, 120);
    let buf = anyrender::render_to_buffer::<VelloCpuImageRenderer, _>(|p| scene.replay(p, Affine::scale(2.0)), w, h);
    let image = ImageData {
        data: Blob::from(buf),
        format: ImageFormat::Rgba8,
        alpha_type: ImageAlphaType::AlphaPremultiplied,
        width: w,
        height: h,
    };
    let mut baked = Scene::new();
    baked.draw_image(ImageBrush { image: &image, sampler: Default::default() }, Affine::scale(0.5));
    baked
}

/// Records the viewport paint of `doc` over a white 1440x900 page into a reusable display list.
pub fn paint(doc: &mut HtmlDocument) -> Scene {
    let mut scene = Scene::new();
    scene.fill(
        Fill::NonZero,
        Affine::IDENTITY,
        Color::WHITE,
        None,
        &Rect::new(0.0, 0.0, FW, FH),
        anyrender::AntiAliasing::Enabled,
    );
    paint_scene(&mut scene, doc.as_mut(), 1.0, FW as u32, FH as u32, 0, 0);
    scene
}

/// Loads the HTML file at `path` with [`load`] and records its paint with [`paint`].
pub fn record(path: &Path) -> Scene {
    paint(&mut load(path))
}

/// Rasterizes `scene` on the CPU at `scale` into a premultiplied RGBA image of the screen's size times `scale`.
pub fn bake_one(scene: &Scene, scale: f64) -> ImageData {
    let (w, h) = ((FW * scale) as u32, (FH * scale) as u32);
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

/// Rasterizes each recorded screen once on the CPU at `LOD` scale, the texture drawn in place of the display
/// list whenever the camera zoom is at or below `LOD`.
pub fn bake(scenes: &[Scene]) -> Vec<ImageData> {
    scenes.iter().map(|s| bake_one(s, LOD)).collect()
}

/// The indexes of the screens, whose top-left corners in board units are `origins`, whose board rectangle
/// intersects a `view_w` x `view_h` view for camera `(zoom, pan_x, pan_y)`.
pub fn visible(origins: &[(f64, f64)], cam: (f64, f64, f64), view_w: f64, view_h: f64) -> Vec<usize> {
    let (zoom, px, py) = cam;
    (0..origins.len())
        .filter(|&k| {
            let (x, y) = origins[k];
            let (sx, sy) = ((x - px) * zoom, (y - py) * zoom);
            sx <= view_w && sy <= view_h && sx + FW * zoom >= 0.0 && sy + FH * zoom >= 0.0
        })
        .collect()
}

/// The top-left corners, in board units, of `count` screens laid out in rows of `COLS` columns `GAP` apart.
pub fn grid(count: usize) -> Vec<(f64, f64)> {
    (0..count)
        .map(|k| ((k % COLS) as f64 * (FW + GAP), (k / COLS) as f64 * (FH + GAP)))
        .collect()
}

/// The width and height, in board units, from the board origin to the far corner of the furthest screen whose
/// top-left corners are `origins` or box of `extra`.
pub fn board_size(origins: &[(f64, f64)], extra: &[Rect]) -> (f64, f64) {
    let far = origins.iter().map(|&(x, y)| (x + FW, y + FH)).chain(extra.iter().map(|r| (r.x1, r.y1)));
    far.fold((0.0, 0.0), |(w, h), (x, y)| (f64::max(w, x), f64::max(h, y)))
}

pub const DECISION_W: f64 = 960.0;
pub const DECISION_H: f64 = 560.0;

pub struct Flow {
    pub ids: Vec<String>,
    pub labels: Vec<String>,
    pub files: Vec<std::path::PathBuf>,
    pub origins: Vec<(f64, f64)>,
    pub decisions: Vec<(String, Rect)>,
    pub anchors: Vec<Option<usize>>,
    pub edges: Vec<(usize, usize, String)>,
}

/// Reads the flow folder `folder`. Screens come in `flow.json` order with their ids, labels (the id when a screen
/// has none), the file of their `chosen` variant (their own file when they choose none) and top-left corner in
/// board units. Decisions follow with their label (the question) and their `DECISION_W` x `DECISION_H` box. Node
/// `k` of an edge is screen `k` below the screen count, else decision `k - screens`; edges are each arrow
/// `(from, to, label)` between known nodes, plus an unlabelled arrow from each decision's `from` to the decision.
/// A node's position is, first, the `[x, y]` stored under its id in the folder's `flow.local.json`, then its own
/// `x` and `y` in `flow.json`. Otherwise a screen joins the row, 80 px right of the screen before it at that
/// screen's height (the first at 0, 0), and a decision sits centred 400 px below the node it comes `from` (below
/// the first screen when that node is unknown); `anchors` holds, for each decision placed that way below a known
/// node, that node, so the decision can follow it. Panics when `flow.json` is missing or is not a valid flow.
pub fn flow(folder: &Path) -> Flow {
    let read = |name: &str| std::fs::read_to_string(folder.join(name)).ok();
    let flow: serde_json::Value = serde_json::from_str(&read("flow.json").expect("flow.json")).expect("valid flow.json");
    let local: serde_json::Value = read("flow.local.json")
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default();
    let at = |v: &serde_json::Value| Some((v[0].as_f64().or(v["x"].as_f64())?, v[1].as_f64().or(v["y"].as_f64())?));
    let placed = |node: &serde_json::Value| at(&local[node["id"].as_str().unwrap_or_default()]).or(at(node));
    let mut ids = Vec::new();
    let mut labels = Vec::new();
    let mut files = Vec::new();
    let mut origins: Vec<(f64, f64)> = Vec::new();
    for screen in flow["screens"].as_array().expect("screens") {
        let chosen = screen["variants"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|v| v["id"] == screen["chosen"]);
        let file = chosen.and_then(|v| v["file"].as_str()).or(screen["file"].as_str()).expect("file");
        files.push(folder.join(file));
        ids.push(screen["id"].as_str().unwrap_or_default().to_string());
        labels.push(screen["label"].as_str().unwrap_or(ids.last().unwrap()).to_string());
        let row = origins.last().map_or((0.0, 0.0), |&(x, y)| (x + FW + 80.0, y));
        origins.push(placed(screen).unwrap_or(row));
    }
    let mut nodes = nodes(&origins, &[]);
    let mut decision_ids: Vec<String> = Vec::new();
    let mut decisions = Vec::new();
    let mut anchors = Vec::new();
    let mut edges = Vec::new();
    for decision in flow["decisions"].as_array().into_iter().flatten() {
        let index = |v: &serde_json::Value| {
            let id = v.as_str()?;
            ids.iter().chain(&decision_ids).position(|known| known == id)
        };
        let from = index(&decision["from"]);
        let under = nodes[from.unwrap_or(0)];
        let below = (under.center().x - DECISION_W / 2.0, under.y1 + 400.0);
        let explicit = placed(decision);
        anchors.push(if explicit.is_none() { from } else { None });
        let (x, y) = explicit.unwrap_or(below);
        let rect = Rect::new(x, y, x + DECISION_W, y + DECISION_H);
        decision_ids.push(decision["id"].as_str().unwrap_or_default().to_string());
        decisions.push((decision["label"].as_str().unwrap_or_default().to_string(), rect));
        nodes.push(rect);
        if let Some(from) = from {
            edges.push((from, nodes.len() - 1, String::new()));
        }
    }
    let index = |v: &serde_json::Value| {
        let id = v.as_str()?;
        ids.iter().chain(&decision_ids).position(|known| known == id)
    };
    edges.extend(flow["edges"].as_array().into_iter().flatten().filter_map(|e| {
        Some((index(&e["from"])?, index(&e["to"])?, e["label"].as_str().unwrap_or_default().to_string()))
    }));
    Flow { ids, labels, files, origins, decisions, anchors, edges }
}

/// The boxes, in board units, of a board's nodes: one `FW` x `FH` box per screen at its top-left corner in
/// `origins`, then the box of each decision in `decisions`.
pub fn nodes(origins: &[(f64, f64)], decisions: &[(String, Rect)]) -> Vec<Rect> {
    origins
        .iter()
        .map(|&o| Rect::from_origin_size(o, (FW, FH)))
        .chain(decisions.iter().map(|(_, r)| *r))
        .collect()
}

/// Whether the segment from `p` to `q` passes through the inside of box `r` (touching its border does not count).
pub fn crosses(p: Point, q: Point, r: Rect) -> bool {
    let (mut t0, mut t1) = (0.0f64, 1.0f64);
    let d = q - p;
    for (step, low, high, at) in [(d.x, r.x0, r.x1, p.x), (d.y, r.y0, r.y1, p.y)] {
        if step == 0.0 {
            if at <= low || at >= high {
                return false;
            }
            continue;
        }
        let (a, b) = ((low - at) / step, (high - at) / step);
        t0 = t0.max(a.min(b));
        t1 = t1.min(a.max(b));
    }
    t0 < t1
}

/// The sides that the arrow from node `a` to node `b` of a board whose node boxes are `nodes` leaves and enters,
/// as the outward unit normals of the side of `a` and of the side of `b`, and the height in board units of the arc
/// it takes when it goes over other nodes. The sides face each other, left/right or top/bottom: first along the
/// axis where the gap between the boxes is larger, then along the other one when the straight line between the
/// middles of the first pair crosses another node. When both cross, both sides are top sides and the arc rises
/// above every node the first line would cross by 120 px plus a fifth of the distance across, so longer arrows run
/// higher and stay apart.
pub fn edge_route(nodes: &[Rect], a: usize, b: usize) -> (Vec2, Vec2, Option<f64>) {
    let (ra, rb) = (nodes[a], nodes[b]);
    let d = rb.center() - ra.center();
    let gap_x = d.x.abs() - (ra.width() + rb.width()) / 2.0;
    let gap_y = d.y.abs() - (ra.height() + rb.height()) / 2.0;
    let across = Vec2::new(if d.x < 0.0 { -1.0 } else { 1.0 }, 0.0);
    let down = Vec2::new(0.0, if d.y < 0.0 { -1.0 } else { 1.0 });
    let order = if gap_x >= gap_y { [across, down] } else { [down, across] };
    let blocking = |dir: Vec2| -> Vec<Rect> {
        let (p, q) = (side_point(ra, dir, 0.5), side_point(rb, -dir, 0.5));
        (0..nodes.len())
            .filter(|&k| k != a && k != b && crosses(p, q, nodes[k]))
            .map(|k| nodes[k])
            .collect()
    };
    let first = blocking(order[0]);
    if first.is_empty() {
        return (order[0], -order[0], None);
    }
    if blocking(order[1]).is_empty() {
        return (order[1], -order[1], None);
    }
    let top = first.iter().map(|r| r.y0).fold(f64::min(ra.y0, rb.y0), f64::min) - 120.0 - d.x.abs() / 5.0;
    let up = Vec2::new(0.0, -1.0);
    (up, up, Some(top))
}

/// The point at fraction `t` (0 to 1, left to right or top to bottom) along the side of box `node` that faces
/// outward along the unit normal `side`.
pub fn side_point(node: Rect, side: Vec2, t: f64) -> Point {
    if side.x != 0.0 {
        Point::new(if side.x > 0.0 { node.x1 } else { node.x0 }, node.y0 + t * node.height())
    } else {
        Point::new(node.x0 + t * node.width(), if side.y > 0.0 { node.y1 } else { node.y0 })
    }
}

/// The arrows `(from, to)` of `edges` between nodes whose boxes are `nodes`, in board units: each a curve along
/// its [`edge_route`] with the point and unit direction of its tip; the curve leaves and enters straight out of its
/// sides for half the distance between its ends along that direction (at least 80 px). Arrows sharing a side of a node get points of
/// their own spread evenly along it, ordered by where their other end lies along that side, so each can be
/// followed; a lone arrow uses the middle of its side. Nodes from index `diamonds` on are diamonds: their arrows
/// always meet the middle of the side, the diamond's vertex.
pub fn edge_paths(nodes: &[Rect], edges: &[(usize, usize)], diamonds: usize) -> Vec<(BezPath, Point, Vec2)> {
    let routes: Vec<_> = edges.iter().map(|&(a, b)| edge_route(nodes, a, b)).collect();
    let mut ends: Vec<((usize, i8, i8), f64, usize)> = Vec::new();
    for (e, (&(a, b), &(out, inn, _))) in edges.iter().zip(&routes).enumerate() {
        let along = |k: usize, side: Vec2| if side.x != 0.0 { nodes[k].center().y } else { nodes[k].center().x };
        ends.push(((a, out.x as i8, out.y as i8), along(b, out), 2 * e));
        ends.push(((b, inn.x as i8, inn.y as i8), along(a, inn), 2 * e + 1));
    }
    ends.sort_by(|p, q| p.0.cmp(&q.0).then(p.1.total_cmp(&q.1)));
    let mut t = vec![0.5; 2 * edges.len()];
    for group in ends.chunk_by(|p, q| p.0 == q.0) {
        for (i, &((node, _, _), _, slot)) in group.iter().enumerate() {
            t[slot] = if node >= diamonds { 0.5 } else { (i + 1) as f64 / (group.len() + 1) as f64 };
        }
    }
    edges
        .iter()
        .zip(&routes)
        .enumerate()
        .map(|(e, (&(a, b), &(out, inn, top)))| {
            let (start, end) = (side_point(nodes[a], out, t[2 * e]), side_point(nodes[b], inn, t[2 * e + 1]));
            let (c1, c2) = match top {
                Some(top) => (Point::new(start.x, top), Point::new(end.x, top)),
                None => {
                    let pull = f64::max(80.0, (end - start).dot(out).abs() / 2.0);
                    (start + out * pull, end + inn * pull)
                }
            };
            let mut path = BezPath::new();
            path.move_to(start);
            path.curve_to(c1, c2, end);
            (path, end, -inn)
        })
        .collect()
}

/// Draws `labels[k]` just above the top-left corner `origins[k]` of each screen, for camera `(zoom, pan_x, pan_y)`,
/// skipping screens without a label. A label scales with the zoom but never below 0.45, so it stays readable
/// (about 13 window px tall) when the whole board is in view, and keeps a 44 px gap to its screen at that scale.
pub fn draw_labels(painter: &mut impl PaintScene, origins: &[(f64, f64)], labels: &[Scene], cam: (f64, f64, f64)) {
    let (zoom, px, py) = cam;
    let scale = zoom.max(0.45);
    for (&(x, y), scene) in origins.iter().zip(labels) {
        let at = Affine::translate(((x - px) * zoom, (y - py) * zoom - 44.0 * scale));
        scene.replay(painter, at * Affine::scale(scale));
    }
}

/// Draws each arrow of `edges` between nodes whose boxes are `nodes`, for camera `(zoom, pan_x, pan_y)`, as its
/// [`edge_paths`] curve (nodes from `diamonds` on being diamonds) 2 window px wide with a filled head at its tip. Where `edge_labels[e]` holds a label scene
/// (made 240 px wide and centred by [`label`]), it is drawn centred on the middle of arrow `e`, over a pill of the
/// board colour so the line does not run through the text, at the scale [`draw_labels`] uses.
pub fn draw_edges(
    painter: &mut impl PaintScene,
    nodes: &[Rect],
    edges: &[(usize, usize)],
    edge_labels: &[Option<Scene>],
    diamonds: usize,
    cam: (f64, f64, f64),
) {
    use peniko::kurbo::ParamCurve;
    let (zoom, px, py) = cam;
    let view = Affine::scale(zoom) * Affine::translate((-px, -py));
    let ink = Color::from_rgb8(0x5b, 0x5f, 0x6b);
    let scale = zoom.max(0.45);
    for (e, (path, tip, dir)) in edge_paths(nodes, edges, diamonds).into_iter().enumerate() {
        painter.stroke(&Stroke::new(2.0 / zoom), view, ink, None, &path, anyrender::AntiAliasing::Enabled);
        let (back, side) = (dir * (14.0 / zoom), Vec2::new(-dir.y, dir.x) * (7.0 / zoom));
        let mut head = BezPath::new();
        head.move_to(tip);
        head.line_to(tip - back + side);
        head.line_to(tip - back - side);
        head.close_path();
        painter.fill(Fill::NonZero, view, ink, None, &head, anyrender::AntiAliasing::Enabled);
        if let Some(Some(text)) = edge_labels.get(e) {
            let mid = path.segments().next().map_or(tip, |seg| seg.eval(0.5));
            let at = Point::new((mid.x - px) * zoom, (mid.y - py) * zoom);
            let pill = peniko::kurbo::RoundedRect::new(at.x - 70.0 * scale, at.y - 22.0 * scale, at.x + 70.0 * scale, at.y + 22.0 * scale, 22.0 * scale);
            painter.fill(Fill::NonZero, Affine::IDENTITY, Color::from_rgb8(0xe9, 0xe7, 0xe2), None, &pill, anyrender::AntiAliasing::Enabled);
            text.replay(painter, Affine::translate((at.x - 120.0 * scale, at.y - 18.0 * scale)) * Affine::scale(scale));
        }
    }
}

/// Draws each decision of `decisions`, a box in board units with its question scene (made `DECISION_W` px wide
/// and centred by [`label`]), as a white diamond filling the box, outlined 2 window px wide, with the question
/// centred inside, for camera `(zoom, pan_x, pan_y)`. The question scales with the zoom but never below 0.45.
pub fn draw_decisions(painter: &mut impl PaintScene, decisions: &[(Rect, Scene)], cam: (f64, f64, f64)) {
    let (zoom, px, py) = cam;
    let view = Affine::scale(zoom) * Affine::translate((-px, -py));
    let ink = Color::from_rgb8(0x5b, 0x5f, 0x6b);
    let scale = zoom.max(0.45);
    for (rect, question) in decisions {
        let c = rect.center();
        let mut diamond = BezPath::new();
        diamond.move_to((c.x, rect.y0));
        diamond.line_to((rect.x1, c.y));
        diamond.line_to((c.x, rect.y1));
        diamond.line_to((rect.x0, c.y));
        diamond.close_path();
        painter.fill(Fill::NonZero, view, Color::WHITE, None, &diamond, anyrender::AntiAliasing::Enabled);
        painter.stroke(&Stroke::new(2.0 / zoom), view, ink, None, &diamond, anyrender::AntiAliasing::Enabled);
        let at = ((c.x - px) * zoom - DECISION_W / 2.0 * scale, (c.y - py) * zoom - 18.0 * scale);
        question.replay(painter, Affine::translate(at) * Affine::scale(scale));
    }
}

/// Draws everything of a flow board above its screens, for camera `(zoom, pan_x, pan_y)`: the arrows of `edges`
/// between the screens at `origins` and the boxes of `decisions` (nodes numbered as [`flow`] numbers them), with
/// their `edge_labels`, then the decision diamonds and the screen `labels`.
pub fn draw_flow(
    painter: &mut impl PaintScene,
    origins: &[(f64, f64)],
    decisions: &[(Rect, Scene)],
    edges: &[(usize, usize)],
    edge_labels: &[Option<Scene>],
    labels: &[Scene],
    cam: (f64, f64, f64),
) {
    let boxes: Vec<Rect> = origins
        .iter()
        .map(|&o| Rect::from_origin_size(o, (FW, FH)))
        .chain(decisions.iter().map(|(r, _)| *r))
        .collect();
    draw_edges(painter, &boxes, edges, edge_labels, origins.len(), cam);
    draw_decisions(painter, decisions, cam);
    draw_labels(painter, origins, labels, cam);
}

/// Stores `[x, y]`, rounded to whole board px, under `id` in the folder's `flow.local.json`, keeping the
/// positions of the other screens already there and starting the file when it is missing or unreadable.
pub fn save_local(folder: &Path, id: &str, (x, y): (f64, f64)) -> std::io::Result<()> {
    let path = folder.join("flow.local.json");
    let mut local: serde_json::Map<String, serde_json::Value> = std::fs::read_to_string(&path)
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default();
    local.insert(id.to_string(), serde_json::json!([x.round(), y.round()]));
    std::fs::write(path, serde_json::to_string_pretty(&local)?)
}

/// Draws every screen, at its top-left corner `origins[k]`, visible in a `view_w` x `view_h` view for camera `(zoom, pan_x, pan_y)` (the board point
/// at the view's top-left corner, in board units) over the board background. Each screen is drawn as its
/// `lod` texture when one is given and zoom is at or below `LOD`; otherwise, when zoom is at or below 1.0, as
/// the texture `full` returns for it together with the scale it was rasterized at; otherwise, or when `full`
/// returns nothing, by replaying its display list.
/// Returns how many screens were drawn.
pub fn draw_board<'a>(
    painter: &mut impl PaintScene,
    scenes: &[Scene],
    origins: &[(f64, f64)],
    lod: Option<&[ImageData]>,
    full: impl Fn(usize) -> Option<(&'a ImageData, f64)>,
    cam: (f64, f64, f64),
    view_w: f64,
    view_h: f64,
) -> usize {
    let (zoom, px, py) = cam;
    painter.fill(
        Fill::NonZero,
        Affine::IDENTITY,
        Color::from_rgb8(0xe9, 0xe7, 0xe2),
        None,
        &Rect::new(0.0, 0.0, view_w, view_h),
        anyrender::AntiAliasing::Enabled,
    );
    let shown = visible(origins, cam, view_w, view_h);
    for &k in &shown {
        let (x, y) = origins[k];
        let at = Affine::translate(((x - px) * zoom, (y - py) * zoom));
        let texture = match lod {
            Some(tex) if zoom <= LOD => Some((&tex[k], LOD)),
            _ if zoom <= 1.0 => full(k),
            _ => None,
        };
        match texture {
            Some((image, scale)) => painter.draw_image(
                ImageBrush {
                    image,
                    sampler: Default::default(),
                },
                at * Affine::scale(zoom / scale),
            ),
            None => scenes[k].replay(painter, at * Affine::scale(zoom)),
        }
    }
    shown.len()
}

/// Camera at fraction `t` (0 to 1) of a sweep over a `board_w` x `board_h` board seen in a `view_w` x `view_h`
/// view: zoom goes from 0.06 (whole board) to 1.0 (one screen) and back while the view pans from the board's
/// top-left corner across to its right edge and halfway down. Returns `(zoom, pan_x, pan_y)`, the board point
/// at the view's top-left corner in board units.
pub fn sweep_camera(t: f64, board_w: f64, board_h: f64, view_w: f64, view_h: f64) -> (f64, f64, f64) {
    let zoom = 0.06 + 0.94 * (0.5 - 0.5 * (t * std::f64::consts::TAU).cos());
    (
        zoom,
        t * (board_w - view_w / zoom).max(0.0),
        0.5 * t * (board_h - view_h / zoom).max(0.0),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `flow` places a screen from `flow.local.json` first, then from its own `x`/`y`, else 80 px right of the
    /// screen before it, and shows the chosen variant's file.
    #[test]
    fn flow_positions_screens_local_first_then_flow_then_row() {
        let folder = std::env::temp_dir().join(format!("canvas-flow-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(
            folder.join("flow.json"),
            r#"{"version":1,"screens":[
                {"id":"a","file":"a.html","x":100,"y":50},
                {"id":"b","file":"b.html","variants":[{"id":"b2","file":"b2.html"}],"chosen":"b2"},
                {"id":"c","file":"c.html","x":0,"y":0}],
                "edges":[{"id":"ab","from":"a","to":"b"},{"id":"ax","from":"a","to":"decisao"}]}"#,
        )
        .unwrap();
        std::fs::write(folder.join("flow.local.json"), r#"{"c":[7,9]}"#).unwrap();
        let f = flow(&folder);
        assert_eq!(f.labels, vec!["a", "b", "c"]);
        assert_eq!(f.origins, vec![(100.0, 50.0), (100.0 + FW + 80.0, 50.0), (7.0, 9.0)]);
        assert_eq!(f.files[1], folder.join("b2.html"));
        assert_eq!(f.edges, vec![(0, 1, String::new())]);
        save_local(&folder, &f.ids[0], (12.4, 30.6)).unwrap();
        let moved = flow(&folder).origins;
        std::fs::remove_dir_all(&folder).unwrap();
        assert_eq!(moved[0], (12.0, 31.0));
        assert_eq!(moved[2], (7.0, 9.0));
    }

    /// A decision without a position sits centred 400 px below the screen it comes from, gets an arrow from that
    /// screen, and its labelled branches become arrows from it.
    #[test]
    fn flow_places_decisions_below_their_screen_with_their_branches() {
        let folder = std::env::temp_dir().join(format!("canvas-decision-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(
            folder.join("flow.json"),
            r#"{"version":1,"screens":[{"id":"a","file":"a.html"},{"id":"b","file":"b.html"}],
                "decisions":[{"id":"q","label":"Gerente?","from":"a"}],
                "edges":[{"id":"yes","from":"q","to":"b","label":"Sim"}]}"#,
        )
        .unwrap();
        let f = flow(&folder);
        std::fs::remove_dir_all(&folder).unwrap();
        let below = Rect::new(FW / 2.0 - DECISION_W / 2.0, FH + 400.0, FW / 2.0 + DECISION_W / 2.0, FH + 400.0 + DECISION_H);
        assert_eq!(f.decisions, vec![("Gerente?".to_string(), below)]);
        assert_eq!(f.edges, vec![(0, 2, String::new()), (2, 1, "Sim".to_string())]);
        assert_eq!(f.anchors, vec![Some(0)]);
    }
}

#[cfg(test)]
mod edge_tests {
    use super::*;

    /// An arrow between screens side by side runs from the right side of the left one to the left side of the
    /// other; between screens one above the other, from the bottom side to the top side.
    #[test]
    fn arrow_leaves_and_enters_the_facing_sides() {
        let (_, tip, dir) = edge_paths(&nodes(&[(0.0, 0.0), (FW + 200.0, 0.0)], &[]), &[(0, 1)], usize::MAX).remove(0);
        assert_eq!((tip, dir), (Point::new(FW + 200.0, FH / 2.0), Vec2::new(1.0, 0.0)));
        let (path, tip, dir) = edge_paths(&nodes(&[(0.0, 0.0), (0.0, FH + 300.0)], &[]), &[(0, 1)], usize::MAX).remove(0);
        assert_eq!((tip, dir), (Point::new(FW / 2.0, FH + 300.0), Vec2::new(0.0, 1.0)));
        assert_eq!(path.elements()[0], peniko::kurbo::PathEl::MoveTo(Point::new(FW / 2.0, FH)));
    }

    /// An arrow whose straight line would cross a screen between its ends arcs over it onto the top of its target.
    #[test]
    fn arrow_arcs_over_a_screen_in_its_way() {
        let row = [(0.0, 0.0), (FW + 80.0, 0.0), (2.0 * (FW + 80.0), 0.0)];
        let (path, tip, dir) = edge_paths(&nodes(&row, &[]), &[(0, 2)], usize::MAX).remove(0);
        assert_eq!((tip, dir), (Point::new(2.0 * (FW + 80.0) + FW / 2.0, 0.0), Vec2::new(0.0, 1.0)));
        let peniko::kurbo::PathEl::CurveTo(c1, _, _) = path.elements()[1] else { panic!("a curve") };
        assert_eq!(c1.y, -120.0 - 2.0 * (FW + 80.0) / 5.0);
        let (_, _, dir) = edge_paths(&nodes(&row, &[]), &[(0, 1)], usize::MAX).remove(0);
        assert_eq!(dir, Vec2::new(1.0, 0.0));
    }

    /// Two arrows leaving the right side of one screen start at a third and two thirds of it, the upper one going
    /// to the upper target.
    #[test]
    fn arrows_sharing_a_side_get_points_of_their_own() {
        let origins = [(0.0, 0.0), (FW + 400.0, 1.2 * FH), (FW + 400.0, -1.2 * FH)];
        let paths = edge_paths(&nodes(&origins, &[]), &[(0, 1), (0, 2)], usize::MAX);
        let start = |k: usize| match paths[k].0.elements()[0] {
            peniko::kurbo::PathEl::MoveTo(p) => p,
            _ => panic!("a start"),
        };
        assert_eq!(start(1), Point::new(FW, FH / 3.0));
        assert_eq!(start(0), Point::new(FW, 2.0 * FH / 3.0));
    }
}

#[cfg(test)]
mod route_tests {
    use super::*;

    /// An arrow whose preferred sides would cut through a screen takes the other pair of facing sides when that
    /// line is clear, instead of arcing over the board.
    #[test]
    fn arrow_takes_the_other_axis_when_the_first_is_blocked() {
        let boxes = [
            Rect::new(0.0, 0.0, FW, FH),
            Rect::new(FW + 80.0, 0.0, 2.0 * FW + 80.0, FH),
            Rect::new(FW / 2.0 - DECISION_W / 2.0, FH + 160.0, FW / 2.0 + DECISION_W / 2.0, FH + 160.0 + DECISION_H),
        ];
        let (out, inn, top) = edge_route(&boxes, 2, 1);
        assert_eq!((out, inn, top), (Vec2::new(0.0, -1.0), Vec2::new(0.0, 1.0), None));
        assert!(crosses(Point::new(-10.0, 5.0), Point::new(10.0, 5.0), Rect::new(0.0, 0.0, 4.0, 10.0)));
        assert!(!crosses(Point::new(-10.0, 10.0), Point::new(10.0, 10.0), Rect::new(0.0, 0.0, 4.0, 10.0)));
    }
}

#[cfg(test)]
mod diamond_tests {
    use super::*;

    /// Two arrows leaving the same side of a diamond both start at its vertex, the middle of that side.
    #[test]
    fn arrows_meet_a_diamond_at_its_vertex() {
        let boxes = [
            Rect::new(0.0, 0.0, FW, FH),
            Rect::new(0.0, -2.0 * FH, FW, -FH),
            Rect::new(FW / 2.0 - DECISION_W / 2.0, FH + 400.0, FW / 2.0 + DECISION_W / 2.0, FH + 400.0 + DECISION_H),
        ];
        let paths = edge_paths(&boxes, &[(2, 0), (2, 1)], 2);
        for (path, _, _) in &paths {
            assert_eq!(path.elements()[0], peniko::kurbo::PathEl::MoveTo(Point::new(FW / 2.0, FH + 400.0)));
        }
    }
}
