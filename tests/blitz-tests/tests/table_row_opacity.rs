use anyrender::render_to_buffer;
use anyrender_vello_cpu::VelloCpuImageRenderer;
use blitz_dom::DocumentConfig;
use blitz_html::{HtmlDocument, HtmlProvider};
use blitz_paint::paint_scene;
use blitz_traits::shell::{ColorScheme, Viewport};
use std::sync::Arc;

/// A cell inside a row and a row group that each have `opacity: 0.5` is painted at a quarter of its opacity, so its
/// black background over white comes out light grey.
#[test]
fn row_and_row_group_opacity_reach_their_cells() {
    let mut doc = HtmlDocument::from_html(
        "<html><body style=\"margin:0;background:#fff\"><table style=\"border-spacing:0\">\
         <tbody style=\"opacity:.5\"><tr style=\"opacity:.5\">\
         <td style=\"width:20px;height:20px;padding:0;background:#000\"></td></tr></tbody></table></body></html>",
        DocumentConfig {
            viewport: Some(Viewport::new(40, 40, 1.0, ColorScheme::Light)),
            html_parser_provider: Some(Arc::new(HtmlProvider) as _),
            ..Default::default()
        },
    );
    doc.resolve(0.0);
    let buffer = render_to_buffer::<VelloCpuImageRenderer, _>(
        |scene| paint_scene(scene, doc.as_mut(), 1.0, 40, 40, 0, 0),
        40,
        40,
    );
    let red = buffer[(10 * 40 + 10) * 4];
    assert!((185..=195).contains(&red), "cell pixel {red}");
}
