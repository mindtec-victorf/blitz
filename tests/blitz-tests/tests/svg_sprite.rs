use blitz_test_harness::{Harness, HarnessOptions};

#[test]
fn use_of_a_symbol_in_another_svg_draws_it() {
    let h = Harness::from_html_with(r##"<html><body style="margin:0">
        <svg style="display:none"><symbol id="i-chev" viewBox="0 0 24 24"><path d="m6 9 6 6 6-6"/></symbol></svg>
        <svg id="icon" style="width:24px;height:24px;stroke:#000;fill:none"><use href="#i-chev"/></svg>
        </body></html>"##, HarnessOptions { width: 100, height: 100, ..Default::default() });
    let icon = h.node("#icon");
    let doc = h.base();
    let tree = doc.get_node(icon).unwrap().element_data().unwrap().svg_data().expect("parsed svg");
    assert!(tree.root().has_children(), "the sprite symbol was not drawn");
}
