use blitz_dom::DocumentConfig;
use blitz_html::HtmlDocument;
use blitz_net::Provider;
use blitz_traits::shell::{ColorScheme, Viewport};
use std::path::Path;
use std::sync::Arc;

/// Runs `layout_probe <file.html> [width] [selector]`: loads the file with a `width` x 900 viewport (default 1440),
/// resolves style and layout at time 0 and prints one line per element matching `selector` (default `[data-m]`), in
/// document order: `<key>=<height>` where key is the element's `data-m` value, or `<index>:<tag>@<y>` when it has
/// none, and y and height are the unrounded client bounding rect values in CSS pixels. With `PROBE_XYWH` set, every
/// line is `<index>:<tag> <x> <y> <width> <height>` instead. An element without a box prints `<index>:? 0 0 0 0`.
fn main() {
    let args: Vec<String> = std::env::args().collect();
    let path = Path::new(&args[1]).canonicalize().unwrap();
    let width: u32 = args.get(2).and_then(|w| w.parse().ok()).unwrap_or(1440);
    let html = std::fs::read_to_string(&path).unwrap();
    let rt = tokio::runtime::Runtime::new().unwrap();
    let _guard = rt.enter();
    let net = Arc::new(Provider::new(None));
    let mut doc = HtmlDocument::from_html(
        &html,
        DocumentConfig {
            base_url: Some(url::Url::from_file_path(&path).unwrap().to_string()),
            net_provider: Some(Arc::clone(&net) as _),
            viewport: Some(Viewport::new(width, 900, 1.0, ColorScheme::Light)),
            ..Default::default()
        },
    );
    loop {
        doc.resolve(0.0);
        if net.is_empty() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    let selector = args.get(3).map_or("[data-m]", |s| s.as_str());
    let ids = doc.query_selector_all(selector).unwrap();
    for (i, id) in ids.into_iter().enumerate() {
        let key = doc
            .get_node(id)
            .unwrap()
            .attrs()
            .into_iter()
            .flatten()
            .find(|a| &*a.name.local == "data-m")
            .map(|a| a.value.to_string());
        let Some(rect) = doc.get_client_bounding_rect(id) else {
            println!("{i}:? 0 0 0 0");
            continue;
        };
        let tag = doc
            .get_node(id)
            .unwrap()
            .element_data()
            .map_or(String::new(), |e| e.name.local.to_string());
        if std::env::var_os("PROBE_XYWH").is_some() {
            println!("{i}:{tag} {:.2} {:.2} {:.2} {:.2}", rect.x, rect.y, rect.width, rect.height);
            continue;
        }
        match key {
            Some(k) => println!("{k}={}", if std::env::var("PROBE_W").is_ok() { rect.width } else { rect.height }),
            None => println!("{i}:{tag}@{:.2}={:.2}", rect.y, rect.height),
        }
    }
}
