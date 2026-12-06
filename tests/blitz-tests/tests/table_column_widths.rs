use blitz_test_harness::Harness;

/// An auto-layout table wider than its content shares the extra width among its columns in proportion to their
/// content widths, as browsers do: 100px and 300px of content in an 800px table become 200px and 600px columns.
#[test]
fn extra_width_follows_content_width() {
    let html = "<html><body style='margin: 0'><table style='width: 800px; border-spacing: 0'><tr>\
                <td id=a style='padding: 0'><div style='width: 100px; height: 1px'></div></td>\
                <td id=b style='padding: 0'><div style='width: 300px; height: 1px'></div></td>\
                </tr></table></body></html>";
    let harness = Harness::from_html(html);
    assert_eq!(harness.layout_rect("#a").width, 200.0);
    assert_eq!(harness.layout_rect("#b").width, 600.0);
}
