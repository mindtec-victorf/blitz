use blitz_test_harness::Harness;

/// `getBoundingClientRect` includes CSS transforms, as in Chrome: a box centred with `translate(-50%, -50%)` and its
/// children are reported where they are painted.
#[test]
fn bounding_rect_follows_transforms() {
    let harness = Harness::from_html(
        "<html><body style=\"margin:0\"><div id=box style=\"position:fixed;left:400px;top:300px;width:200px;height:100px;\
         transform:translate(-50%,-50%)\"><div id=child style=\"height:20px\"></div></div></body></html>",
    );
    let doc = harness.base();
    let r = doc.get_client_bounding_rect(harness.query("#box").unwrap()).unwrap();
    assert_eq!((r.x, r.y, r.width, r.height), (300.0, 250.0, 200.0, 100.0));
    let c = doc.get_client_bounding_rect(harness.query("#child").unwrap()).unwrap();
    assert_eq!((c.x, c.y, c.width, c.height), (300.0, 250.0, 200.0, 20.0));
}

/// A scaled box reports the bounding box of its scaled border box, about its centre.
#[test]
fn bounding_rect_follows_scale() {
    let harness = Harness::from_html(
        "<html><body style=\"margin:0\"><div id=box style=\"margin-left:100px;width:100px;height:100px;transform:scale(2)\"></div></body></html>",
    );
    let r = harness.base().get_client_bounding_rect(harness.query("#box").unwrap()).unwrap();
    assert_eq!((r.x, r.y, r.width, r.height), (50.0, -50.0, 200.0, 200.0));
}
