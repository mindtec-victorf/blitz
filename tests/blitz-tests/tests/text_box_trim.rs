use blitz_dom::{DocumentConfig, FontContext};
use blitz_html::{HtmlDocument, HtmlProvider};
use blitz_traits::shell::{ColorScheme, Viewport};
use std::sync::Arc;

/// Lays out one `div` holding "mesmo" at 100px with a 100px line height and the given `text-box` value, and returns
/// its height, which is 0 when no font is available.
fn height(text_box: &str) -> f32 {
    let mut doc = HtmlDocument::from_html(
        &format!(
            r#"<style>body {{ margin: 0 }} div {{ font-size: 100px; line-height: 100px; width: max-content; text-box: {text_box} }}</style><div>mesmo</div>"#
        ),
        DocumentConfig {
            viewport: Some(Viewport::new(800, 600, 1.0, ColorScheme::Light)),
            html_parser_provider: Some(Arc::new(HtmlProvider) as _),
            font_ctx: Some(FontContext::new()),
            ..Default::default()
        },
    );
    doc.resolve(0.0);
    let id = doc.query_selector("div").unwrap().unwrap();
    doc.get_node(id).unwrap().final_layout().size.height
}

/// Checks that trimming either side shrinks the line box, and that trimming both removes the sum of the two trims.
/// Passes without checking when no font is available.
#[test]
fn trims_add_up_and_shrink_the_box() {
    let none = height("none");
    let start = height("trim-start ex alphabetic");
    let end = height("trim-end ex alphabetic");
    let both = height("trim-both ex alphabetic");
    if none == 0.0 {
        return;
    }
    assert_eq!(none, 100.0);
    assert!(start < none && end < none);
    assert!(both > 0.0 && both < start && both < end);
    assert!((none - start + none - end - (none - both)).abs() < 1.0);
}

/// Checks that trimming the start to the cap height keeps at least as much as trimming it to the x-height.
#[test]
fn cap_trims_less_than_ex() {
    assert!(height("trim-start cap alphabetic") >= height("trim-start ex alphabetic"));
}
