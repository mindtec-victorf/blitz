use anyrender::Scene;
use anyrender::recording::RenderCommand;
use peniko::kurbo::{Affine, Rect, Shape};

const LOOKAHEAD: usize = 64;
const MARGIN: f64 = 2.0;

/// The area, in the coordinates the scene is recorded in, that command `c` can paint: the box of its shape (a stroke's
/// widened by its width, a glyph run's taken from its glyph positions widened by the font size, a box shadow's grown by
/// its spread and three standard deviations and moved by its offset, a layer's the box of its clip) under its transform,
/// grown by `MARGIN` for antialiasing, a layer with a filter also by the filter's reach ([`reach`]); none for a pop.
pub fn command_bounds(c: &RenderCommand) -> Option<Rect> {
    let (rect, t) = match c {
        RenderCommand::PushLayer(l) => {
            let r = reach(l.filter.as_deref(), l.transform);
            return Some(l.transform.transform_rect_bbox(l.clip.bounding_box()).inflate(r.0 + MARGIN, r.1 + MARGIN));
        }
        RenderCommand::PushClipLayer(l) => (l.clip.bounding_box(), l.transform),
        RenderCommand::PushMaskLayer(l) => (l.clip.bounding_box(), l.transform),
        RenderCommand::PopLayer => return None,
        RenderCommand::Fill(f) => (f.shape.bounding_box(), f.transform),
        RenderCommand::Stroke(s) => (s.shape.bounding_box().inflate(s.style.width, s.style.width), s.transform),
        RenderCommand::GlyphRun(g) => {
            let size = g.font_size as f64;
            let mut glyphs = g.glyphs.iter();
            let first = glyphs.next()?;
            let mut r = Rect::new(first.x as f64, first.y as f64, first.x as f64, first.y as f64);
            for gl in glyphs {
                r = r.union_pt(peniko::kurbo::Point::new(gl.x as f64, gl.y as f64));
            }
            let r = Rect::new(r.x0 - size, r.y0 - size * 1.5, r.x1 + size * 1.5, r.y1 + size * 0.75);
            let r = g.glyph_transform.map_or(r, |gt| gt.transform_rect_bbox(r).union(r));
            (r, g.transform)
        }
        RenderCommand::BoxShadow(b) => {
            let grow = b.spread.abs() + b.std_dev * 3.0;
            (b.box_shape.rect.inflate(grow, grow) + b.offset, b.transform)
        }
    };
    Some(t.transform_rect_bbox(rect).inflate(MARGIN, MARGIN))
}

/// How far, as (x, y) in the scene's coordinates, `filter` applied under `transform` can move a pixel: the largest
/// side of the filter's expansion under the transform's linear part; (0, 0) without a filter.
pub fn reach(filter: Option<&anyrender::filters::Filter>, transform: Affine) -> (f64, f64) {
    filter.map_or((0.0, 0.0), |f| {
        let e = f.linear_bounds_expansion(&transform);
        (e.x0.abs().max(e.x1.abs()), e.y0.abs().max(e.y1.abs()))
    })
}

/// The box of the clip of each layer of `scene` with a backdrop filter, in the scene's coordinates, with the backdrop
/// filter's [`reach`].
fn backdrops(scene: &Scene) -> Vec<(Rect, (f64, f64))> {
    scene
        .commands
        .iter()
        .filter_map(|c| match c {
            RenderCommand::PushLayer(l) if l.backdrop_filter.is_some() => {
                Some((l.transform.transform_rect_bbox(l.clip.bounding_box()), reach(l.backdrop_filter.as_deref(), l.transform)))
            }
            _ => None,
        })
        .collect()
}

/// The areas of the scene that differ between the recordings `old` and `new` of the same page: the commands are paired
/// in order, a mismatch skipping ahead up to `LOOKAHEAD` commands in either list to the nearest equal one, and every
/// command left unpaired adds its [`command_bounds`] (the clip of a changed layer covers what it holds). Where an area
/// meets the clip of a layer with a backdrop filter in either recording, the part of the clip within the backdrop
/// filter's [`reach`] of the area is added too. The areas come merged so none overlap ([`merge`]); an empty list means
/// nothing changed. Returns none when an unpaired command has no bounds, so the whole scene must be painted again.
pub fn changed_area(old: &Scene, new: &Scene) -> Option<Vec<Rect>> {
    let (a, b) = (&old.commands, &new.commands);
    let (mut i, mut j) = (0, 0);
    let mut out = Vec::new();
    let add = |c: &RenderCommand, out: &mut Vec<Rect>| -> Option<()> {
        if matches!(c, RenderCommand::PopLayer) {
            return Some(());
        }
        out.push(command_bounds(c)?);
        Some(())
    };
    while i < a.len() && j < b.len() {
        if a[i] == b[j] {
            i += 1;
            j += 1;
            continue;
        }
        let in_old = (i + 1..a.len().min(i + 1 + LOOKAHEAD)).find(|&k| a[k] == b[j]);
        let in_new = (j + 1..b.len().min(j + 1 + LOOKAHEAD)).find(|&k| b[k] == a[i]);
        match (in_old, in_new) {
            (Some(k), n) if n.is_none_or(|n| k - i <= n - j) => {
                for c in &a[i..k] {
                    add(c, &mut out)?;
                }
                i = k;
            }
            (_, Some(n)) => {
                for c in &b[j..n] {
                    add(c, &mut out)?;
                }
                j = n;
            }
            _ => {
                add(&a[i], &mut out)?;
                add(&b[j], &mut out)?;
                i += 1;
                j += 1;
            }
        }
    }
    for c in a[i..].iter().chain(&b[j..]) {
        add(c, &mut out)?;
    }
    let glass: Vec<_> = backdrops(old).into_iter().chain(backdrops(new)).collect();
    let grown: Vec<Rect> = out
        .iter()
        .flat_map(|r| {
            glass
                .iter()
                .filter(|(clip, _)| !clip.intersect(*r).is_zero_area())
                .map(|(clip, (x, y))| r.inflate(*x, *y).intersect(*clip))
                .collect::<Vec<_>>()
        })
        .collect();
    out.extend(grown);
    Some(merge(out))
}

/// `rects` joined until no two overlap or touch: each pair that does is replaced by the box around both.
pub fn merge(mut rects: Vec<Rect>) -> Vec<Rect> {
    let mut joined = true;
    while joined {
        joined = false;
        let mut i = 0;
        while i < rects.len() {
            let mut k = i + 1;
            while k < rects.len() {
                let (r, s) = (rects[i], rects[k]);
                if r.x0 <= s.x1 && s.x0 <= r.x1 && r.y0 <= s.y1 && s.y0 <= r.y1 {
                    rects[i] = r.union(s);
                    rects.swap_remove(k);
                    joined = true;
                } else {
                    k += 1;
                }
            }
            i += 1;
        }
    }
    rects
}

/// The commands of `scene` that can paint inside `area` (in the scene's coordinates): a drawing command whose
/// [`command_bounds`] miss the area it is tested against is left out, and so is a layer whose bounds miss it, with
/// everything up to its pop; commands without bounds are kept. The area tested against is `area` grown by the
/// [`reach`] of every backdrop filter whose layer meets it, and, inside a layer with a filter, the area of the layer
/// around it grown by that filter's reach. Replaying the result paints the same pixels inside `area` as `scene` does.
pub fn within(scene: &Scene, area: Rect) -> Scene {
    let mut out = Scene { tolerance: scene.tolerance, commands: Vec::new() };
    let mut skip = 0usize;
    let base = backdrops(scene)
        .iter()
        .filter(|(clip, _)| !clip.intersect(area).is_zero_area())
        .fold(area, |a, (_, (x, y))| a.union(area.inflate(*x, *y)));
    let mut regions = vec![base];
    for c in &scene.commands {
        let push = matches!(c, RenderCommand::PushLayer(_) | RenderCommand::PushClipLayer(_) | RenderCommand::PushMaskLayer(_));
        if skip > 0 {
            if push {
                skip += 1;
            } else if matches!(c, RenderCommand::PopLayer) {
                skip -= 1;
            }
            continue;
        }
        let region = *regions.last().unwrap();
        let misses = command_bounds(c).is_some_and(|b| b.intersect(region).is_zero_area());
        if misses && push {
            skip = 1;
        } else if !misses {
            match c {
                RenderCommand::PushLayer(l) => {
                    let (x, y) = reach(l.filter.as_deref(), l.transform);
                    regions.push(region.inflate(x, y));
                }
                RenderCommand::PushClipLayer(_) | RenderCommand::PushMaskLayer(_) => regions.push(region),
                RenderCommand::PopLayer if regions.len() > 1 => {
                    regions.pop();
                }
                _ => {}
            }
            out.commands.push(c.clone());
        }
    }
    out
}

/// Paints again, into `image` (the RGBA pixels, `w` x `h`, of the piece of `scene` whose top-left corner is at pixel
/// `at` of the page rasterized at `scale`), the pixels of each of `areas` (in the scene's coordinates), each replayed on
/// the CPU on its own with only the commands [`within`] keeps for it and copied over the old pixels; areas outside the
/// piece are skipped. Returns how many pixels were painted.
pub fn repaint(image: &mut [u8], w: u32, h: u32, scene: &Scene, scale: f64, at: (u32, u32), areas: &[Rect]) -> u64 {
    let mut painted = 0;
    for r in areas {
        let x0 = ((r.x0 * scale).floor() - at.0 as f64).clamp(0.0, w as f64) as u32;
        let y0 = ((r.y0 * scale).floor() - at.1 as f64).clamp(0.0, h as f64) as u32;
        let x1 = ((r.x1 * scale).ceil() - at.0 as f64).clamp(0.0, w as f64) as u32;
        let y1 = ((r.y1 * scale).ceil() - at.1 as f64).clamp(0.0, h as f64) as u32;
        if x1 <= x0 || y1 <= y0 {
            continue;
        }
        let (pw, ph) = (x1 - x0, y1 - y0);
        let place = Affine::translate((-((at.0 + x0) as f64), -((at.1 + y0) as f64))) * Affine::scale(scale);
        let region = Rect::new(
            (at.0 + x0) as f64 / scale,
            (at.1 + y0) as f64 / scale,
            (at.0 + x1) as f64 / scale,
            (at.1 + y1) as f64 / scale,
        );
        let part = within(scene, region);
        let buf = crate::render_cpu(|p| part.replay(p, place), pw, ph);
        for row in 0..ph {
            let to = (((y0 + row) * w + x0) * 4) as usize;
            let from = (row * pw * 4) as usize;
            image[to..to + (pw * 4) as usize].copy_from_slice(&buf[from..from + (pw * 4) as usize]);
        }
        painted += (pw * ph) as u64;
    }
    painted
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyrender::PaintScene;
    use peniko::{Color, Fill};

    /// A 200 x 100 white scene with a red square at `x`, and a blue bar that never moves.
    fn scene(x: f64) -> Scene {
        let mut s = Scene::new();
        s.fill(Fill::NonZero, Affine::IDENTITY, Color::WHITE, None, &Rect::new(0.0, 0.0, 200.0, 100.0), anyrender::AntiAliasing::Enabled);
        s.fill(Fill::NonZero, Affine::IDENTITY, Color::from_rgb8(0, 0, 255), None, &Rect::new(0.0, 80.0, 200.0, 90.0), anyrender::AntiAliasing::Enabled);
        s.fill(Fill::NonZero, Affine::IDENTITY, Color::from_rgb8(255, 0, 0), None, &Rect::new(x, 10.0, x + 20.5, 30.5), anyrender::AntiAliasing::Enabled);
        s
    }

    /// `scene(x)` with a layer blurred by `std_dev` around the red square, and a glass layer over the right half
    /// whose backdrop is blurred by 6.
    fn filtered(x: f64, std_dev: f32) -> Scene {
        use anyrender::filters::{Filter, FilterEffect};
        let mut s = scene(x);
        let blur = |d: f32| Some(std::sync::Arc::new(Filter::single(FilterEffect::blur(d), Rect::new(0.0, 0.0, 200.0, 100.0))));
        s.commands.push(RenderCommand::PushLayer(anyrender::recording::LayerCommand {
            fill: Fill::NonZero,
            blend: peniko::BlendMode::default(),
            alpha: 1.0,
            transform: Affine::IDENTITY,
            clip: Rect::new(x, 10.0, x + 20.0, 30.0).to_path(0.1),
            filter: blur(std_dev),
            backdrop_filter: None,
        }));
        s.fill(Fill::NonZero, Affine::IDENTITY, Color::from_rgb8(0, 255, 0), None, &Rect::new(x, 10.0, x + 20.0, 30.0), anyrender::AntiAliasing::Enabled);
        s.commands.push(RenderCommand::PopLayer);
        s.commands.push(RenderCommand::PushLayer(anyrender::recording::LayerCommand {
            fill: Fill::NonZero,
            blend: peniko::BlendMode::default(),
            alpha: 1.0,
            transform: Affine::IDENTITY,
            clip: Rect::new(100.0, 0.0, 200.0, 100.0).to_path(0.1),
            filter: None,
            backdrop_filter: blur(6.0),
        }));
        s.commands.push(RenderCommand::PopLayer);
        s
    }

    #[test]
    fn a_filtered_layer_changes_only_its_area_grown_by_the_filter_reach() {
        let areas = changed_area(&filtered(10.0, 4.0), &filtered(10.0, 5.0)).unwrap();
        assert_eq!(areas.len(), 1, "{areas:?}");
        let r = areas[0];
        assert!(r.x0 < 10.0 - 12.0 && r.x1 > 30.0 + 12.0 && r.x1 < 100.0, "blur reach around the square, left of the glass: {r:?}");
    }

    #[test]
    fn a_change_under_a_glass_grows_by_its_backdrop_reach_inside_it() {
        let areas = changed_area(&filtered(150.0, 4.0), &filtered(150.0, 5.0)).unwrap();
        assert!(areas.iter().any(|r| r.x0 < 150.0 - 12.0 - 6.0 * 3.0 + 1.0 && r.x0 >= 100.0), "{areas:?}");
        let kept = within(&filtered(150.0, 4.0), Rect::new(105.0, 40.0, 110.0, 45.0));
        assert!(kept.commands.iter().any(|c| matches!(c, RenderCommand::PushLayer(l) if l.backdrop_filter.is_some())));
    }

    #[test]
    fn repainting_the_changed_area_matches_painting_everything() {
        let (old, new) = (scene(10.0), scene(60.0));
        assert_eq!(changed_area(&old, &old), Some(vec![]));
        let areas = changed_area(&old, &new).unwrap();
        assert!(areas.iter().all(|r| r.y1 < 80.0), "the bar that did not move is not repainted: {areas:?}");
        for scale in [1.0, 0.5] {
            let piece = (0, 0, (200.0 * scale) as u32, (100.0 * scale) as u32);
            let mut pixels = crate::bake_piece(&old, scale, piece).data.data().to_vec();
            repaint(&mut pixels, piece.2, piece.3, &new, scale, (0, 0), &areas);
            assert_eq!(pixels, crate::bake_piece(&new, scale, piece).data.data().to_vec());
        }
    }
}
