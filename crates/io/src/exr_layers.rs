//! Layered OpenEXR export: one image per document layer, written as the parts of one multi-part file.
//!
//! Written from the OpenEXR 2.x specification, "Technical Introduction to OpenEXR" (openexr.com): its sections
//! "Multi-Part and Deep Data", "Data Window and Display Window", "Channels" and "Premultiplied vs.
//! Un-Premultiplied Color Channels".
//!
//! - **Multi-part files.** Each part has its own header, and its `name` attribute is required and must
//!   be unique within the file. Every part here covers the whole canvas: its data window and the
//!   file's display window are both `(0, 0)–(width − 1, height − 1)`. A layer smaller than the canvas is
//!   placed at its offset over transparent pixels, so any reader puts it back where it was.
//! - **Channels.** Each part holds `R`, `G`, `B` and `A`, as 32-bit or 16-bit floats.
//! - **Premultiplied colour.** With an `A` channel, colour is premultiplied by alpha ("Premultiplied vs.
//!   Un-Premultiplied Color Channels"). The layers arrive with straight alpha, as PhotoCraft composites them, and
//!   are premultiplied here unless the caller asks for straight values.
//! - **Linear light.** OpenEXR holds scene-linear values. The layers are converted from the
//!   document's colours to linear sRGB, as the single-image OpenEXR export does.
//!
//! Blend modes, clipping and layer order beyond the part order have no place in the format: the caller reports
//! what it could not carry. Parts are written top layer first.

use exr::prelude::{
    AnyChannel, AnyChannels, Blocks, Compression, Encoding, FlatSamples, ImageAttributes, IntegerBounds, Layer, LayerAttributes, LineOrder, SmallVec, Vec2,
    WritableImage, f16,
};
use photocraft_codecs::{ChannelLayout, ExrCompression, Format, Image as CodecImage};

use crate::IoError;

/// One layer to write: its part name and its pixels over the whole canvas, straight-alpha RGBA in the
/// document's colours, `width × height × 4` samples, row by row.
pub struct ExrLayer {
    pub name: String,
    pub pixels: Vec<f32>,
}

/// What [`encode_layered_exr`] writes.
pub struct LayeredExr<'a> {
    pub width: u32,
    pub height: u32,
    /// The document's colour profile; `None` means the RGB working space (sRGB).
    pub icc: Option<&'a [u8]>,
    /// Parts in file order (top layer first).
    pub layers: Vec<ExrLayer>,
    /// 16-bit half floats instead of 32-bit floats.
    pub half: bool,
    /// Colour stays straight (unassociated) instead of premultiplied by alpha.
    pub straight: bool,
    pub compression: ExrCompression,
}

/// The names the parts are written under: each layer's own name (or `layer` when it is empty), with ` 2`, ` 3`, …
/// added to a repeat, since the format needs every part name to differ.
pub fn part_names<'a>(names: impl IntoIterator<Item = &'a str>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for name in names {
        let base = if name.trim().is_empty() { "layer" } else { name };
        let mut candidate = base.to_string();
        let mut n = 2;
        while out.iter().any(|taken| taken == &candidate) {
            candidate = format!("{base} {n}");
            n += 1;
        }
        out.push(candidate);
    }
    out
}

/// Writes `spec` as a multi-part OpenEXR file and returns its bytes with any warnings (colour conversions).
pub fn encode_layered_exr(spec: LayeredExr<'_>) -> Result<(Vec<u8>, Vec<String>), IoError> {
    let (w, h) = (spec.width as usize, spec.height as usize);
    if spec.layers.is_empty() {
        return Err(IoError::Unsupported("Layers to OpenEXR: no layers to write".into()));
    }
    if w == 0 || h == 0 {
        return Err(IoError::Unsupported("Layers to OpenEXR: the canvas is empty".into()));
    }
    let samples = w.checked_mul(h).and_then(|n| n.checked_mul(4)).ok_or_else(|| IoError::OutOfMemory("Layers to OpenEXR: the canvas is too large".into()))?;
    let compression = match spec.compression {
        ExrCompression::None => Compression::Uncompressed,
        ExrCompression::Rle => Compression::RLE,
        ExrCompression::Zip1 => Compression::ZIP1,
        ExrCompression::Zip16 => Compression::ZIP16,
        ExrCompression::Piz => Compression::PIZ,
    };
    let encoding = Encoding { compression, blocks: Blocks::ScanLines, line_order: LineOrder::Increasing };
    let names = part_names(spec.layers.iter().map(|l| l.name.as_str()));
    let mut warnings = Vec::new();
    let mut parts = Vec::with_capacity(spec.layers.len());
    for (layer, name) in spec.layers.into_iter().zip(names) {
        if layer.pixels.len() != samples {
            return Err(IoError::Unsupported(format!("Layers to OpenEXR: layer {name} has {} samples, the canvas needs {samples}", layer.pixels.len())));
        }
        let mut image = CodecImage::from_f32(spec.width, spec.height, ChannelLayout::Rgba, &layer.pixels)?;
        drop(layer.pixels);
        image.icc = spec.icc.map(<[u8]>::to_vec);
        let linear = crate::flat::prepare_flat(image, Format::OpenExr, &mut warnings)?;
        let mut px = linear.to_f32_samples().ok_or_else(|| IoError::Unsupported("Layers to OpenEXR: the linear conversion gave no float samples".into()))?;
        if !spec.straight {
            for p in px.as_chunks_mut::<4>().0 {
                let a = p[3];
                for v in &mut p[..3] {
                    *v *= a;
                }
            }
        }
        let channel = |c: usize| -> FlatSamples {
            let values = px.iter().skip(c).step_by(4).copied();
            if spec.half { FlatSamples::F16(values.map(f16::from_f32).collect()) } else { FlatSamples::F32(values.collect()) }
        };
        let list: SmallVec<[AnyChannel<FlatSamples>; 4]> = ["R", "G", "B", "A"].iter().enumerate().map(|(c, n)| AnyChannel::new(*n, channel(c))).collect();
        let mut attributes = LayerAttributes::named(name.as_str());
        attributes.layer_position = Vec2(0, 0);
        parts.push(Layer::new((w, h), attributes, encoding, AnyChannels::sort(list)));
    }
    let mut image = exr::image::Image::from_layers(ImageAttributes::new(IntegerBounds::from_dimensions((w, h))), parts);
    // Linear sRGB primaries and white point (ITU-R BT.709), stated so a reader need not assume them.
    image.attributes.chromaticities =
        Some(exr::meta::attribute::Chromaticities { red: Vec2(0.64, 0.33), green: Vec2(0.30, 0.60), blue: Vec2(0.15, 0.06), white: Vec2(0.3127, 0.3290) });
    let mut cursor = std::io::Cursor::new(Vec::new());
    let writer = image.write();
    #[cfg(target_arch = "wasm32")]
    let writer = writer.non_parallel();
    writer.to_buffered(&mut cursor).map_err(|e| IoError::Unsupported(format!("Layers to OpenEXR: writing the file failed: {e}")))?;
    warnings.dedup();
    Ok((cursor.into_inner(), warnings))
}

#[cfg(test)]
#[path = "exr_layers_tests.rs"]
mod tests;
