use blitz_test_harness::{Harness, HarnessOptions};
use blitz_traits::node_id::NodeId;

/// A 400×300 harness over `html`.
fn harness(html: &str) -> Harness {
    Harness::from_html_with(html, HarnessOptions { width: 400, height: 300, ..Default::default() })
}

/// Whether `id` is `root` or one of its descendants.
fn within(h: &Harness, mut id: NodeId, root: NodeId) -> bool {
    let doc = h.base();
    loop {
        if id == root { return true }
        match doc.get_node(id).and_then(|n| n.parent) { Some(p) => id = p, None => return false }
    }
}

#[test]
fn fixed_menu_above_fixed_scrim_is_hit() {
    let h = harness(r#"<html><body style="margin:0"><div id="app">
        <aside style="position:fixed;left:0;top:0;width:44px;height:300px"></aside>
        <div id="scrim" style="position:fixed;inset:0;z-index:119"></div>
        <div id="menu" style="position:fixed;z-index:120;left:30px;top:40px;padding:6px">
            <div><button id="b1" style="display:flex;align-items:center;width:100%;padding:7px 10px">One</button><code style="display:block">x</code></div>
            <div><button id="b2" style="display:flex;align-items:center;width:100%;padding:7px 10px">Two</button><code style="display:block">y</code></div>
        </div></div></body></html>"#);
    let menu = h.node("#menu");
    let hit = h.hit_node(60.0, 60.0);
    assert!(within(&h, hit, menu), "hit {hit} not inside menu {menu}");
}

#[test]
fn absolute_menu_above_fixed_scrim_in_header_is_hit() {
    let h = harness(r#"<html><body style="margin:0">
        <header style="position:fixed;top:0;left:0;right:0;height:40px;z-index:30;display:flex;justify-content:flex-end">
            <div id="wrap" style="position:relative">
                <button style="height:30px">chip</button>
                <div id="scrim" style="position:fixed;inset:0;z-index:79"></div>
                <div id="menu" style="position:absolute;right:0;top:34px;z-index:120;padding:6px;width:200px">
                    <div><button id="b1" style="display:flex;width:100%;padding:7px 10px">One</button></div>
                </div>
            </div>
        </header></body></html>"#);
    let menu = h.node("#menu");
    let hit = h.hit_node(300.0, 50.0);
    assert!(within(&h, hit, menu), "hit {hit} not inside menu {menu}");
}


#[test]
fn fixed_scrim_in_offset_header_covers_the_viewport_below_the_menu() {
    let h = harness(r#"<html><body style="margin:0">
        <header style="position:fixed;top:20px;left:10px;right:0;height:40px;z-index:30;display:flex;justify-content:flex-end">
            <div style="position:relative">
                <button style="height:30px">chip</button>
                <div id="scrim" style="position:fixed;inset:0;z-index:79"></div>
                <div id="menu" style="position:absolute;right:0;top:34px;z-index:120;padding:6px;width:200px">
                    <div><button style="display:flex;width:100%;padding:7px 10px">One</button></div>
                </div>
            </div>
        </header></body></html>"#);
    let (menu, scrim) = (h.node("#menu"), h.node("#scrim"));
    assert!(within(&h, h.hit_node(300.0, 70.0), menu));
    assert_eq!(h.hit_node(20.0, 250.0), scrim);
    assert_eq!(h.hit_node(5.0, 5.0), scrim);
}
