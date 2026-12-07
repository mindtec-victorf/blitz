use anyrender::Scene;
use anyrender::recording::RenderCommand;
use peniko::kurbo::{Affine, Rect, Shape};

const LOOKAHEAD: usize = 64;
const MARGIN: f64 = 2.0;

/// The area, in the coordinates the scene is recorded in, that command `c` can paint: the box of its shape (a stroke's
/// widened by its width, a glyph run's taken from its glyph positions widened by the font size, a box shadow's grown by
/// its spread and three standard deviations and moved by its offset, a layer's the box of its clip) under its transform,
/// grown by `MARGIN` for antialiasing; none for a pop and for a layer with a filter or backdrop filter, whose reach is
/// not bounded by its clip.
pub fn command_bounds(c: &RenderCommand) -> Option<Rect> {
    let (rect, t) = match c {
        RenderCommand::PushLayer(l) => {
            if l.filter.is_some() || l.backdrop_filter.is_some() {
                return None;
            }
            (l.clip.bounding_box(), l.transform)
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

/// The areas of the scene that differ between the recordings `old` and `new` of the same page: the commands are paired
/// in order, a mismatch skipping ahead up to `LOOKAHEAD` commands in either list to the nearest equal one, and every
/// command left unpaired adds its [`command_bounds`] (the clip of a changed layer covers what it holds). The areas come
/// merged so none overlap ([`merge`]); an empty list means nothing changed. Returns none when an unpaired command has no
/// bounds, so the whole scene must be painted again.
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
/// [`command_bounds`] miss it is left out, and so is a layer whose clip misses it, with everything up to its pop;
/// commands without bounds are kept. Replaying the result paints the same pixels inside `area` as `scene` does.
pub fn within(scene: &Scene, area: Rect) -> Scene {
    let mut out = Scene { tolerance: scene.tolerance, commands: Vec::new() };
    let mut skip = 0usize;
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
        let misses = command_bounds(c).is_some_and(|b| b.intersect(area).is_zero_area());
        if misses && push {
            skip = 1;
        } else if !misses {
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
        let buf = anyrender::render_to_buffer::<anyrender_vello_cpu::VelloCpuImageRenderer, _>(
            |p| part.replay(p, place),
            pw,
            ph,
        );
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
