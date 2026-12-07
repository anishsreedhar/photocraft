//! View › View Transform: shows a scene-linear document through a filmic display rendering, the
//! ACES 2.0 Output Transform ([`photocraft_color::aces2`]), instead of clipping it at white.
//!
//! The document's values are unchanged; only the canvas shows them rendered. The rendering takes
//! the document's linear composite, converts it to ACES2065-1 with the working space's matrix,
//! tone-maps and gamut-maps it for a 100 cd/m² display, and then shows those display colours on
//! the monitor through its profile. 32-bit Preview Options' exposure applies first, in scene light,
//! so it moves the image along the curve; its gamma doesn't apply while a transform is on.
//!
//! It applies to 32-bit documents and to documents whose composite is linear RGB; elsewhere the
//! values are display-referred already. As for the 32-bit preview, the canvas value's sRGB
//! decoding is the light in the working space's primaries (exact for linear and sRGB-curve
//! working spaces).
//!
//! The GPU canvas samples a 3D LUT over a log2 shaper of the linear value ([`shaper_encode`]), so
//! values far above 1.0, which its float texture keeps, roll off instead of clipping. The CPU
//! canvas's values stop at 1.0, so its LUT covers the canvas's own 0–1 range.

use std::sync::OnceLock;

use craft_cms::{Builtin, Intent, Lut3d, Transform};
use photocraft_color::aces2::{self, OutputTransform};
use photocraft_color::convert::{linear_to_srgb, srgb_to_linear};
use photocraft_doc::Document;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::color_cmds::{ColorExt, ColorState};
use crate::commands::CommandSpec;
use crate::{EngineError, Result, Session};

/// The display renderings View › View Transform offers.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ViewTransform {
    /// The canvas shows the document's values, clipped at white.
    #[default]
    None,
    /// SDR video on an sRGB display (Rec.709 primaries, D65, piecewise sRGB curve).
    Srgb,
    /// SDR video on a Rec.709 display with a BT.1886 (gamma 2.4) curve.
    Rec709,
    /// SDR on a P3-D65 display with the sRGB curve (Display P3).
    DisplayP3,
}

impl ViewTransform {
    pub const ALL: [ViewTransform; 4] = [ViewTransform::None, ViewTransform::Srgb, ViewTransform::Rec709, ViewTransform::DisplayP3];

    pub fn id(self) -> &'static str {
        match self {
            ViewTransform::None => "none",
            ViewTransform::Srgb => "srgb",
            ViewTransform::Rec709 => "rec709",
            ViewTransform::DisplayP3 => "displayP3",
        }
    }

    pub fn from_id(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|v| v.id() == s)
    }

    /// The menu command that picks this transform.
    pub fn command(self) -> &'static str {
        match self {
            ViewTransform::None => "view.viewTransform.none",
            ViewTransform::Srgb => "view.viewTransform.srgb",
            ViewTransform::Rec709 => "view.viewTransform.rec709",
            ViewTransform::DisplayP3 => "view.viewTransform.displayP3",
        }
    }

    /// The rendering, built once per process (its gamut tables take a moment).
    fn output(self) -> Option<&'static OutputTransform> {
        static SRGB: OnceLock<OutputTransform> = OnceLock::new();
        static REC709: OnceLock<OutputTransform> = OnceLock::new();
        static P3: OnceLock<OutputTransform> = OnceLock::new();
        Some(match self {
            ViewTransform::None => return None,
            ViewTransform::Srgb => SRGB.get_or_init(OutputTransform::srgb_100),
            ViewTransform::Rec709 => REC709.get_or_init(OutputTransform::rec709_100),
            ViewTransform::DisplayP3 => P3.get_or_init(OutputTransform::display_p3_100),
        })
    }

    /// The display's encoding as decoded light, and the built-in profile with its primaries and
    /// the sRGB curve that carries that light to the monitor.
    fn display(self) -> (aces2::Eotf, Builtin) {
        match self {
            ViewTransform::Rec709 => (aces2::Eotf::Bt1886, Builtin::Srgb),
            ViewTransform::DisplayP3 => (aces2::Eotf::Srgb, Builtin::DisplayP3),
            ViewTransform::None | ViewTransform::Srgb => (aces2::Eotf::Srgb, Builtin::Srgb),
        }
    }
}

/// Lowest and highest linear values the GPU shaper spans, as powers of two.
pub const SHAPER_MIN_EXP: f32 = -14.0;
pub const SHAPER_MAX_EXP: f32 = 10.0;

/// The GPU LUT's coordinate for a linear value (0 for black).
pub fn shaper_encode(lin: f32) -> f32 {
    ((lin.max(SHAPER_MIN_EXP.exp2()).log2() - SHAPER_MIN_EXP) / (SHAPER_MAX_EXP - SHAPER_MIN_EXP)).clamp(0.0, 1.0)
}

/// The linear value at GPU LUT coordinate `s` (the lowest lattice plane is black).
pub fn shaper_decode(s: f32) -> f32 {
    if s <= 0.0 { 0.0 } else { (SHAPER_MIN_EXP + s * (SHAPER_MAX_EXP - SHAPER_MIN_EXP)).exp2() }
}

/// Whether `doc` holds scene values a view transform can render: a 32-bit document, or one whose
/// composite is linear RGB.
pub fn linear_canvas(c: &ColorState, doc: &Document) -> bool {
    doc.mode == photocraft_color::ColorMode::Rgb && (doc.depth == photocraft_color::SampleType::F32 || c.canvas_display(doc).is_ok_and(|d| d.encode_srgb))
}

/// The view transform showing `doc` (None when off or when the document isn't linear).
pub fn active(c: &ColorState, doc: &Document) -> ViewTransform {
    let v = c.view.get(&doc.id).copied().unwrap_or_default();
    if v != ViewTransform::None && linear_canvas(c, doc) { v } else { ViewTransform::None }
}

/// `doc`'s linear composite to ACES2065-1, as a function of linear RGB.
fn to_aces(c: &ColorState, doc: &Document, display: Option<u32>) -> Result<impl Fn([f32; 3]) -> [f32; 3] + use<>> {
    let src = c.canvas_display_for(doc, display)?.source.clone();
    let t = Transform::new(&src, Builtin::AcesCg.profile(), Intent::RelativeColorimetric, false)
        .map_err(|e| EngineError::Other(format!("colour management: {e}")))?;
    let rows = t.gpu_matrix_shaper().ok_or_else(|| EngineError::Other("the view transform needs a matrix/shaper RGB working space".into()))?.matrix_rows();
    let to_ap0 = aces2::ap1_to_ap0_matrix();
    Ok(move |rgb: [f32; 3]| {
        let ap1 = rows.map(|r| r[0] * rgb[0] + r[1] * rgb[1] + r[2] * rgb[2] + r[3]);
        aces2::apply_matrix(ap1, &to_ap0)
    })
}

/// The 3D LUT showing `doc` through its view transform on `display`, `size`³ (None when no
/// transform is active). With `shaper` the lattice spans [`shaper_decode`] of each channel (the
/// GPU canvas); without, it spans sRGB-encoded canvas values 0–1 with the 32-bit preview's
/// exposure applied (the CPU canvas).
pub fn view_lut(c: &ColorState, doc: &Document, size: usize, display: Option<u32>, shaper: bool) -> Result<Option<Lut3d>> {
    let v = active(c, doc);
    let Some(out) = v.output() else { return Ok(None) };
    let to_aces = to_aces(c, doc, display)?;
    let (eotf, carrier) = v.display();
    let mon = c.monitor_for(display);
    let err = |e: craft_cms::CmsError| EngineError::Other(format!("colour management: {e}"));
    let to_mon = (carrier.profile().content_hash() != mon.content_hash())
        .then(|| Transform::new(carrier.profile(), &mon, Intent::RelativeColorimetric, true))
        .transpose()
        .map_err(err)?;
    let gain = if shaper { 1.0 } else { c.hdr_exposure(doc).exp2() };
    let lut = Lut3d::from_fn(size.max(2), |p| {
        let lin = if shaper { p.map(shaper_decode) } else { p.map(|x| srgb_to_linear(x) * gain) };
        let cv = out.forward(to_aces(lin));
        // Display light, re-encoded with the sRGB curve of the profile that carries it.
        let shown = cv.map(|x| linear_to_srgb(eotf.decode(x).clamp(0.0, 1.0)));
        match &to_mon {
            Some(t) => {
                let mut o = [0.0f32; 16];
                // RGB to RGB: never refused; were it, the colour shows black.
                let _ = t.eval(&shown, &mut o);
                [o[0], o[1], o[2]]
            }
            None => shown,
        }
    });
    lut.map(Some).map_err(err)
}

/// Set `doc`'s view transform.
pub fn set(s: &mut Session, v: ViewTransform) -> Result<Value> {
    let st = s.active().ok_or(EngineError::NoDocument)?;
    let doc = st.doc.clone();
    if v != ViewTransform::None && !linear_canvas(s.color(), &doc) {
        return Err(EngineError::Other("View transforms apply to 32-bit RGB documents and linear RGB documents".into()));
    }
    s.color_mut().view.insert(doc.id, v);
    Ok(json!({"viewTransform": v.id(), "active": active(s.color(), &doc) != ViewTransform::None}))
}

fn run(s: &mut Session, p: &Value) -> Result<Value> {
    const CMD: &str = "view.viewTransform";
    let id = p.get("transform").and_then(Value::as_str).unwrap_or("none");
    let v =
        ViewTransform::from_id(id).ok_or_else(|| EngineError::BadParams { cmd: CMD.into(), msg: format!("transform `{id}` (none|srgb|rec709|displayP3)") })?;
    set(s, v)
}

fn has_doc(s: &Session) -> std::result::Result<(), String> {
    s.active().map(|_| ()).ok_or_else(|| "no document open".into())
}

fn is_linear(s: &Session) -> std::result::Result<(), String> {
    let d = s.active().ok_or("no document open")?;
    if linear_canvas(s.color(), &d.doc) { Ok(()) } else { Err("View transforms apply to 32-bit RGB documents and linear RGB documents".into()) }
}

macro_rules! pick_spec {
    ($v:expr, $label:literal, $enabled:expr) => {
        CommandSpec {
            id: $v.command(),
            label: $label,
            menu: &["View", "View Transform"],
            shortcut: None,
            params: "{}",
            enabled: $enabled,
            run: |s, _| set(s, $v),
            journal: false,
        }
    };
}

/// The View › View Transform commands.
pub fn specs() -> Vec<CommandSpec> {
    vec![
        CommandSpec {
            id: "view.viewTransform",
            label: "View Transform",
            menu: &[],
            shortcut: None,
            params: r#"{"transform":"none|srgb|rec709|displayP3"="none"} (filmic display rendering of a linear document; the canvas only)"#,
            enabled: has_doc,
            run,
            journal: false,
        },
        pick_spec!(ViewTransform::None, "None", has_doc),
        pick_spec!(ViewTransform::Srgb, "SDR Video (sRGB Display)", is_linear),
        pick_spec!(ViewTransform::Rec709, "SDR Video (Rec.709 Display)", is_linear),
        pick_spec!(ViewTransform::DisplayP3, "SDR Video (P3-D65 Display)", is_linear),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session(depth: u32) -> Session {
        let mut s = crate::session();
        s.execute("file.new", json!({"width": 8, "height": 8, "mode": "rgb", "depth": depth})).unwrap();
        s
    }

    #[test]
    fn only_linear_documents_take_a_view_transform() {
        let mut s = session(8);
        assert!(s.execute("view.viewTransform.srgb", json!({})).is_err(), "an 8-bit sRGB document is display-referred");
        let mut s = session(32);
        let r = s.execute("view.viewTransform", json!({"transform": "srgb"})).unwrap();
        assert_eq!(r["active"], true);
        assert!(s.execute("view.viewTransform", json!({"transform": "nope"})).is_err());
        s.execute("view.viewTransform.none", json!({})).unwrap();
        let d = s.active().unwrap().doc.clone();
        assert_eq!(active(s.color(), &d), ViewTransform::None);
    }

    /// The GPU LUT rolls highlights off where the plain display clips them: a value four stops
    /// over white still shows below white, and brighter values show brighter.
    #[test]
    fn the_gpu_lut_rolls_highlights_off() {
        let mut s = session(32);
        s.execute("view.viewTransform.srgb", json!({})).unwrap();
        let d = s.active().unwrap().doc.clone();
        let lut = view_lut(s.color(), &d, 17, None, true).unwrap().unwrap();
        let at = |lin: f32| lut.sample([shaper_encode(lin); 3]);
        let (grey, white, over) = (at(0.18), at(1.0), at(16.0));
        assert!(grey[0] < white[0] && white[0] < over[0], "{grey:?} {white:?} {over:?}");
        assert!(over[0] < 0.999, "16× white still shows below the display's white: {over:?}");
        assert!(at(0.0)[0] < 0.01, "black stays black");
    }
}
