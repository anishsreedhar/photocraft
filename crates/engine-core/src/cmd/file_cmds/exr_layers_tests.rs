use photocraft_color::{BlendMode, PixelFormat, SampleType};
use photocraft_doc::Layer;
use photocraft_geom::Rect;
use photocraft_io::exr_parts::{EntryKind, Selection, entries, import};
use serde_json::{Value, json};

use super::LAYERS_TO_EXR;
use crate::Session;

const W: i32 = 16;
const H: i32 = 12;

/// A 32-bit RGB document: the Background, then (bottom to top) a small 4.0 highlight square away from the corner,
/// a Multiply layer, a group holding one layer, a hidden layer, and a Levels adjustment layer.
fn document() -> Session {
    let mut s = crate::session();
    s.execute("file.new", json!({"width": W, "height": H, "depth": 32})).unwrap();
    let fmt = PixelFormat::new(photocraft_color::ColorMode::Rgb, SampleType::F32, true);
    let filled = |name: &str, rect: Rect, rgba: [f32; 4]| {
        let mut l = Layer::raster(name, fmt);
        l.surface_mut().unwrap().fill_rect(rect, &rgba);
        l
    };
    s.edit("layers", |doc, _| {
        let mut layers = doc.layers.to_vec();
        layers.push(filled("spot", Rect::new(8, 6, 12, 10), [4.0, 4.0, 4.0, 1.0]));
        let mut multiply = filled("shade", Rect::new(0, 0, W, H), [0.5, 0.5, 0.5, 1.0]);
        multiply.blend = BlendMode::Multiply;
        layers.push(multiply);
        layers.push(Layer::group("fx", vec![filled("glow", Rect::new(0, 0, 4, 4), [0.0, 1.0, 0.0, 1.0])]));
        let mut hidden = filled("hidden", Rect::new(0, 0, W, H), [1.0, 0.0, 0.0, 1.0]);
        hidden.visible = false;
        layers.push(hidden);
        doc.layers = layers.into();
        Ok(())
    })
    .unwrap();
    s.execute("layer.newAdjustmentLayer.levels", json!({})).unwrap();
    s
}

fn export(s: &Session, params: Value) -> (crate::cmd::file_cmds::ExrExport, photocraft_doc::Document) {
    let export = super::layers_to_exr_bytes(s, &params).unwrap();
    let parts: Vec<String> = entries(&export.bytes).unwrap().into_iter().filter(|e| e.kind == EntryKind::Part).map(|e| e.name).collect();
    let doc = import("reopened", &export.bytes, &Selection { parts, groups: vec![], view: "both".into(), precomp: false }).unwrap().document;
    (export, doc)
}

fn part<'a>(doc: &'a photocraft_doc::Document, name: &str) -> &'a Layer {
    doc.layers.iter().find(|l| l.name == name).unwrap_or_else(|| panic!("no part {name}: {:?}", doc.layers.iter().map(|l| &l.name).collect::<Vec<_>>()))
}

#[test]
fn every_shown_layer_is_a_part_where_it_was_with_its_highlight() {
    let s = document();
    let (export, doc) = export(&s, json!({}));
    let names: Vec<&str> = doc.layers.iter().map(|l| l.name.as_str()).collect();
    assert_eq!(names.first(), Some(&"Merged"), "the whole document comes first: {names:?}");
    for want in ["fx/glow", "shade", "spot", "Background"] {
        assert!(names.contains(&want), "{want} is a part: {names:?}");
    }
    assert!(names.iter().position(|n| *n == "fx/glow") < names.iter().position(|n| *n == "spot"), "top layer first: {names:?}");
    assert_eq!((doc.size.width, doc.size.height), (W as u32, H as u32), "every part covers the canvas");

    let spot = part(&doc, "spot").surface().unwrap();
    let inside = spot.pixel(9, 7);
    assert!(inside[3] > 0.99 && inside[0] > 1.0, "the highlight is still above 1.0 where the layer had it: {inside:?}");
    assert!(spot.pixel(1, 1)[3] < 1e-6, "outside the small layer is transparent");

    let skipped: Vec<&str> = export.skipped.iter().map(|k| k.name.as_str()).collect();
    assert!(skipped.contains(&"hidden") && skipped.iter().any(|n| n.contains("Levels")), "hidden and adjustment layers are reported as skipped: {skipped:?}");
    assert!(!names.contains(&"hidden"), "a hidden layer writes no part");
    assert!(
        export.not_carried.iter().any(|n| n.name == "shade" && n.what.contains("blend mode")),
        "the Multiply blend is reported as not carried: {:?}",
        export.not_carried
    );
}

#[test]
fn merged_groups_and_hidden_layers_follow_their_options() {
    let s = document();
    let (_, doc) = export(&s, json!({"groups": "merge", "visibleOnly": false, "merged": false}));
    let names: Vec<&str> = doc.layers.iter().map(|l| l.name.as_str()).collect();
    assert!(names.contains(&"fx") && !names.contains(&"fx/glow"), "a top-level group is one part: {names:?}");
    assert!(names.contains(&"hidden"), "with visibleOnly off a hidden layer is written: {names:?}");
    assert!(!names.contains(&"Merged"), "no merged part when it is turned off: {names:?}");
}

#[test]
fn the_command_writes_the_file_and_refuses_other_modes() {
    let mut s = document();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("plate.exr");
    let r = s.execute(LAYERS_TO_EXR, json!({"path": path.to_string_lossy()})).unwrap();
    assert!(std::fs::metadata(&path).is_ok_and(|m| m.len() > 0), "the file is written: {r}");
    assert!(r["parts"].as_array().is_some_and(|p| p.len() >= 4), "the result lists the parts: {r}");

    s.execute("file.new", json!({"width": 4, "height": 4, "mode": "grayscale"})).unwrap();
    assert!(s.execute(LAYERS_TO_EXR, json!({"path": dir.path().join("gray.exr").to_string_lossy()})).is_err(), "a Grayscale document is refused");
}
