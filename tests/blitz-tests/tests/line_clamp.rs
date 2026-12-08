use blitz_dom::DocumentConfig;
use blitz_html::{HtmlDocument, HtmlProvider};
use blitz_traits::shell::{ColorScheme, Viewport};
use std::sync::Arc;

/// Lays out a 100px wide paragraph of ten words with 20px lines under `clamp` and returns its
/// height.
fn clamped_height(clamp: &str) -> f32 {
    let html = format!(
        r#"<body style="margin:0;font:16px/20px monospace"><p id="t" style="width:100px;margin:0;overflow:hidden;{clamp}">one two three four five six seven eight nine ten</p></body>"#
    );
    let mut doc = HtmlDocument::from_html(
        &html,
        DocumentConfig {
            viewport: Some(Viewport::new(800, 600, 1.0, ColorScheme::Light)),
            html_parser_provider: Some(Arc::new(HtmlProvider) as _),
            ..Default::default()
        },
    );
    doc.resolve(0.0);
    let id = doc.query_selector("#t").unwrap().unwrap();
    doc.get_node(id).unwrap().final_layout().size.height
}

/// Checks that `line-clamp` and the legacy `-webkit-line-clamp` cut a block container to its
/// first lines, and that a clamp above the line count changes nothing.
#[test]
fn line_clamp_keeps_the_first_lines() {
    let unclamped = clamped_height("");
    assert!(unclamped > 40.0);
    assert_eq!(clamped_height("line-clamp: 2"), 40.0);
    assert_eq!(clamped_height("display: -webkit-box; -webkit-box-orient: vertical; -webkit-line-clamp: 2"), 40.0);
    assert_eq!(clamped_height("-webkit-line-clamp: 99"), unclamped);
}
