use anyrender::recording::RenderCommand;
use kurbo::{Affine, Point, Rect, Shape, Vec2};

/// Rewrites `commands` relative to an origin: the transform of the first command that carries one (every command but
/// a layer pop). Each transform `t` becomes `origin⁻¹ * t` with its coefficients rounded to 1/4096, so two recordings of
/// the same drawing under different translations and scales give equal commands. Returns the origin and the rewritten
/// commands, or `None` when no command carries a transform or the origin cannot be inverted.
pub fn normalize(commands: &[RenderCommand]) -> Option<(Affine, Vec<RenderCommand>)> {
    let mut out = commands.to_vec();
    let origin = *out.iter_mut().find_map(transform_mut)?;
    if origin.determinant().abs() < 1e-12 {
        return None;
    }
    let back = origin.inverse();
    for t in out.iter_mut().filter_map(transform_mut) {
        *t = Affine::new((back * *t).as_coeffs().map(|c| (c * 4096.0).round() / 4096.0));
    }
    Some((origin, out))
}

/// A mutable reference to the transform of `cmd`, or `None` for a layer pop.
fn transform_mut(cmd: &mut RenderCommand) -> Option<&mut Affine> {
    match cmd {
        RenderCommand::PushLayer(c) => Some(&mut c.transform),
        RenderCommand::PushClipLayer(c) => Some(&mut c.transform),
        RenderCommand::PushMaskLayer(c) => Some(&mut c.transform),
        RenderCommand::PopLayer => None,
        RenderCommand::Stroke(c) => Some(&mut c.transform),
        RenderCommand::Fill(c) => Some(&mut c.transform),
        RenderCommand::GlyphRun(c) => Some(&mut c.transform),
        RenderCommand::BoxShadow(c) => Some(&mut c.transform),
    }
}

/// The device-space box `cmd` may draw on: a fill's shape, a stroke's shape grown by the line width, a glyph run's
/// glyph positions each grown by twice the font size, a box shadow's box grown by its offset, spread and three standard
/// deviations plus one pixel, and the clip of a layer with a filter. `None` for every other command.
pub fn command_bounds(cmd: &RenderCommand) -> Option<Rect> {
    match cmd {
        RenderCommand::Fill(c) => Some(c.transform.transform_rect_bbox(c.shape.bounding_box())),
        RenderCommand::Stroke(c) => {
            Some(c.transform.transform_rect_bbox(c.shape.bounding_box().inflate(c.style.width, c.style.width)))
        }
        RenderCommand::GlyphRun(c) => {
            let pad = c.font_size as f64 * 2.0;
            c.glyphs
                .iter()
                .map(|g| Rect::new(g.x as f64 - pad, g.y as f64 - pad, g.x as f64 + pad, g.y as f64 + pad))
                .map(|p| c.transform.transform_rect_bbox(p))
                .reduce(|a, b| a.union(b))
        }
        RenderCommand::BoxShadow(c) => {
            let grow = c.spread.abs() + 3.0 * c.std_dev + c.offset.x.abs().max(c.offset.y.abs()) + 1.0;
            Some(c.transform.transform_rect_bbox(c.box_shape.rect.inflate(grow, grow)))
        }
        RenderCommand::PushLayer(c) if c.filter.is_some() => Some(c.transform.transform_rect_bbox(c.clip.bounding_box())),
        _ => None,
    }
}

/// The union of [`command_bounds`] over `commands` drawn under `transform`, rounded out to whole pixels and grown by one
/// pixel, or `None` when they draw nothing.
pub fn bounds(commands: &[RenderCommand], transform: Affine) -> Option<Rect> {
    commands
        .iter()
        .filter_map(|cmd| {
            let mut cmd = cmd.clone();
            if let Some(t) = transform_mut(&mut cmd) {
                *t = transform * *t;
            }
            command_bounds(&cmd)
        })
        .reduce(|a, b| a.union(b))
        .map(|r| r.expand().inflate(1.0, 1.0))
}

/// The part of `origin` without its translation.
pub fn linear(origin: Affine) -> Affine {
    origin.with_translation(Vec2::ZERO)
}

/// The transform that draws commands normalized at `origin` (see [`normalize`]) into an atlas at the scale and rotation
/// of `origin`, so that their [`bounds`] `b` under [`linear`]`(origin)` land at `slot`, keeping the fractional part of
/// the translation of `origin` so that the pixel grid meets the drawing as it does on screen.
pub fn atlas_transform(origin: Affine, b: Rect, slot: Point) -> Affine {
    Affine::translate(slot.to_vec2() - b.origin().to_vec2() + fract(origin.translation())) * linear(origin)
}

/// The transform that draws the atlas area `slot` (filled with [`atlas_transform`] for a drawing normalized at
/// `stamped`) where the same drawing normalized at `now` belongs on screen. When `now` and `stamped` share their scale and
/// rotation and their translations differ by whole pixels, atlas pixels land exactly on screen pixels; otherwise the
/// image is scaled or rotated by `linear(now) * linear(stamped)⁻¹`.
pub fn screen_transform(stamped: Affine, now: Affine, b: Rect, slot: Point) -> Affine {
    Affine::translate(now.translation())
        * linear(now)
        * linear(stamped).inverse()
        * Affine::translate(b.origin().to_vec2() - fract(stamped.translation()) - slot.to_vec2())
}

/// The fractional parts of `v`, each in `[0, 1)`.
fn fract(v: Vec2) -> Vec2 {
    Vec2::new(v.x - v.x.floor(), v.y - v.y.floor())
}

/// `commands` with every layer pop that is followed, after only other such pops, by a push of the same layer removed
/// together with that push, so that a layer closed and opened again at once stays open instead. Draws the same as
/// `commands` when they are balanced.
pub fn merge_layers(commands: Vec<RenderCommand>) -> Vec<RenderCommand> {
    let mut out = Vec::with_capacity(commands.len());
    let mut open: Vec<RenderCommand> = Vec::new();
    let mut closing = 0;
    for cmd in commands {
        match cmd {
            RenderCommand::PopLayer => closing += 1,
            RenderCommand::PushLayer(_) | RenderCommand::PushClipLayer(_) | RenderCommand::PushMaskLayer(_)
                if closing > 0 && open[open.len() - closing] == cmd =>
            {
                closing -= 1;
            }
            cmd => {
                for _ in 0..closing {
                    open.pop();
                    out.push(RenderCommand::PopLayer);
                }
                closing = 0;
                if matches!(
                    cmd,
                    RenderCommand::PushLayer(_) | RenderCommand::PushClipLayer(_) | RenderCommand::PushMaskLayer(_)
                ) {
                    open.push(cmd.clone());
                }
                out.push(cmd);
            }
        }
    }
    out.extend((0..closing).map(|_| RenderCommand::PopLayer));
    out
}

pub struct Shelf {
    width: u32,
    height: u32,
    x: u32,
    y: u32,
    row: u32,
}

impl Shelf {
    /// An empty `width` × `height` area that [`Shelf::place`] fills in rows (shelves).
    pub fn new(width: u32, height: u32) -> Self {
        Self { width, height, x: 0, y: 0, row: 0 }
    }

    /// The top-left corner for a `w` × `h` rectangle: right of the last one on the current shelf, or at the start of a
    /// new shelf below the current one when it does not fit across. `None` when it fits on neither; a refused rectangle
    /// takes no room.
    pub fn place(&mut self, w: u32, h: u32) -> Option<(u32, u32)> {
        if w > self.width {
            return None;
        }
        let (mut x, mut y, mut row) = (self.x, self.y, self.row);
        if x + w > self.width {
            y += row;
            x = 0;
            row = 0;
        }
        if y + h > self.height {
            return None;
        }
        (self.x, self.y, self.row) = (x + w, y, row.max(h));
        Some((x, y))
    }
}
