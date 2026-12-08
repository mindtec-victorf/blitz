#[path = "common/board.rs"]
mod board;

use anyrender::{PaintScene, Scene};
use anyrender_vello_cpu::VelloCpuImageRenderer;
use blitz_paint::{PaintPart, paint_part};
use blitz_dom::{BaseDocument, CopyStyleGetters, NodeId};
use board::{fh, FW, bake_one, css_path, load, paint, save_png};
use peniko::kurbo::{Affine, Rect, Stroke};
use peniko::Color;
use std::path::Path;

/// The box, in CSS px in the viewport, of the glyphs of the text nodes `own` (direct children of element `id` of
/// `doc`): the union, over the lines that `id` or an anonymous box inside it (as a button's) lays out, of the runs
/// styled by `id`, by one of those anonymous boxes or by those nodes, each as tall as its line. `None` when no such line holds that text.
fn own_text_rect(doc: &BaseDocument, id: NodeId, own: &[NodeId]) -> Option<Rect> {
    let mut roots = vec![id];
    let mut k = 0;
    while k < roots.len() {
        let node = doc.get_node(roots[k])?;
        let kids = node.layout_children.borrow();
        roots.extend(kids.iter().flatten().copied().filter(|&c| doc.get_node(c).is_some_and(|c| c.is_anonymous())));
        k += 1;
    }
    let mut rect: Option<Rect> = None;
    for &root in &roots {
        let node = doc.get_node(root)?;
        let Some(inline) = node.element_data().and_then(|el| el.inline_layout_data.as_ref()) else { continue };
        let Some(outer) = doc.layout_client_rect(root) else { continue };
        let layout = node.final_layout();
        let (ox, oy) = (
            outer.x + (layout.border.left + layout.padding.left) as f64,
            outer.y + (layout.border.top + layout.padding.top + inline.block_offset) as f64,
        );
        for line in inline.layout.lines() {
            let m = line.metrics();
            for item in line.items() {
                if let parley::PositionedLayoutItem::GlyphRun(run) = item
                    && (roots.contains(&run.style().brush.id) || own.contains(&run.style().brush.id))
                {
                    let r = Rect::new(
                        ox + run.offset() as f64,
                        oy + m.block_min_coord as f64,
                        ox + (run.offset() + run.advance()) as f64,
                        oy + m.block_max_coord as f64,
                    );
                    rect = Some(rect.map_or(r, |acc| acc.union(r)));
                }
            }
        }
    }
    rect
}

/// `color` in sRGB as `#rrggbbaa`, each channel rounded to the nearest of 256 steps.
fn hex(color: &style::color::AbsoluteColor) -> String {
    let [r, g, b, a] = *color.to_color_space(style::color::ColorSpace::Srgb).raw_components();
    let byte = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u8;
    format!("#{:02x}{:02x}{:02x}{:02x}", byte(r), byte(g), byte(b), byte(a))
}

/// The layers element `id` of `doc` adds, as JSON objects with `kind`, `selector`, `x`, `y`, `width`, `height` (CSS px
/// in the viewport), for a box its `fill`, its border as `border_width` and `border_color` when all four sides match or as `borders` (an object
/// from `top`, `right`, `bottom`, `left` to `width` and `color`, visible sides only) otherwise, and its corner radius as `radius`
/// when all four match or as `radii` (top-left, top-right, bottom-right, bottom-left) otherwise (CSS px, each at most half the
/// shorter side, as it is drawn), and its `shadow` (the computed `box-shadow`, as CSS writes it), where it has them, and for text its `text`, `color`, `font_family` (as CSS writes it),
/// `font_size` (CSS px) and `font_weight` (colours as [`hex`] writes them): an `image` layer for an `img`, `svg`, `canvas` or `video` element or one
/// with a background image; a `box` layer for one with a visible background colour, a visible border on any side or a shadow; a `text` layer for one with text
/// of its own (its direct text children, whitespace collapsed), boxed by [`own_text_rect`] where the element lays out
/// those lines itself and by the element's own box otherwise. Elements that are not rendered, are hidden, are fully
/// transparent (`opacity: 0` on themselves or an ancestor) or are at
/// most 1 px wide or tall (such as visually hidden text for screen readers) add none.
fn layers_of(doc: &BaseDocument, id: NodeId) -> Vec<serde_json::Value> {
    let Some(node) = doc.get_node(id) else { return Vec::new() };
    let (Some(el), Some(styles)) = (node.element_data(), node.primary_styles()) else { return Vec::new() };
    if styles.get_box().display.is_none()
        || styles.get_inherited_box().visibility != style::computed_values::visibility::T::Visible
    {
        return Vec::new();
    }
    let mut up = Some(id);
    while let Some(n) = up.and_then(|u| doc.get_node(u)) {
        if n.primary_styles().is_some_and(|s| s.get_effects().opacity == 0.0) {
            return Vec::new();
        }
        up = n.parent;
    }
    let Some(r) = doc.get_client_bounding_rect(id) else { return Vec::new() };
    if r.width <= 1.0 || r.height <= 1.0 {
        return Vec::new();
    }
    let layer = |kind: &str| {
        serde_json::json!({"kind": kind, "selector": css_path(doc, id), "x": r.x, "y": r.y, "width": r.width, "height": r.height})
    };
    let mut out = Vec::new();
    let tag = el.name.local.as_ref();
    if matches!(tag, "img" | "svg" | "canvas" | "video") || el.background_images.iter().any(Option::is_some) {
        out.push(layer("image"));
    }
    let background = styles.get_background().background_color.resolve_to_absolute(&styles.clone_color());
    let widths = node.final_layout().border;
    let bs = styles.get_border();
    let sides: Vec<(&str, f32, String)> = [
        ("top", widths.top, &bs.border_top_color),
        ("right", widths.right, &bs.border_right_color),
        ("bottom", widths.bottom, &bs.border_bottom_color),
        ("left", widths.left, &bs.border_left_color),
    ]
    .into_iter()
    .filter_map(|(side, w, c)| {
        let c = c.resolve_to_absolute(&styles.clone_color());
        (w > 0.0 && c.alpha > 0.0).then(|| (side, w, hex(&c)))
    })
    .collect();
    let shadow = &styles.get_effects().box_shadow;
    if background.alpha > 0.0 || !sides.is_empty() || !shadow.0.is_empty() {
        let mut b = layer("box");
        if !shadow.0.is_empty() {
            b["shadow"] = style_traits::ToCss::to_css_string(shadow).into();
        }
        if background.alpha > 0.0 {
            b["fill"] = hex(&background).into();
        }
        if sides.len() == 4 && sides.iter().all(|s| s.1 == sides[0].1 && s.2 == sides[0].2) {
            b["border_width"] = sides[0].1.into();
            b["border_color"] = sides[0].2.clone().into();
        } else if !sides.is_empty() {
            b["borders"] = sides.iter().map(|(side, w, c)| (side.to_string(), serde_json::json!({"width": w, "color": c}))).collect::<serde_json::Map<_, _>>().into();
        }
        let corner = |c: &style::values::computed::BorderCornerRadius| {
            let v = c.0.width.0.resolve(style::values::computed::CSSPixelLength::new(r.width as f32)).px() as f64;
            v.min(r.width.min(r.height) / 2.0)
        };
        let radii = [
            corner(&bs.border_top_left_radius),
            corner(&bs.border_top_right_radius),
            corner(&bs.border_bottom_right_radius),
            corner(&bs.border_bottom_left_radius),
        ];
        if radii.iter().all(|&v| v == radii[0]) {
            if radii[0] > 0.0 {
                b["radius"] = radii[0].into();
            }
        } else {
            b["radii"] = radii.to_vec().into();
        }
        out.push(b);
    }
    let own: Vec<NodeId> = node
        .children
        .iter()
        .copied()
        .filter(|&c| doc.get_node(c).is_some_and(|c| c.is_text_node()))
        .collect();
    let joined: Vec<String> = own.iter().filter_map(|&c| doc.get_node(c)).map(|c| c.text_content()).collect();
    let text = joined.join(" ").split_whitespace().collect::<Vec<_>>().join(" ");
    if !text.is_empty() && tag != "svg" {
        let mut t = layer("text");
        if let Some(b) = own_text_rect(doc, id, &own) {
            let b = doc.transform_rect_to_viewport(
                id,
                blitz_dom::BoundingRect { x: b.x0, y: b.y0, width: b.width(), height: b.height() },
            );
            t["x"] = b.x.into();
            t["y"] = b.y.into();
            t["width"] = b.width.into();
            t["height"] = b.height.into();
        }
        let font = styles.get_font();
        t["text"] = text.into();
        t["color"] = hex(&styles.clone_color()).into();
        t["font_family"] = style_traits::ToCss::to_css_string(&font.font_family).into();
        t["font_size"] = font.font_size.computed_size().px().into();
        t["font_weight"] = font.font_weight.value().into();
        out.push(t);
    }
    out
}

/// Every layer of the elements under `id` in `doc`, in document order (parents before their children), as
/// [`layers_of`] finds them. Inside an `svg` element only the `svg` itself counts.
fn all_layers(doc: &BaseDocument, id: NodeId, out: &mut Vec<(NodeId, serde_json::Value)>) {
    out.extend(layers_of(doc, id).into_iter().map(|l| (id, l)));
    let Some(node) = doc.get_node(id) else { return };
    if node.element_data().is_some_and(|el| &*el.name.local == "svg") {
        return;
    }
    for &child in node.children.iter() {
        all_layers(doc, child, out);
    }
}

/// Splits the screen in the HTML file given as the first argument into layers taken from its DOM, with no AI, and
/// prints them as a JSON array (see [`layers_of`]). With a second argument, also saves to that PNG file the screen
/// with each layer outlined: images in blue, boxes in green, text in red. With a third argument, a folder, also
/// saves there each layer as `NNN-kind.png` (NNN its index in the JSON array) and adds
/// to its JSON object `png` (`file`, and `x`, `y`, `width`, `height` in CSS px in the viewport): the layer's box, grown
/// to whatever the layer paints up to 64 px outside it (such as a shadow), cut out of a transparent page, as tall as its content and laid out
/// for the screen's viewport, where only that layer is painted, with none of its descendants and nothing behind it (see
/// [`blitz_paint::PaintPart`]; an image layer of an element that is not `img`, `svg`, `canvas` or `video` is its
/// background).
const SPILL: usize = 64;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let rt = tokio::runtime::Runtime::new().unwrap();
    let _guard = rt.enter();
    let mut doc = load(&Path::new(&args[0]).canonicalize().unwrap());
    let mut found = Vec::new();
    let base: &BaseDocument = &doc;
    all_layers(base, base.root_element().id, &mut found);
    let (ids, mut layers): (Vec<NodeId>, Vec<serde_json::Value>) = found.into_iter().unzip();
    if let Some(folder) = args.get(2) {
        std::fs::create_dir_all(folder).unwrap();
        let root = doc.root_element();
        let page = (root.final_layout().size.height as f64).max(root.scrollable_overflow().y1).max(fh()).ceil();
        for (k, (l, &id)) in layers.iter_mut().zip(&ids).enumerate() {
            let clamp = |v: f64, max: f64| v.round().clamp(0.0, max) as usize;
            let (mut x0, mut y0) = (clamp(l["x"].as_f64().unwrap(), FW), clamp(l["y"].as_f64().unwrap(), page));
            let mut x1 = clamp(l["x"].as_f64().unwrap() + l["width"].as_f64().unwrap(), FW);
            let mut y1 = clamp(l["y"].as_f64().unwrap() + l["height"].as_f64().unwrap(), page);
            if x1 <= x0 || y1 <= y0 {
                continue;
            }
            let replaced = doc.get_node(id).and_then(|n| n.element_data()).is_some_and(|el| {
                matches!(&*el.name.local, "img" | "svg" | "canvas" | "video")
            });
            let part = match l["kind"].as_str() {
                Some("text") => PaintPart::Text,
                Some("image") if replaced => PaintPart::Image,
                _ => PaintPart::Box,
            };
            let mut scene = Scene::new();
            let top = y0.saturating_sub(SPILL);
            let band = (y1 + SPILL).min(page as usize) - top;
            paint_part(&mut scene, doc.as_mut(), 1.0, FW as u32, (top + band) as u32, 0, 0, id, part);
            let pixels = anyrender::render_to_buffer::<VelloCpuImageRenderer, _>(
                |p| scene.replay(p, Affine::translate((0.0, -(top as f64)))),
                FW as u32,
                band as u32,
            );
            let row = FW as usize * 4;
            for (i, p) in pixels.chunks(4).enumerate() {
                if p[3] > 0 {
                    let (x, y) = (i % FW as usize, top + i / FW as usize);
                    (x0, y0, x1, y1) = (x0.min(x), y0.min(y), x1.max(x + 1), y1.max(y + 1));
                }
            }
            let cut: Vec<u8> = (y0..y1)
                .flat_map(|y| pixels[(y - top) * row + x0 * 4..(y - top) * row + x1 * 4].chunks(4))
                .flat_map(|p| {
                    let a = p[3];
                    let straight = |c: u8| if a == 0 { 0 } else { ((c as u32 * 255 + a as u32 / 2) / a as u32).min(255) as u8 };
                    [straight(p[0]), straight(p[1]), straight(p[2]), a]
                })
                .collect();
            let name = format!("{k:03}-{}.png", l["kind"].as_str().unwrap_or("layer"));
            save_png(&Path::new(folder).join(&name), &cut, (x1 - x0) as u32, (y1 - y0) as u32);
            l["png"] = serde_json::json!({"file": name, "x": x0, "y": y0, "width": x1 - x0, "height": y1 - y0});
        }
    }
    println!("{}", serde_json::to_string_pretty(&layers).unwrap());
    if let Some(out) = args.get(1).filter(|out| !out.is_empty()) {
        let mut scene = paint(&mut doc);
        for l in &layers {
            let rect = Rect::new(0.0, 0.0, l["width"].as_f64().unwrap(), l["height"].as_f64().unwrap())
                .with_origin((l["x"].as_f64().unwrap(), l["y"].as_f64().unwrap()))
                .inset(-1.0);
            let ink = match l["kind"].as_str() {
                Some("image") => Color::from_rgb8(0x1f, 0x6f, 0xeb),
                Some("box") => Color::from_rgb8(0x1a, 0x9e, 0x4b),
                _ => Color::from_rgb8(0xd9, 0x2d, 0x20),
            };
            scene.stroke(&Stroke::new(2.0), Affine::IDENTITY, ink, None, &rect, anyrender::AntiAliasing::Enabled);
        }
        let image = bake_one(&scene, 1.0);
        save_png(Path::new(out), image.data.data(), FW as u32, fh() as u32);
        eprintln!("{} camadas; contorno em {out}", layers.len());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Painting one part of an element leaves out its children, its other parts and everything behind it.
    #[test]
    fn a_part_paints_alone() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let _guard = rt.enter();
        let file = std::env::temp_dir().join("layers-part.html");
        std::fs::write(
            &file,
            "<html><body style=\"margin:0;background:#f00;font:40px sans-serif\"><div id=card style=\"width:400px;height:200px;background:#00f\">\
             MMMM<div style=\"width:100px;height:50px;background:#0f0\"></div></div></body></html>",
        )
        .unwrap();
        let mut doc = load(&file);
        let card = doc.query_selector("#card").unwrap().unwrap();
        let mut alone = |part: PaintPart| {
            let mut scene = Scene::new();
            paint_part(&mut scene, doc.as_mut(), 1.0, FW as u32, fh() as u32, 0, 0, card, part);
            bake_one(&scene, 1.0).data.data().to_vec()
        };
        let (boxed, text) = (alone(PaintPart::Box), alone(PaintPart::Text));
        let at = |image: &[u8], x: usize, y: usize| image[(y * FW as usize + x) * 4..][..4].to_vec();
        assert_eq!(at(&boxed, 20, 70), vec![0, 0, 255, 255]);
        assert_eq!(at(&boxed, 20, 20), vec![0, 0, 255, 255]);
        assert_eq!(at(&boxed, 390, 190), vec![0, 0, 255, 255]);
        assert_eq!(at(&text, 390, 190), vec![0, 0, 0, 0]);
        assert_eq!(at(&boxed, 500, 300), vec![0, 0, 0, 0]);
        assert!((0..120).any(|x| at(&text, x, 30)[3] > 0));
    }

    /// The text and background of an inline element are its own parts, apart from its parent's text.
    #[test]
    fn an_inline_element_has_its_own_parts() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let _guard = rt.enter();
        let file = std::env::temp_dir().join("layers-inline.html");
        std::fs::write(
            &file,
            "<html><body style=\"margin:0;font:40px monospace\"><p id=p style=\"margin:0\">MMMM<span id=s style=\"background:#0f0\">WWWW</span></p></body></html>",
        )
        .unwrap();
        let mut doc = load(&file);
        let p = doc.query_selector("#p").unwrap().unwrap();
        let span = doc.query_selector("#s").unwrap().unwrap();
        let mut alone = |id: NodeId, part: PaintPart| {
            let mut scene = Scene::new();
            paint_part(&mut scene, doc.as_mut(), 1.0, FW as u32, fh() as u32, 0, 0, id, part);
            bake_one(&scene, 1.0).data.data().to_vec()
        };
        let ink = |image: &[u8], xs: std::ops::Range<usize>| xs.into_iter().any(|x| (0..50).any(|y| image[(y * FW as usize + x) * 4 + 3] > 0));
        let (own, theirs, back) = (alone(p, PaintPart::Text), alone(span, PaintPart::Text), alone(span, PaintPart::Box));
        assert!(ink(&own, 0..80) && !ink(&own, 110..180));
        assert!(ink(&theirs, 110..180) && !ink(&theirs, 0..80));
        assert!(ink(&back, 110..180) && !ink(&back, 0..80));
    }
}
