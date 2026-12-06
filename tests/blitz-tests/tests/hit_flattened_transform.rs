use blitz_test_harness::Harness;

/// An element flattened by `transform: scaleX(0)` is not hit, so the point falls through to the element under it.
#[test]
fn flattened_element_is_not_hit() {
    let harness = Harness::from_html(
        "<html><body style=\"margin:0\"><div id=under style=\"position:relative;height:80px\">\
         <div id=flat style=\"position:absolute;inset:0;transform:scaleX(0)\"></div></div></body></html>",
    );
    let doc = harness.base();
    let hit = doc.hit(10.0, 40.0).expect("a hit");
    assert_eq!(Some(hit.node_id), harness.query("#under"));
}

/// A point on the bottom edge of a box lies outside it, as in Chrome: the box spans `[top, bottom)`.
#[test]
fn bottom_edge_is_outside_the_box() {
    let harness = Harness::from_html(
        "<html><body style=\"margin:0\"><div id=wrap style=\"height:200px\">\
         <div id=top style=\"height:120px\"></div></div></body></html>",
    );
    let doc = harness.base();
    let hit = doc.hit(5.0, 120.0).expect("a hit");
    assert_eq!(Some(hit.node_id), harness.query("#wrap"));
}
