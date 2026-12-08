use blitz_dom::DocumentConfig;
use blitz_html::{HtmlDocument, HtmlProvider};
use blitz_traits::shell::{ColorScheme, Viewport};
use std::sync::Arc;

/// Lays out `<div>aa<span id="t" style="{span_style}">x</span><span id="b">bb</span></div>` in an
/// 800x600 viewport and returns the bounding rect of `#t` as (x, width) and the x of `#b`.
fn layout(span_style: &str) -> (f64, f64, f64) {
    let html = format!(
        r#"<body style="margin:0;font:16px monospace"><div>aa<span id="t" style="{span_style}">x</span><span id="b">bb</span></div></body>"#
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
    let rect = |selector: &str| {
        let id = doc.query_selector(selector).unwrap().unwrap();
        doc.get_client_bounding_rect(id).unwrap()
    };
    let (t, b) = (rect("#t"), rect("#b"));
    (t.x, t.width, b.x)
}

/// Checks that the inline-axis padding and visible border of a non-atomic inline element widen
/// its box and push the following text, that its margin pushes the text without widening the
/// box, and that a border width with `border-style: none` takes no space.
#[test]
fn inline_padding_border_and_margin_take_space() {
    let (plain_x, plain_width, plain_next) = layout("");
    let (x, width, next) = layout("padding: 0 20px");
    assert_eq!(
        (x, width, next),
        (plain_x, plain_width + 40.0, plain_next + 40.0)
    );
    let (x, width, next) = layout("border-left: 7px solid red");
    assert_eq!(
        (x, width, next),
        (plain_x, plain_width + 7.0, plain_next + 7.0)
    );
    let (x, width, next) = layout("margin: 0 20px");
    assert_eq!(
        (x, width, next),
        (plain_x + 20.0, plain_width, plain_next + 40.0)
    );
    let (x, width, next) = layout("border-left-width: 7px");
    assert_eq!((x, width, next), (plain_x, plain_width, plain_next));
}
