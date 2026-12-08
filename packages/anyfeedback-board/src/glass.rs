use anyrender::Scene;
#[cfg(test)]
use anyrender::recording::{LayerCommand, RenderCommand};

pub const BLUR: bool = false;

pub struct Split {
    pub sheets: Vec<Scene>,
    pub glasses: Vec<anyrender_vello_gpu::quads::Cut>,
}

/// Cuts `scene` at its glasses as [`anyrender_vello_gpu::quads::cut`] cuts its commands (every `PushLayer` whose
/// backdrop filter is a blur the GPU compositor draws): `sheets[0]` paints what comes before the first glass and
/// `sheets[i]` the glass `i - 1` and what follows it up to the next glass, each a scene with `scene`'s tolerance, and
/// `glasses[i]` is the cut layer as recorded with the box of the clips open around it. A scene without a glass is one sheet equal to it.
pub fn split(scene: &Scene) -> Split {
    let (parts, glasses) = anyrender_vello_gpu::quads::cut(&scene.commands);
    let sheets = parts.into_iter().map(|commands| Scene { commands, tolerance: scene.tolerance }).collect();
    Split { sheets, glasses }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyrender::PaintScene;
    use anyrender::filters::{Filter, FilterEffect};
    use peniko::kurbo::{Affine, Rect, Shape};
    use peniko::{Color, Fill};

    fn glass_layer(clip: Rect, sigma: f32) -> RenderCommand {
        RenderCommand::PushLayer(LayerCommand {
            fill: Fill::NonZero,
            blend: peniko::BlendMode::default(),
            alpha: 1.0,
            transform: Affine::IDENTITY,
            clip: clip.to_path(0.1),
            filter: None,
            backdrop_filter: Some(std::sync::Arc::new(Filter::single(FilterEffect::blur(sigma), clip))),
        })
    }

    fn rect(s: &mut Scene, r: Rect, c: Color) {
        s.fill(Fill::NonZero, Affine::IDENTITY, c, None, &r, anyrender::AntiAliasing::Enabled);
    }

    #[test]
    fn a_scene_without_glass_is_one_sheet() {
        let mut s = Scene::new();
        rect(&mut s, Rect::new(0.0, 0.0, 10.0, 10.0), Color::WHITE);
        let cut = split(&s);
        assert!(cut.glasses.is_empty());
        assert_eq!(cut.sheets.len(), 1);
        assert_eq!(cut.sheets[0].commands, s.commands);
    }

    #[test]
    fn a_glass_inside_a_clip_reopens_the_clip() {
        let mut s = Scene::new();
        s.push_clip_layer(Fill::NonZero, Affine::IDENTITY, &Rect::new(0.0, 0.0, 100.0, 100.0));
        s.commands.push(glass_layer(Rect::new(10.0, 10.0, 50.0, 50.0), 4.0));
        rect(&mut s, Rect::new(20.0, 20.0, 30.0, 30.0), Color::WHITE);
        s.pop_layer();
        s.pop_layer();
        let cut = split(&s);
        assert_eq!(cut.glasses.len(), 1);
        assert!(cut.glasses[0].layer.backdrop_filter.is_some());
        assert_eq!(cut.glasses[0].within, Some(Rect::new(0.0, 0.0, 100.0, 100.0)));
        let kinds = |sc: &Scene| sc.commands.iter().map(|c| match c {
            RenderCommand::PushClipLayer(_) => "clip",
            RenderCommand::PushLayer(l) if l.backdrop_filter.is_some() => "glass",
            RenderCommand::PushLayer(_) => "layer",
            RenderCommand::PopLayer => "pop",
            RenderCommand::Fill(_) => "fill",
            _ => "other",
        }).collect::<Vec<_>>();
        assert_eq!(kinds(&cut.sheets[0]), ["clip", "pop"]);
        assert_eq!(kinds(&cut.sheets[1]), ["clip", "layer", "fill", "pop", "pop"]);
    }

    #[test]
    fn sheets_in_order_paint_like_the_scene() {
        let (w, h) = (120u32, 80u32);
        let mut s = Scene::new();
        rect(&mut s, Rect::new(0.0, 0.0, 120.0, 80.0), Color::WHITE);
        rect(&mut s, Rect::new(0.0, 0.0, 60.0, 80.0), Color::from_rgb8(200, 40, 40));
        s.commands.push(glass_layer(Rect::new(20.0, 10.0, 100.0, 70.0), 0.0));
        rect(&mut s, Rect::new(20.0, 10.0, 100.0, 70.0), Color::from_rgba8(255, 255, 255, 90));
        s.pop_layer();
        rect(&mut s, Rect::new(40.0, 30.0, 70.0, 45.0), Color::from_rgb8(10, 10, 200));
        let paint = |sc: &Scene| crate::render_cpu(|p| sc.replay(p, Affine::IDENTITY), w, h);
        let want = paint(&s);
        let cut = split(&s);
        assert_eq!(cut.sheets.len(), 2);
        let mut got = paint(&cut.sheets[0]);
        for sheet in &cut.sheets[1..] {
            let top = paint(sheet);
            for (d, t) in got.chunks_exact_mut(4).zip(top.chunks_exact(4)) {
                let keep = 255 - t[3] as u32;
                for c in 0..4 {
                    d[c] = (t[c] as u32 + (d[c] as u32 * keep + 127) / 255).min(255) as u8;
                }
            }
        }
        let worst = want.iter().zip(&got).map(|(a, b)| a.abs_diff(*b)).max().unwrap();
        assert!(worst <= 2, "sheets differ from the scene by {worst}");
    }
}
