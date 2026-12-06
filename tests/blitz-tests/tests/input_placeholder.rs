use blitz_test_harness::Harness;

/// Returns the placeholder text and its `::placeholder` color (red, green, blue) laid out for the element matching
/// `selector`, or `None` when that text input has no placeholder.
fn placeholder(harness: &Harness, selector: &str) -> Option<(String, (f32, f32, f32))> {
    let doc = harness.base();
    let id = doc.query_selector(selector).unwrap().unwrap();
    let input = doc.get_node(id)?.element_data()?.text_input_data()?;
    let placeholder = input.placeholder.as_ref()?;
    assert!(placeholder.editor.try_layout().is_some());
    let color = placeholder.style.get_inherited_text().color.components;
    Some((placeholder.editor.raw_text().to_string(), (color.0, color.1, color.2)))
}

/// Text inputs and textareas lay out their `placeholder` in the color of their `::placeholder`; an input without
/// one, or with an empty one, has none.
#[test]
fn text_inputs_lay_out_their_placeholder_in_its_style() {
    let harness = Harness::from_html(
        "<html><head><style>textarea::placeholder { color: rgb(255, 0, 0) }</style></head><body>\
         <input id=a placeholder=Email><textarea id=b placeholder=Message></textarea>\
         <input id=c><input id=d placeholder=''></body></html>",
    );
    let (text, (r, g, b)) = placeholder(&harness, "#a").unwrap();
    assert_eq!(text, "Email");
    assert!((r - 117.0 / 255.0).abs() < 1e-3 && r == g && g == b);
    assert_eq!(placeholder(&harness, "#b"), Some(("Message".into(), (1.0, 0.0, 0.0))));
    assert_eq!(placeholder(&harness, "#c"), None);
    assert_eq!(placeholder(&harness, "#d"), None);
}
