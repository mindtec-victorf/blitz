use blitz_dom::DocumentConfig;
use blitz_html::{HtmlDocument, HtmlProvider};
use blitz_traits::shell::{ColorScheme, Viewport};
use std::sync::Arc;

/// Checks that a flex container whose width its parent sets below its horizontal padding keeps a
/// border box as wide as that padding, whether the parent stretches it in a flex column or sizes
/// it as a block.
#[test]
fn flex_container_is_never_narrower_than_its_padding() {
    let html = r#"<body style="margin:0">
        <div style="display:flex;flex-direction:column;width:0"><section style="display:flex;padding:0 20px">ab</section></div>
        <div style="width:0"><section style="display:flex;padding:0 20px">ab</section></div>
    </body>"#;
    let mut doc = HtmlDocument::from_html(
        html,
        DocumentConfig {
            viewport: Some(Viewport::new(800, 600, 1.0, ColorScheme::Light)),
            html_parser_provider: Some(Arc::new(HtmlProvider) as _),
            ..Default::default()
        },
    );
    doc.resolve(0.0);
    let widths: Vec<f32> = doc
        .query_selector_all("section")
        .unwrap()
        .into_iter()
        .map(|id| doc.get_node(id).unwrap().final_layout().size.width)
        .collect();
    assert_eq!(widths, [40.0, 40.0]);
}
