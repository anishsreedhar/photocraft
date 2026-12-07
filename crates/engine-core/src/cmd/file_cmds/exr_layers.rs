//! File › Export › Layers to OpenEXR…: every layer of the document as one part of a multi-part OpenEXR file
//! (`photocraft_io::exr_layers`), for compositing applications that read the layers back as separate inputs.
//!
//! Each layer is rendered on its own over transparency, inside its groups, so its opacity, mask, layer effects
//! and its groups' opacity and masks are in its pixels. What the format has no place for (a blend mode other than
//! Normal, a clipping mask) is listed in the result as not carried; the pixels are still written.

use photocraft_codecs::ExrCompression;
use photocraft_color::BlendMode;
use photocraft_io::exr_layers::{ExrLayer, LayeredExr, encode_layered_exr, part_names};

use super::export::SkippedExportLayer;
use super::paths::write_file;
use super::{ColorMode, Document, EngineError, Layer, LayerContent, Result, Session, Value, json, str_param};

pub const LAYERS_TO_EXR: &str = "file.export.layersToExr";

/// How deep groups are followed before the document is refused.
const MAX_GROUP_DEPTH: usize = 128;

/// A layer property a part cannot carry: the layer is written, without it.
#[derive(Debug, serde::Serialize)]
pub struct NotCarried {
    pub layer: u64,
    pub name: String,
    pub what: String,
}

/// The file and what went into it.
#[derive(Debug, Default)]
pub struct ExrExport {
    pub bytes: Vec<u8>,
    /// Part names, in file order.
    pub parts: Vec<String>,
    pub skipped: Vec<SkippedExportLayer>,
    pub not_carried: Vec<NotCarried>,
    pub warnings: Vec<String>,
}

impl ExrExport {
    /// The command's result, without the bytes.
    pub fn report(&self) -> Value {
        json!({"parts": self.parts, "skipped": self.skipped, "notCarried": self.not_carried, "warnings": self.warnings})
    }
}

/// One part to render: the layer (or group, merged) and the groups it sits in, outermost first.
struct Planned<'a> {
    name: String,
    layer: &'a Layer,
    groups: Vec<&'a Layer>,
}

/// Options read from the params.
struct Options {
    visible_only: bool,
    merge_groups: bool,
}

pub(super) fn layers_to_exr(s: &mut Session, p: &Value) -> Result<Value> {
    let path = str_param(p, "path", LAYERS_TO_EXR)?.to_string();
    let export = layers_to_exr_bytes(s, p)?;
    write_file(&path, &export.bytes)?;
    let mut report = export.report();
    report["path"] = json!(path);
    Ok(report)
}

/// The bytes of the export and its report, for a caller that writes them itself (automation writes beneath its
/// write root).
pub fn layers_to_exr_bytes(s: &Session, p: &Value) -> Result<ExrExport> {
    let bad = |msg: String| EngineError::BadParams { cmd: LAYERS_TO_EXR.into(), msg };
    let flag = |key: &str, default: bool| -> Result<bool> {
        match p.get(key) {
            None | Some(Value::Null) => Ok(default),
            Some(v) => v.as_bool().ok_or_else(|| bad(format!("`{key}` must be true or false"))),
        }
    };
    let merge_groups = match p.get("groups").and_then(Value::as_str).unwrap_or("layers") {
        "layers" => false,
        "merge" => true,
        other => return Err(bad(format!("`groups` is \"layers\" or \"merge\", not \"{other}\""))),
    };
    let compression = match p.get("compression").and_then(Value::as_str).unwrap_or("zip16") {
        "none" => ExrCompression::None,
        "rle" => ExrCompression::Rle,
        "zip1" => ExrCompression::Zip1,
        "zip16" => ExrCompression::Zip16,
        "piz" => ExrCompression::Piz,
        other => return Err(bad(format!("`compression` is none, rle, zip1, zip16 or piz, not \"{other}\""))),
    };
    let options = Options { visible_only: flag("visibleOnly", true)?, merge_groups };
    let (merged, half, straight) = (flag("merged", true)?, flag("halfFloat", false)?, flag("straightAlpha", false)?);

    let d = s.active().ok_or(EngineError::NoDocument)?;
    let doc = &d.doc;
    if doc.mode != ColorMode::Rgb {
        return Err(EngineError::Other("Layers to OpenEXR exports RGB documents; convert with Image › Mode › RGB Color first.".into()));
    }
    let _authorization = crate::jobs::render_authorization_scope(s.authorize);
    let mut export = ExrExport::default();
    let mut planned = Vec::new();
    plan(&doc.layers, &mut Vec::new(), "", &options, &mut planned, &mut export.skipped)?;
    if planned.is_empty() && !merged {
        return Err(EngineError::Other("Layers to OpenEXR: no layers to export (all are hidden or have no pixels of their own).".into()));
    }
    for part in &planned {
        not_carried(part.layer, &mut export.not_carried);
    }

    let mut layers = Vec::with_capacity(planned.len() + usize::from(merged));
    if merged {
        layers.push(ExrLayer { name: "Merged".into(), pixels: render(doc)? });
    }
    for part in &planned {
        let alone = alone_in_groups(doc, part);
        layers.push(ExrLayer { name: part.name.clone(), pixels: render(&alone)? });
    }
    export.parts = part_names(layers.iter().map(|l| l.name.as_str()));
    let spec =
        LayeredExr { width: doc.size.width, height: doc.size.height, icc: doc.icc_profile.as_ref().map(|v| v.as_slice()), layers, half, straight, compression };
    let (bytes, warnings) = encode_layered_exr(spec).map_err(|e| EngineError::Other(e.to_string()))?;
    export.bytes = bytes;
    export.warnings = warnings;
    Ok(export)
}

/// The parts to write from `layers` (one level, stored bottom first), top to bottom. Groups are walked and their
/// layers named `group/layer`, or with `merge_groups` a top-level group is one part.
fn plan<'a>(
    layers: &'a [Layer],
    groups: &mut Vec<&'a Layer>,
    path: &str,
    options: &Options,
    planned: &mut Vec<Planned<'a>>,
    skipped: &mut Vec<SkippedExportLayer>,
) -> Result<()> {
    if groups.len() > MAX_GROUP_DEPTH {
        return Err(EngineError::Other(format!("Layers to OpenEXR: groups nested more than {MAX_GROUP_DEPTH} deep")));
    }
    for l in layers.iter().rev() {
        if !l.visible && options.visible_only {
            skip_all(l, "hidden, and visibleOnly is on", skipped);
            continue;
        }
        let name = format!("{path}{}", l.name);
        if let Some(children) = l.children() {
            if options.merge_groups && groups.is_empty() {
                planned.push(Planned { name, layer: l, groups: Vec::new() });
                continue;
            }
            groups.push(l);
            let r = plan(children, groups, &format!("{name}/"), options, planned, skipped);
            groups.pop();
            r?;
            continue;
        }
        if matches!(l.content, LayerContent::Adjustment(_)) {
            skipped.push(SkippedExportLayer { layer: l.id.0, name: l.name.clone(), reason: "adjustment layer has no pixels of its own" });
            continue;
        }
        planned.push(Planned { name, layer: l, groups: groups.clone() });
    }
    Ok(())
}

/// `l` and, for a group, every layer in it, as skipped for `reason`.
fn skip_all(l: &Layer, reason: &'static str, skipped: &mut Vec<SkippedExportLayer>) {
    let mut stack = vec![l];
    while let Some(l) = stack.pop() {
        match l.children() {
            Some(children) => stack.extend(children.iter()),
            None => skipped.push(SkippedExportLayer { layer: l.id.0, name: l.name.clone(), reason }),
        }
    }
}

/// What of `l` (a layer, or a merged group) the part cannot carry.
fn not_carried(l: &Layer, out: &mut Vec<NotCarried>) {
    let mut note = |what: String| out.push(NotCarried { layer: l.id.0, name: l.name.clone(), what });
    let group = l.children().is_some();
    if !(l.blend == BlendMode::Normal || (group && l.blend == BlendMode::PassThrough)) {
        note(format!("blend mode {}", l.blend.label()));
    }
    if l.clipped {
        note("clipping mask (written unclipped)".into());
    }
}

/// A copy of `doc` holding only the part's layer, shown, inside its groups (each shown, holding only the next one
/// in).
fn alone_in_groups(doc: &Document, part: &Planned<'_>) -> Document {
    let mut one = doc.clone();
    let mut only = part.layer.clone();
    only.visible = true;
    only.clipped = false;
    for group in part.groups.iter().rev() {
        let mut g = (*group).clone();
        g.visible = true;
        g.clipped = false;
        if let Some(children) = g.children_mut() {
            *children = vec![only];
        }
        only = g;
    }
    one.layers = vec![only].into();
    one
}

/// `doc` composited over transparency, straight-alpha RGBA over the whole canvas.
fn render(doc: &Document) -> Result<Vec<f32>> {
    let bounds = doc.bounds();
    let width = bounds.width() as usize;
    let len = width
        .checked_mul(bounds.height() as usize)
        .and_then(|n| n.checked_mul(4))
        .ok_or_else(|| EngineError::Other("Layers to OpenEXR: the canvas is too large".into()))?;
    let mut px = Vec::new();
    px.try_reserve_exact(len).map_err(|_| EngineError::Other("Layers to OpenEXR: not enough memory for a layer of this canvas".into()))?;
    px.resize(len, 0.0f32);
    photocraft_compose::render_bands(doc, bounds, 0, |band| -> std::result::Result<(), ()> {
        let band_width = band.rect.width() as usize;
        for (i, rgba) in band.px.iter().enumerate() {
            let x = (band.rect.x0 - bounds.x0) as usize + i % band_width.max(1);
            let y = (band.rect.y0 - bounds.y0) as usize + i / band_width.max(1);
            let o = (y * width + x) * 4;
            if let Some(dst) = px.get_mut(o..o + 4) {
                dst.copy_from_slice(rgba);
            }
        }
        Ok(())
    })
    .map_err(|()| EngineError::Other("Layers to OpenEXR: rendering a layer failed".into()))?;
    Ok(px)
}

#[cfg(test)]
#[path = "exr_layers_tests.rs"]
mod tests;
