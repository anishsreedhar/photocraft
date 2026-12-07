//! Where the time goes on large documents in the Channels panel and in a per-channel Curves edit.
//!
//! ```sh
//! cargo run --release -p photocraft-ui-egui --example channels_curves_bench -- [--open plate.exr] [--new 8000x6000] [--depth 8|16|32] [--reps 5]
//! ```
//!
//! The document is the opened file, or a new one of `--new` size and `--depth` with noise on it, with a Curves
//! adjustment layer on top. Each row is one piece of work the app does when the Channels panel is shown or a Curves
//! point on the Red channel moves; times are the median of `--reps` runs, in ms.
use std::time::Instant;

use photocraft_doc::{Document, LayerId};
use photocraft_engine::Session;
use photocraft_engine::color_cmds::ColorExt;
use serde_json::{Value, json};

fn arg(args: &[String], name: &str) -> Option<String> {
    args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).cloned()
}

fn median(mut v: Vec<f64>) -> f64 {
    v.sort_by(f64::total_cmp);
    v[v.len() / 2]
}

fn time(name: &str, reps: usize, mut f: impl FnMut(usize)) {
    let mut v = Vec::with_capacity(reps);
    for i in 0..reps {
        let t = Instant::now();
        f(i);
        v.push(t.elapsed().as_secs_f64() * 1000.0);
    }
    println!(
        "{name:<60} {:>9.1} ms  (min {:.1}, max {:.1})",
        median(v.clone()),
        v.iter().copied().fold(f64::MAX, f64::min),
        v.iter().copied().fold(0.0, f64::max)
    );
}

/// The Channels panel's reduced composite: what every composite and colour row samples (`app::thumbs::Reduced`).
fn channel_thumb_source(doc: &Document) -> usize {
    let proxy = photocraft_compose::thumbnail_proxy(doc, 56);
    let src = proxy.as_ref().unwrap_or(doc);
    let (tw, th) = photocraft_compose::thumbnail_size(doc, 56);
    photocraft_compose::render_reduced(src, tw, th).to_rgba8().pixels.len()
}

fn red_curve(v: usize) -> Value {
    json!([[0, 0], [128, 128 + 4 * (v % 20) as i64], [255, 255]])
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().collect();
    let reps = arg(&args, "--reps").and_then(|r| r.parse().ok()).unwrap_or(5usize);
    let mut s = Session::new();
    let t = Instant::now();
    match arg(&args, "--open") {
        Some(path) => {
            // File › Open's import path.
            let bytes = std::fs::read(&path)?;
            let name = std::path::Path::new(&path).file_name().map_or_else(|| path.clone(), |n| n.to_string_lossy().into_owned());
            let (opened, _) = photocraft_io::import_for_open_with(&name, &bytes, &photocraft_io::ImportOptions::default(), &Default::default())?;
            s.open_document(opened.document, Some(path));
        }
        None => {
            let size = arg(&args, "--new").unwrap_or_else(|| "8000x6000".into());
            let (w, h) = size.split_once('x').ok_or("--new WxH")?;
            let depth: u32 = arg(&args, "--depth").and_then(|d| d.parse().ok()).unwrap_or(8);
            s.execute("file.new", json!({"width": w.parse::<u32>()?, "height": h.parse::<u32>()?, "depth": depth, "background": "#806040"}))?;
            s.execute("filter.noise.addNoise", json!({"amount": 30, "seed": 1}))?;
        }
    }
    println!("open / build: {:.0} ms", t.elapsed().as_secs_f64() * 1000.0);
    s.execute("layer.newAdjustmentLayer.curves", json!({}))?;
    let st = s.active().ok_or("no document")?;
    let adj: LayerId = st.active_layer.ok_or("no adjustment layer")?;
    let doc = st.doc.clone();
    println!(
        "document: {}x{} {:?} {:?}, {} layers, k (proxy factor) = {}",
        doc.size.width,
        doc.size.height,
        doc.mode,
        doc.depth,
        doc.layers.len(),
        photocraft_ui_egui::proxy::factor(&doc)
    );

    time("Channels: reduced composite for the thumbnails", reps, |_| {
        std::hint::black_box(channel_thumb_source(&doc));
    });
    time("Curves layer: layer.setAdjustment red point (commit)", reps, |i| {
        s.execute("layer.setAdjustment", json!({"layer": adj.0, "red": red_curve(i + 1)})).expect("setAdjustment");
    });
    let doc = s.active().ok_or("no document")?.doc.clone();
    time("Channels: reduced composite after the edit", reps, |_| {
        std::hint::black_box(channel_thumb_source(&doc));
    });
    let k = photocraft_ui_egui::proxy::factor(&doc);
    time(&format!("live preview: proxy_document (k = {k})"), reps, |_| {
        std::hint::black_box(photocraft_ui_egui::proxy::proxy_document(&doc, k));
    });
    let proxy = photocraft_ui_egui::proxy::proxy_document(&doc, k);
    time("live preview: flatten of the proxy", reps, |_| {
        std::hint::black_box(photocraft_compose::flatten(&proxy));
    });
    time("full-size CPU flatten", reps.min(3), |_| {
        std::hint::black_box(photocraft_compose::flatten(&doc));
    });
    // The Red channel targeted in the Channels panel: the canvas shows it through the channel overlay, whose pictures
    // are read on the UI thread: the base texture (the whole document at the view's factor) and detail tiles.
    s.execute("channel.target", json!({"channel": {"color": "red"}}))?;
    let st = s.active().ok_or("no document")?;
    let (view, doc) = (st.channel_view.clone(), st.doc.clone());
    let look = photocraft_ui_egui::channel_view::Look::default();
    let render = |r: photocraft_geom::Rect, f: u32| photocraft_ui_egui::channel_view::render(&doc, &view, r, f, look, None).map_or(0, |v| v.len());
    for f in [4u32, 2] {
        time(&format!("Red channel view: whole document at 1/{f}"), reps, |_| {
            std::hint::black_box(render(doc.bounds(), f));
        });
    }
    let tile = photocraft_geom::Rect::new(1024, 512, 1024 + 2048, 512 + 1024);
    for f in [4u32, 2, 1] {
        time(&format!("Red channel view: 2048x1024 detail region at 1/{f}"), reps, |_| {
            std::hint::black_box(render(tile, f));
        });
    }
    time("Curves editor histogram (below the layer)", reps, |_| {
        std::hint::black_box(photocraft_ui_egui::tone::compute_histograms(
            &doc,
            photocraft_ui_egui::tone::HistSource::BelowLayer(adj),
            photocraft_doc::adjust::ToneSpace::Rgb,
            photocraft_ui_egui::tone::HistScope::WholeInput,
        ));
    });
    Ok(())
}
