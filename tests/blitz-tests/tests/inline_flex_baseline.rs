use blitz_test_harness::Harness;

/// An `inline-flex` box inside a block that is itself a flex item keeps its baseline, so the line it sits on is only as
/// tall as the box, as in Chrome.
#[test]
fn inline_flex_in_flex_item_keeps_line_height() {
    let harness = Harness::from_html(
        "<html><body style=\"margin:0;font:16px/1 sans-serif\">\
         <ul style=\"display:flex;margin:0;padding:0;list-style:none\">\
         <li id=li><a style=\"display:inline-flex;height:40px;align-items:center\">x</a></li></ul></body></html>",
    );
    assert_eq!(harness.layout_rect("#li").height, 40.0);
}
