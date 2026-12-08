use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use anyrender::recording::RenderCommand;
use anyrender::{
    AntiAliasing, BoxShadowKind, Filter, Glyph, NormalizedCoord, PaintRef, PaintScene,
    RenderContext, Scene,
};
use blitz_dom::{BaseDocument, NodeId};
use kurbo::{Affine, Rect, Shape, Stroke, Vec2};
use peniko::{BlendMode, Color, Fill, FontData, StyleRef};

use crate::{BlitzDomPainter, CustomWidgetSceneMap};

pub struct UiLayers {
    pub statics: Vec<Scene>,
    pieces: Vec<(Piece, Vec<RenderCommand>)>,
}

impl UiLayers {
    /// The node of each piece, in the order [`paint_pieces`] paints them: the live node, or the custom widget's node.
    pub fn nodes(&self) -> Vec<NodeId> {
        self.pieces
            .iter()
            .map(|(p, _)| match p {
                Piece::Widget(id, _) | Piece::Node(id, ..) => *id,
            })
            .collect()
    }
}

pub struct PaintedPiece {
    pub scene: Scene,
    pub open: usize,
    pub stamp: bool,
}

#[derive(Clone, Copy)]
enum Piece {
    Widget(NodeId, Affine),
    Node(NodeId, Affine, Rect),
}

pub(crate) struct Capture {
    live: HashSet<NodeId>,
    pieces: Vec<Piece>,
}

impl Capture {
    /// Notes `node_id` as the next piece, painted under `transform` within `clip`, and returns true when it is one of
    /// the live nodes (which are then left out of the recording); returns false otherwise.
    pub(crate) fn take_node(&mut self, node_id: NodeId, transform: Affine, clip: Rect) -> bool {
        let live = self.live.contains(&node_id);
        if live {
            self.pieces.push(Piece::Node(node_id, transform, clip));
        }
        live
    }

    /// Notes the custom widget of `node_id`, drawn under `transform`, as the next piece.
    pub(crate) fn take_widget(&mut self, node_id: NodeId, transform: Affine) {
        self.pieces.push(Piece::Widget(node_id, transform));
    }
}

struct SplitRecorder {
    scene: Scene,
    open: Vec<usize>,
    splits: Vec<(usize, Vec<usize>)>,
    exact: bool,
}

impl SplitRecorder {
    /// Pushes `index` (the layer push just recorded) on the open layer stack, and marks the split inexact when the
    /// widget was already drawn and this layer blends other than normal source-over or has a backdrop filter.
    fn opened(&mut self, index: usize) {
        if !self.splits.is_empty() {
            if let RenderCommand::PushLayer(cmd) = &self.scene.commands[index] {
                if cmd.blend != BlendMode::default() || cmd.backdrop_filter.is_some() {
                    self.exact = false;
                }
            }
        }
        self.open.push(index);
    }
}

impl RenderContext for SplitRecorder {}

impl PaintScene for SplitRecorder {
    /// Clears the recording and the open layer stack.
    fn reset(&mut self) {
        self.scene.reset();
        self.open.clear();
    }

    /// Records a layer push and keeps it on the open layer stack.
    fn push_layer(
        &mut self,
        fill: Fill,
        blend: impl Into<BlendMode>,
        alpha: f32,
        transform: Affine,
        clip: &impl Shape,
        filter: Option<Arc<Filter>>,
        backdrop_filter: Option<Arc<Filter>>,
    ) {
        let index = self.scene.commands.len();
        self.scene
            .push_layer(fill, blend, alpha, transform, clip, filter, backdrop_filter);
        self.opened(index);
    }

    /// Records a clip layer push and keeps it on the open layer stack.
    fn push_clip_layer(&mut self, fill: Fill, transform: Affine, clip: &impl Shape) {
        let index = self.scene.commands.len();
        self.scene.push_clip_layer(fill, transform, clip);
        self.opened(index);
    }

    /// Records a mask layer push and keeps it on the open layer stack.
    fn push_mask_layer(
        &mut self,
        fill: Fill,
        mode: anyrender::MaskMode,
        transform: Affine,
        clip: &impl Shape,
    ) {
        let index = self.scene.commands.len();
        self.scene.push_mask_layer(fill, mode, transform, clip);
        self.opened(index);
    }

    /// Records a layer pop and drops the top of the open layer stack.
    fn pop_layer(&mut self) {
        self.open.pop();
        self.scene.pop_layer();
    }

    /// Records a stroke.
    fn stroke<'a>(
        &mut self,
        style: &Stroke,
        transform: Affine,
        brush: impl Into<PaintRef<'a>>,
        brush_transform: Option<Affine>,
        shape: &impl Shape,
        anti_aliasing: AntiAliasing,
    ) {
        self.scene
            .stroke(style, transform, brush, brush_transform, shape, anti_aliasing);
    }

    /// Records a fill.
    fn fill<'a>(
        &mut self,
        style: Fill,
        transform: Affine,
        brush: impl Into<PaintRef<'a>>,
        brush_transform: Option<Affine>,
        shape: &impl Shape,
        anti_aliasing: AntiAliasing,
    ) {
        self.scene
            .fill(style, transform, brush, brush_transform, shape, anti_aliasing);
    }

    /// Records a glyph run.
    fn draw_glyphs<'a, 's: 'a>(
        &'s mut self,
        font: &'a FontData,
        font_size: f32,
        hint: bool,
        normalized_coords: &'a [NormalizedCoord],
        embolden: Vec2,
        style: impl Into<StyleRef<'a>>,
        brush: impl Into<PaintRef<'a>>,
        brush_alpha: f32,
        transform: Affine,
        glyph_transform: Option<Affine>,
        glyphs: impl Iterator<Item = Glyph> + Clone,
        anti_aliasing: AntiAliasing,
    ) {
        self.scene.draw_glyphs(
            font,
            font_size,
            hint,
            normalized_coords,
            embolden,
            style,
            brush,
            brush_alpha,
            transform,
            glyph_transform,
            glyphs,
            anti_aliasing,
        );
    }

    /// Records a box shadow.
    fn draw_box_shadow(
        &mut self,
        transform: Affine,
        box_shape: &anyrender::NonUniformRoundedRect,
        offset: Vec2,
        spread: f64,
        std_dev: f64,
        color: Color,
        kind: BoxShadowKind,
    ) {
        self.scene
            .draw_box_shadow(transform, box_shape, offset, spread, std_dev, color, kind);
    }

    /// Records nothing (the scene is an empty placeholder for a piece) and notes a split point: the command index
    /// and the open layer pushes. The split becomes inexact when an open layer is a mask or has an opacity below
    /// `1 - 1/512`, blending or a filter.
    fn append_scene(&mut self, _scene: Scene, _scene_transform: Affine) {
        for &index in &self.open {
            match &self.scene.commands[index] {
                RenderCommand::PushClipLayer(_) => {}
                RenderCommand::PushLayer(cmd)
                    if cmd.alpha >= 1.0 - 1.0 / 512.0
                        && cmd.blend == BlendMode::default()
                        && cmd.filter.is_none()
                        && cmd.backdrop_filter.is_none() => {}
                _ => self.exact = false,
            }
        }
        self.splits.push((self.scene.commands.len(), self.open.clone()));
    }
}

/// Paints `doc` as [`crate::paint_scene`] would with the same arguments, but split into static scenes and pieces
/// painted again each frame ([`paint_pieces`]): each custom widget, and each node of `live` (with its descendants)
/// that the paint reaches. `statics` has one scene more than there are pieces: the scene before each piece ends by
/// closing the layers open around it, and the scene after it starts by opening them again, so drawing `statics[0]`,
/// piece 0, `statics[1]`, ... in order gives what [`crate::paint_scene`] gives. With `cull`, only the elements that meet
/// that rectangle (in the document's CSS px) are painted, as [`crate::paint_scene_within`] does. Returns `None` when the
/// document has sub-documents, when a layer open around a piece is a mask or has an opacity below `1 - 1/512`, blending
/// or a filter, or when a layer drawn after a piece blends with or filters what is under it.
#[allow(clippy::too_many_arguments)]
pub fn record_layers(
    doc: &mut BaseDocument,
    scale: f64,
    width: u32,
    height: u32,
    x_offset: u32,
    y_offset: u32,
    live: &HashSet<NodeId>,
    cull: Option<Rect>,
) -> Option<UiLayers> {
    if !doc.sub_document_node_ids().is_empty() {
        return None;
    }
    let capture = RefCell::new(Capture { live: live.clone(), pieces: Vec::new() });
    let mut rec = SplitRecorder {
        scene: Scene::new(),
        open: Vec::new(),
        splits: Vec::new(),
        exact: true,
    };
    let map: CustomWidgetSceneMap = HashMap::new();
    let mut painter = BlitzDomPainter::new(
        doc,
        scale,
        width,
        height,
        x_offset as f64,
        y_offset as f64,
        &map,
    );
    painter.capture = Some(&capture);
    painter.cull = cull;
    painter.paint_scene(&mut rec);
    let pieces = capture.into_inner().pieces;
    if !rec.exact || pieces.len() != rec.splits.len() {
        return None;
    }
    let tolerance = rec.scene.tolerance;
    let all = rec.scene.commands;
    let mut taken = 0;
    let mut statics = Vec::new();
    let mut reopen: Vec<RenderCommand> = Vec::new();
    let mut out = Vec::new();
    for (piece, (at, open)) in pieces.into_iter().zip(rec.splits) {
        let open: Vec<RenderCommand> = open.iter().map(|&i| all[i].clone()).collect();
        let mut scene = std::mem::take(&mut reopen);
        scene.extend(all[taken..at].iter().cloned());
        scene.extend(open.iter().map(|_| RenderCommand::PopLayer));
        statics.push(Scene { tolerance, commands: scene });
        reopen = open.clone();
        out.push((piece, open));
        taken = at;
    }
    let mut last = reopen;
    last.extend(all[taken..].iter().cloned());
    statics.push(Scene { tolerance, commands: last });
    Some(UiLayers { statics, pieces: out })
}

/// Paints every piece of `layers` again for the current state of `doc` (with `render_ctx` for the resources custom
/// widgets register), each into its own scene inside the layers open around it: a custom widget at the place
/// [`record_layers`] found for it, and a live node with its descendants under the transform and clip it was reached
/// with. A piece whose node is gone or has no size gives a scene with only the open layers and their pops. Each
/// [`PaintedPiece`] holds the piece's `scene`, which starts with `open` layer pushes (the layers open around the piece)
/// and ends with as many layer pops, and `stamp`: true for a live node, whose drawing the renderer may keep as an image
/// and move, false for a custom widget. With `cull`, a piece paints only the elements that meet that rectangle (in the
/// document's CSS px).
#[allow(clippy::too_many_arguments)]
pub fn paint_pieces(
    doc: &mut BaseDocument,
    render_ctx: &mut impl RenderContext,
    layers: &UiLayers,
    scale: f64,
    width: u32,
    height: u32,
    x_offset: u32,
    y_offset: u32,
    cull: Option<Rect>,
) -> Vec<PaintedPiece> {
    #[allow(unused_mut)]
    let mut map: CustomWidgetSceneMap = HashMap::new();
    #[cfg(feature = "custom-widget")]
    crate::build_custom_widget_scenes(&mut map, doc, render_ctx, scale);
    let mut painter = BlitzDomPainter::new(doc, scale, width, height, x_offset as f64, y_offset as f64, &map);
    painter.cull = cull;
    let doc_id = doc.id();
    layers
        .pieces
        .iter()
        .map(|(piece, open)| {
            let mut scene = Scene::new();
            scene.commands.extend(open.iter().cloned());
            match *piece {
                Piece::Widget(node_id, transform) => {
                    if let Some(widget) = map.get(&(doc_id, node_id)).and_then(|s| s.take()) {
                        scene.append_scene(widget, transform);
                    }
                }
                Piece::Node(node_id, transform, clip) => {
                    if doc.get_node(node_id).is_some() {
                        painter.render_node(&mut scene, node_id, transform, clip);
                    }
                }
            }
            scene.commands.extend(open.iter().map(|_| RenderCommand::PopLayer));
            PaintedPiece { scene, open: open.len(), stamp: matches!(piece, Piece::Node(..)) }
        })
        .collect()
}
