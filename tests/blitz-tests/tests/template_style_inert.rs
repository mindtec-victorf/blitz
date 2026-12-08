use blitz_dom::DocumentConfig;
use blitz_html::{HtmlDocument, HtmlProvider};
use blitz_traits::shell::{ColorScheme, Viewport};
use std::sync::Arc;

/// Lays out `html` in an 800x600 viewport and returns the width of the element with id `t`.
fn width_of_t(html: &str) -> f32 {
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
    doc.get_node(id).unwrap().final_layout().size.width
}

/// Checks that a `<style>` inside a `<template>` does not style the document, while the same `<style>` outside it
/// does.
#[test]
fn style_inside_template_is_inert() {
    let rule = "<style>#t { display: block; width: 123px }</style>";
    let inert = width_of_t(&format!(r#"<template>{rule}</template><div id="t" style="width: 50px"></div>"#));
    let live = width_of_t(&format!(r#"{rule}<div id="t"></div>"#));
    assert_eq!(inert, 50.0);
    assert_eq!(live, 123.0);
}
