use blitz_dom::DocumentConfig;
use blitz_dom::net::{Resource, ResourceLoadResponse};
use blitz_dom::text::FontFaceOverrides;
use blitz_html::{HtmlDocument, HtmlProvider};
use blitz_traits::shell::{ColorScheme, Viewport};
use std::sync::Arc;

const DEJAVU: &[u8] = include_bytes!("../../../examples/todomvc/assets/DejaVuSans.woff2");

/// Checks that a `ch` length resolves again once the web font its element names finishes loading,
/// so the box takes the width of 10 zeros of that font instead of the fallback's.
#[test]
fn ch_lengths_follow_a_late_web_font() {
    let html = r#"<body style="margin:0"><div id="t" style="font: 20px LateFont, monospace; width: 10ch"></div></body>"#;
    let mut doc = HtmlDocument::from_html(
        html,
        DocumentConfig {
            viewport: Some(Viewport::new(800, 600, 1.0, ColorScheme::Light)),
            html_parser_provider: Some(Arc::new(HtmlProvider) as _),
            ..Default::default()
        },
    );
    doc.resolve(0.0);
    let id = doc.query_selector("#t").unwrap().unwrap();
    let before = doc.get_node(id).unwrap().final_layout().size.width;

    doc.load_resource(ResourceLoadResponse {
        request_id: 0,
        node_id: None,
        resolved_url: None,
        result: Ok(Resource::Font(
            wuff::decompress_woff2(DEJAVU).unwrap().into(),
            FontFaceOverrides {
                family_name: Some("LateFont".into()),
                ..Default::default()
            },
        )),
    });
    doc.resolve(0.0);
    let after = doc.get_node(id).unwrap().final_layout().size.width;

    assert_ne!(before, after);
    assert!((after - 127.2).abs() < 0.5, "10ch of DejaVu Sans at 20px is 127.2px, got {after}");
}
