use blitz_test_harness::Harness;

/// A closed single `<select>` shows only its selected option, or its first option when none is selected, and a
/// `multiple` select shows none of them.
#[test]
fn closed_select_shows_its_selected_option() {
    let harness = Harness::from_html(
        "<html><body>\
         <select><option id=a1>A</option><option id=a2 selected>B</option></select>\
         <select><option id=b1>C</option><option id=b2>D</option></select>\
         <select multiple><option id=c1 selected>E</option></select></body></html>",
    );
    let shown = |selector: &str| harness.layout_rect(selector).height > 0.0;
    assert_eq!(
        ["#a1", "#a2", "#b1", "#b2", "#c1"].map(shown),
        [false, true, true, false, false]
    );
}
