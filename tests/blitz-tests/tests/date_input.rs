use blitz_test_harness::Harness;

/// A date input shows its `yyyy-mm-dd` value as `dd/mm/yyyy` text, and lines up with a text input of the same size
/// because both put their baseline on their centered text.
#[test]
fn date_input_shows_its_value_aligned_with_text_inputs() {
    let harness = Harness::from_html(
        "<!doctype html><html><body style=\"margin:0;font:14px sans-serif\">\
         <input id=d type=date value=2026-11-04 style=\"font:inherit;height:40px;width:200px\">\
         <input id=t value=x style=\"font:inherit;height:40px;width:200px\"></body></html>",
    );
    assert_eq!(harness.layout_rect("#d").y, harness.layout_rect("#t").y);
    assert!(harness.text_content("#d").contains("04/11/2026"));
}
