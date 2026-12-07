// SPDX-License-Identifier: Apache-2.0
// Copyright Contributors to the ACES Project.
// Modified by the PhotoCraft contributors: ported from CTL to Rust.

//! The ACES 2.0 Output Transform: scene-linear ACES2065-1 to display code values.
//!
//! This is a port of the Academy's reference implementation, the CTL libraries
//! `Lib.Academy.Utilities`, `Lib.Academy.Tonescale`, `Lib.Academy.OutputTransform` and
//! `Lib.Academy.DisplayEncoding` (transform ids `urn:ampas:aces:transformId:v2.0:*.a2.v1`) in
//! [aces-aswf/aces-core](https://github.com/aces-aswf/aces-core) at commit
//! `069b0bc3e1f6c62820f19fdae2fecec3f4fc0f80`, and the per-display parameters of the
//! `Output.Academy.*` transforms in [aces-aswf/aces-output](https://github.com/aces-aswf/aces-output)
//! at commit `6d8f9071a67b044bac0fbcb3d51ad0543f065e66`, both Apache-2.0. The published
//! documentation (<https://docs.acescentral.com/system-components/output-transforms/>) describes the
//! algorithm but not every constant and table, so the reference code is the specification here.
//! The arithmetic is single precision, as in CTL, and follows the reference step for step so a
//! display shows what other ACES 2.0 implementations show.

use std::f32::consts::PI;

type V3 = [f32; 3];
type M3 = [[f32; 3]; 3];

/// Red, green, blue and white CIE xy chromaticities.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Chromaticities {
    pub red: [f32; 2],
    pub green: [f32; 2],
    pub blue: [f32; 2],
    pub white: [f32; 2],
}

/// Academy Primaries 0 (ACES2065-1, SMPTE ST 2065-1).
pub const AP0: Chromaticities = Chromaticities { red: [0.73470, 0.26530], green: [0.00000, 1.00000], blue: [0.00010, -0.07700], white: [0.32168, 0.33767] };
/// Academy Primaries 1 (ACEScg).
pub const AP1: Chromaticities = Chromaticities { red: [0.713, 0.293], green: [0.165, 0.830], blue: [0.128, 0.044], white: [0.32168, 0.33767] };
/// ITU-R BT.709 primaries, D65 white (also sRGB's).
pub const REC709: Chromaticities = Chromaticities { red: [0.6400, 0.3300], green: [0.3000, 0.6000], blue: [0.1500, 0.0600], white: [0.3127, 0.3290] };
/// DCI-P3 primaries, D65 white (Display P3).
pub const P3_D65: Chromaticities = Chromaticities { red: [0.6800, 0.3200], green: [0.2650, 0.6900], blue: [0.1500, 0.0600], white: [0.3127, 0.3290] };

/// How display light is encoded as code values (the inverse of the display's EOTF).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Eotf {
    /// Display-linear values (1.0 = 100 cd/m²).
    Linear,
    /// SMPTE ST 2084 (PQ).
    Pq,
    /// Pure gamma 2.6.
    Gamma26,
    /// ITU-R BT.1886 with gamma 2.4.
    Bt1886,
    /// Pure gamma 2.2.
    Gamma22,
    /// The piecewise sRGB curve of IEC 61966-2-1:1999.
    Srgb,
}

// ---------------------------------------------------------------- matrix and vector helpers

/// `v` as a row vector times `m` (CTL's `mult_f3_f33`).
fn vm(v: V3, m: &M3) -> V3 {
    [0, 1, 2].map(|j| v[0] * m[0][j] + v[1] * m[1][j] + v[2] * m[2][j])
}

fn mm(a: &M3, b: &M3) -> M3 {
    [0, 1, 2].map(|i| [0, 1, 2].map(|j| a[i][0] * b[0][j] + a[i][1] * b[1][j] + a[i][2] * b[2][j]))
}

fn invert(m: &M3) -> M3 {
    let [[a, b, c], [d, e, f], [g, h, i]] = *m;
    let det = a * (e * i - f * h) - b * (d * i - f * g) + c * (d * h - e * g);
    let r = 1.0 / det;
    [
        [(e * i - f * h) * r, (c * h - b * i) * r, (b * f - c * e) * r],
        [(f * g - d * i) * r, (a * i - c * g) * r, (c * d - a * f) * r],
        [(d * h - e * g) * r, (b * g - a * h) * r, (a * e - b * d) * r],
    ]
}

fn scale_m(s: f32, m: &M3) -> M3 {
    m.map(|row| row.map(|x| x * s))
}

const IDENTITY: M3 = [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]];

fn lerp(a: f32, b: f32, t: f32) -> f32 {
    a + t * (b - a)
}

fn lerp3(a: V3, b: V3, t: f32) -> V3 {
    [lerp(a[0], b[0], t), lerp(a[1], b[1], t), lerp(a[2], b[2], t)]
}

/// CTL's `copysign`: `x`'s magnitude with `y`'s sign, and 0 when `y` is 0.
fn copysign(x: f32, y: f32) -> f32 {
    if y < 0.0 {
        -x.abs()
    } else if y > 0.0 {
        x.abs()
    } else {
        0.0
    }
}

/// CTL's `round`: half away from zero, truncated to an integer.
fn round_ctl(x: f32) -> f32 {
    if x < 0.0 { (x - 0.5).trunc() } else { (x + 0.5).trunc() }
}

/// The RGB → XYZ matrix of `c` (row-vector convention: `XYZ = rgb × M`) for white luminance `y`.
pub fn rgb_to_xyz(c: &Chromaticities, y: f32) -> M3 {
    let x = c.white[0] * y / c.white[1];
    let z = (1.0 - c.white[0] - c.white[1]) * y / c.white[1];
    let d = c.red[0] * (c.blue[1] - c.green[1]) + c.blue[0] * (c.green[1] - c.red[1]) + c.green[0] * (c.red[1] - c.blue[1]);
    let sr = (x * (c.blue[1] - c.green[1]) - c.green[0] * (y * (c.blue[1] - 1.0) + c.blue[1] * (x + z))
        + c.blue[0] * (y * (c.green[1] - 1.0) + c.green[1] * (x + z)))
        / d;
    let sg =
        (x * (c.red[1] - c.blue[1]) + c.red[0] * (y * (c.blue[1] - 1.0) + c.blue[1] * (x + z)) - c.blue[0] * (y * (c.red[1] - 1.0) + c.red[1] * (x + z))) / d;
    let sb = (x * (c.green[1] - c.red[1]) - c.red[0] * (y * (c.green[1] - 1.0) + c.green[1] * (x + z))
        + c.green[0] * (y * (c.red[1] - 1.0) + c.red[1] * (x + z)))
        / d;
    [
        [sr * c.red[0], sr * c.red[1], sr * (1.0 - c.red[0] - c.red[1])],
        [sg * c.green[0], sg * c.green[1], sg * (1.0 - c.green[0] - c.green[1])],
        [sb * c.blue[0], sb * c.blue[1], sb * (1.0 - c.blue[0] - c.blue[1])],
    ]
}

fn xyz_to_rgb(c: &Chromaticities, y: f32) -> M3 {
    invert(&rgb_to_xyz(c, y))
}

/// ACEScg (AP1) to ACES2065-1 (AP0), row-vector convention.
pub fn ap1_to_ap0_matrix() -> M3 {
    mm(&rgb_to_xyz(&AP1, 1.0), &xyz_to_rgb(&AP0, 1.0))
}

/// `v` (row vector) times `m`.
pub fn apply_matrix(v: V3, m: &M3) -> V3 {
    vm(v, m)
}

// ---------------------------------------------------------------- tonescale

#[derive(Clone, Copy, Debug)]
struct TsParams {
    n: f32,
    n_r: f32,
    g: f32,
    t_1: f32,
    c_t: f32,
    s_2: f32,
    u_2: f32,
    m_2: f32,
    forward_limit: f32,
    log_peak: f32,
}

impl TsParams {
    fn new(peak_luminance: f32) -> Self {
        let n = peak_luminance;
        let n_r = 100.0f32;
        let g = 1.15f32;
        let c = 0.18f32;
        let c_d = 10.013f32;
        let w_g = 0.14f32;
        let t_1 = 0.04f32;
        let r_hit_min = 128.0f32;
        let r_hit_max = 896.0f32;
        let r_hit = r_hit_min + (r_hit_max - r_hit_min) * ((n / n_r).ln() / (10000.0f32 / 100.0).ln());
        let m_0 = n / n_r;
        let m_1 = 0.5 * (m_0 + (m_0 * (m_0 + 4.0 * t_1)).sqrt());
        let u = ((r_hit / m_1) / ((r_hit / m_1) + 1.0)).powf(g);
        let m = m_1 / u;
        let w_i = (n / 100.0).ln() / 2f32.ln();
        let c_t = c_d / n_r * (1.0 + w_i * w_g);
        let g_ip = 0.5 * (c_t + (c_t * (c_t + 4.0 * t_1)).sqrt());
        let g_ipp2 = -(m_1 * (g_ip / m).powf(1.0 / g)) / ((g_ip / m).powf(1.0 / g) - 1.0);
        let w_2 = c / g_ipp2;
        let s_2 = w_2 * m_1;
        let u_2 = ((r_hit / m_1) / ((r_hit / m_1) + w_2)).powf(g);
        let m_2 = m_1 / u_2;
        Self { n, n_r, g, t_1, c_t, s_2, u_2, m_2, forward_limit: 8.0 * r_hit, log_peak: (n / n_r).log10() }
    }

    /// Scene-linear to display luminance in cd/m².
    fn forward(&self, x: f32) -> f32 {
        let f = self.m_2 * (x.max(0.0) / (x + self.s_2)).powf(self.g);
        let h = (f * f / (f + self.t_1)).max(0.0);
        h * self.n_r
    }

    fn inverse(&self, y: f32) -> f32 {
        let z = (self.n / (self.u_2 * self.n_r)).min(y).max(0.0);
        let h = (z + (z * (4.0 * self.t_1 + z)).sqrt()) / 2.0;
        self.s_2 / ((self.m_2 / h).powf(1.0 / self.g) - 1.0)
    }
}

/// Display luminance (cd/m²) the ACES 2.0 tonescale gives scene-linear `x` for a display of
/// `peak_luminance` cd/m².
pub fn tonescale(x: f32, peak_luminance: f32) -> f32 {
    TsParams::new(peak_luminance).forward(x)
}

// ---------------------------------------------------------------- constants

const TABLE_SIZE: usize = 360;
const TOTAL_TABLE_SIZE: usize = TABLE_SIZE + 2;
const BASE_INDEX: usize = 1;
const HUE_LIMIT: f32 = 360.0;

const CUSP_CORNER_COUNT: usize = 6;
const TOTAL_CORNER_COUNT: usize = CUSP_CORNER_COUNT + 2;
const MAX_SORTED_CORNERS: usize = 2 * CUSP_CORNER_COUNT;
const REACH_CUSP_TOLERANCE: f32 = 1e-3;
const DISPLAY_CUSP_TOLERANCE: f32 = 1e-7;

const GAMMA_MINIMUM: f32 = 0.0;
const GAMMA_MAXIMUM: f32 = 5.0;
const GAMMA_SEARCH_STEP: f32 = 0.4;
const GAMMA_ACCURACY: f32 = 1e-5;

const REF_LUMINANCE: f32 = 100.0;
const L_A: f32 = 100.0;
const Y_B: f32 = 20.0;
const SURROUND: [f32; 3] = [0.9, 0.59, 0.9];

const J_SCALE: f32 = 100.0;
const CAM_NL_Y_REFERENCE: f32 = 100.0;
const CAM_NL_OFFSET: f32 = 0.2713 * CAM_NL_Y_REFERENCE;
const CAM_NL_SCALE: f32 = 4.0 * CAM_NL_Y_REFERENCE;

const CHROMA_COMPRESS: f32 = 2.4;
const CHROMA_COMPRESS_FACT: f32 = 3.3;
const CHROMA_EXPAND: f32 = 1.3;
const CHROMA_EXPAND_FACT: f32 = 0.69;
const CHROMA_EXPAND_THR: f32 = 0.5;

const SMOOTH_CUSPS: f32 = 0.12;
const SMOOTH_M: f32 = 0.27;
const CUSP_MID_BLEND: f32 = 1.3;

const FOCUS_GAIN_BLEND: f32 = 0.3;
const FOCUS_DISTANCE: f32 = 1.35;
const FOCUS_DISTANCE_SCALING: f32 = 1.75;

const COMPRESSION_THRESHOLD: f32 = 0.75;

fn model_gamma() -> f32 {
    SURROUND[1] * (1.48 + (Y_B / REF_LUMINANCE).sqrt())
}

// ---------------------------------------------------------------- hue tables

fn wrap_to_360(hue: f32) -> f32 {
    let y = hue % 360.0;
    if y < 0.0 { y + 360.0 } else { y }
}

fn hue_position_in_uniform_table(hue: f32, table_size: usize) -> usize {
    (wrap_to_360(hue) / HUE_LIMIT * table_size as f32) as usize
}

fn base_hue_for_position(i_lo: usize, table_size: usize) -> f32 {
    i_lo as f32 * HUE_LIMIT / table_size as f32
}

// ---------------------------------------------------------------- CAM (simplified Hellwig 2022)

fn cone_compress_fwd_abs(rc: f32) -> f32 {
    let f_l_y = rc.powf(0.42);
    f_l_y / (CAM_NL_OFFSET + f_l_y)
}

fn cone_compress_inv_abs(ra: f32) -> f32 {
    let ra_lim = ra.min(0.99);
    let f_l_y = (CAM_NL_OFFSET * ra_lim) / (1.0 - ra_lim);
    f_l_y.powf(1.0 / 0.42)
}

fn cone_compress_fwd(v: f32) -> f32 {
    copysign(cone_compress_fwd_abs(v.abs()), v)
}

fn cone_compress_inv(v: f32) -> f32 {
    copysign(cone_compress_inv_abs(v.abs()), v)
}

fn achromatic_n_to_j(a: f32, cz: f32) -> f32 {
    J_SCALE * a.powf(cz)
}

fn j_to_achromatic_n(j: f32, inv_cz: f32) -> f32 {
    (j * (1.0 / J_SCALE)).powf(inv_cz)
}

#[derive(Clone, Copy, Debug)]
struct JmhParams {
    rgb_to_cam16_c: M3,
    cam16_c_to_rgb: M3,
    cone_response_to_aab: M3,
    aab_to_cone_response: M3,
    f_l_n: f32,
    cz: f32,
    inv_cz: f32,
    a_w_j: f32,
    inv_a_w_j: f32,
}

impl JmhParams {
    fn new(prims: &Chromaticities) -> Self {
        let cam16_pri = Chromaticities { red: [0.8336, 0.1735], green: [2.3854, -1.4659], blue: [0.087, -0.125], white: [0.333, 0.333] };
        let matrix_16 = xyz_to_rgb(&cam16_pri, 1.0);
        let base_cone_response_to_aab: M3 = [[2.0, 1.0, 1.0 / 9.0], [1.0, -12.0 / 11.0, 1.0 / 9.0], [1.0 / 20.0, 1.0 / 11.0, -2.0 / 9.0]];
        let rgb_to_xyz_m = rgb_to_xyz(prims, 1.0);
        let xyz_w = vm([REF_LUMINANCE; 3], &rgb_to_xyz_m);
        let y_w = xyz_w[1];
        let rgb_w = vm(xyz_w, &matrix_16);
        let k = 1.0 / (5.0 * L_A + 1.0);
        let k4 = k * k * k * k;
        let f_l = 0.2 * k4 * (5.0 * L_A) + 0.1 * (1.0 - k4).powf(2.0) * (5.0 * L_A).powf(1.0 / 3.0);
        let f_l_n = f_l / REF_LUMINANCE;
        let cz = model_gamma();
        let d_rgb = [0, 1, 2].map(|i| f_l_n * y_w / rgb_w[i]);
        let rgb_wc = [0, 1, 2].map(|i| d_rgb[i] * rgb_w[i]);
        let rgb_aw = rgb_wc.map(cone_compress_fwd);
        let cone_response_to_aab = mm(&scale_m(CAM_NL_SCALE, &IDENTITY), &base_cone_response_to_aab);
        let a_w = cone_response_to_aab[0][0] * rgb_aw[0] + cone_response_to_aab[1][0] * rgb_aw[1] + cone_response_to_aab[2][0] * rgb_aw[2];
        let a_w_j = cone_compress_fwd_abs(f_l);
        let m1 = mm(&rgb_to_xyz_m, &matrix_16);
        let m2 = scale_m(REF_LUMINANCE, &IDENTITY);
        let rgb_to_cam16 = mm(&m1, &m2);
        let mut diag = IDENTITY;
        for (i, d) in d_rgb.iter().enumerate() {
            diag[i][i] = *d;
        }
        let rgb_to_cam16_c = mm(&rgb_to_cam16, &diag);
        let s = 43.0 * SURROUND[2];
        let c = cone_response_to_aab;
        let cone_to_aab: M3 = [0, 1, 2].map(|i| [c[i][0] / a_w, c[i][1] * s, c[i][2] * s]);
        Self {
            rgb_to_cam16_c,
            cam16_c_to_rgb: invert(&rgb_to_cam16_c),
            cone_response_to_aab: cone_to_aab,
            aab_to_cone_response: invert(&cone_to_aab),
            f_l_n,
            cz,
            inv_cz: 1.0 / cz,
            a_w_j,
            inv_a_w_j: 1.0 / a_w_j,
        }
    }

    fn a_to_y(&self, a: f32) -> f32 {
        cone_compress_inv_abs(self.a_w_j * a) / self.f_l_n
    }

    fn j_to_y(&self, j: f32) -> f32 {
        self.a_to_y(j_to_achromatic_n(j.abs(), self.inv_cz))
    }

    fn y_to_j(&self, y: f32) -> f32 {
        let ra = cone_compress_fwd_abs(y.abs() * self.f_l_n);
        copysign(achromatic_n_to_j(ra * self.inv_a_w_j, self.cz), y)
    }

    fn rgb_to_aab(&self, rgb: V3) -> V3 {
        let rgb_a = vm(rgb, &self.rgb_to_cam16_c).map(cone_compress_fwd);
        vm(rgb_a, &self.cone_response_to_aab)
    }

    fn aab_to_jmh(&self, aab: V3) -> V3 {
        if aab[0] <= 0.0 {
            return [0.0; 3];
        }
        let j = achromatic_n_to_j(aab[0], self.cz);
        let m = (aab[1] * aab[1] + aab[2] * aab[2]).sqrt();
        let h = wrap_to_360(aab[2].atan2(aab[1]) * 180.0 / PI);
        [j, m, h]
    }

    fn rgb_to_jmh(&self, rgb: V3) -> V3 {
        self.aab_to_jmh(self.rgb_to_aab(rgb))
    }

    fn jmh_to_rgb(&self, jmh: V3) -> V3 {
        let h_rad = jmh[2] / 180.0 * PI;
        let a = j_to_achromatic_n(jmh[0], self.inv_cz);
        let aab = [a, jmh[1] * h_rad.cos(), jmh[1] * h_rad.sin()];
        let rgb_a = vm(aab, &self.aab_to_cone_response).map(cone_compress_inv);
        vm(rgb_a, &self.cam16_c_to_rgb)
    }
}

// ---------------------------------------------------------------- output transform parameters

#[derive(Clone, Copy, Debug)]
struct HueDependentGamutParams {
    jm_cusp: [f32; 2],
    gamma_bottom_inv: f32,
    gamma_top_inv: f32,
    focus_j: f32,
    analytical_threshold: f32,
}

#[derive(Clone, Debug)]
struct OdtParams {
    peak_luminance: f32,
    input: JmhParams,
    reach: JmhParams,
    limit: JmhParams,
    ts: TsParams,
    limit_j_max: f32,
    model_gamma_inv: f32,
    table_reach_m: [f32; TOTAL_TABLE_SIZE],
    sat: f32,
    sat_thr: f32,
    compr: f32,
    chroma_compress_scale: f32,
    mid_j: f32,
    focus_dist: f32,
    lower_hull_gamma_inv: f32,
    table_hues: [f32; TOTAL_TABLE_SIZE],
    table_gamut_cusps: [V3; TOTAL_TABLE_SIZE],
    table_upper_hull_gamma: [f32; TOTAL_TABLE_SIZE],
    hue_linearity_search_range: [i32; 2],
    ap0_to_ap1: M3,
    ap1_to_ap0: M3,
}

fn reach_m_from_table(h: f32, table: &[f32; TOTAL_TABLE_SIZE]) -> f32 {
    let base = hue_position_in_uniform_table(h, TABLE_SIZE);
    let t = h - base as f32;
    let i_lo = base + BASE_INDEX;
    lerp(table[i_lo], table[(i_lo + 1).min(TOTAL_TABLE_SIZE - 1)], t)
}

fn reinhard_remap(scale: f32, nd: f32, invert: bool) -> f32 {
    if invert { if nd >= 1.0 { scale } else { scale * -(nd / (nd - 1.0)) } } else { scale * nd / (1.0 + nd) }
}

fn toe(x: f32, limit: f32, k1_in: f32, k2_in: f32, invert: bool) -> f32 {
    if x > limit {
        return x;
    }
    let k2 = k2_in.max(0.001);
    let k1 = (k1_in * k1_in + k2 * k2).sqrt();
    let k3 = (limit + k1) / (limit + k2);
    if invert {
        (x * x + k1 * x) / (k3 * (x + k2))
    } else {
        let minus_b = k3 * x - k1;
        let minus_c = k2 * k3 * x;
        0.5 * (minus_b + (minus_b * minus_b + 4.0 * minus_c).sqrt())
    }
}

fn chroma_compress_norm(h: f32, scale: f32) -> f32 {
    let hr = h / 180.0 * PI;
    let a = hr.cos();
    let b = hr.sin();
    let cos_hr2 = a * a - b * b;
    let sin_hr2 = 2.0 * a * b;
    let cos_hr3 = 4.0 * a * a * a - 3.0 * a;
    let sin_hr3 = 3.0 * b - 4.0 * b * b * b;
    let m = 11.34072 * a + 16.46899 * cos_hr2 + 7.88380 * cos_hr3 + 14.66441 * b + -6.37224 * sin_hr2 + 9.19364 * sin_hr3 + 77.12896;
    m * scale
}

fn compute_compression_vector_slope(intersect_j: f32, focus_j: f32, limit_j_max: f32, slope_gain: f32) -> f32 {
    let direction_scalar = if intersect_j < focus_j { intersect_j } else { limit_j_max - intersect_j };
    direction_scalar * (intersect_j - focus_j) / (focus_j * slope_gain)
}

fn solve_j_intersect(j: f32, m: f32, focus_j: f32, max_j: f32, slope_gain: f32) -> f32 {
    let m_scaled = m / slope_gain;
    let a = m_scaled / focus_j;
    if j < focus_j {
        let b = 1.0 - m_scaled;
        let c = -j;
        let root = (b * b - 4.0 * a * c).sqrt();
        -2.0 * c / (b + root)
    } else {
        let b = -(1.0 + m_scaled + max_j * a);
        let c = max_j * m_scaled + j;
        let root = (b * b - 4.0 * a * c).sqrt();
        -2.0 * c / (b - root)
    }
}

fn smin_scaled(a: f32, b: f32, scale_reference: f32) -> f32 {
    let s_scaled = SMOOTH_CUSPS * scale_reference;
    let h = (s_scaled - (a - b).abs()).max(0.0) / s_scaled;
    a.min(b) - h * h * h * s_scaled * (1.0 / 6.0)
}

fn estimate_line_and_boundary_intersection_m(j_axis_intersect: f32, slope: f32, inv_gamma: f32, j_max: f32, m_max: f32, j_intersection_reference: f32) -> f32 {
    let normalised_j = j_axis_intersect / j_intersection_reference;
    let shifted_intersection = j_intersection_reference * normalised_j.powf(inv_gamma);
    shifted_intersection * m_max / (j_max - slope * m_max)
}

fn find_gamut_boundary_intersection(
    jm_cusp: [f32; 2],
    j_max: f32,
    gamma_top_inv: f32,
    gamma_bottom_inv: f32,
    j_intersect_source: f32,
    slope: f32,
    j_intersect_cusp: f32,
) -> f32 {
    let m_boundary_lower = estimate_line_and_boundary_intersection_m(j_intersect_source, slope, gamma_bottom_inv, jm_cusp[0], jm_cusp[1], j_intersect_cusp);
    let f_j_intersect_cusp = j_max - j_intersect_cusp;
    let f_j_intersect_source = j_max - j_intersect_source;
    let f_jm_cusp_j = j_max - jm_cusp[0];
    let m_boundary_upper = estimate_line_and_boundary_intersection_m(f_j_intersect_source, -slope, gamma_top_inv, f_jm_cusp_j, jm_cusp[1], f_j_intersect_cusp);
    smin_scaled(m_boundary_lower, m_boundary_upper, jm_cusp[1])
}

fn get_focus_gain(j: f32, analytical_threshold: f32, limit_j_max: f32, focus_dist: f32) -> f32 {
    let mut gain = limit_j_max * focus_dist;
    if j > analytical_threshold {
        let mut adjustment = ((limit_j_max - analytical_threshold) / (limit_j_max - j).max(0.0001)).log10();
        adjustment = adjustment * adjustment + 1.0;
        gain *= adjustment;
    }
    gain
}

fn remap_m(m: f32, gamut_boundary_m: f32, reach_boundary_m: f32, invert: bool) -> f32 {
    let boundary_ratio = gamut_boundary_m / reach_boundary_m;
    let proportion = boundary_ratio.max(COMPRESSION_THRESHOLD);
    let threshold = proportion * gamut_boundary_m;
    if m <= threshold || proportion >= 1.0 {
        return m;
    }
    let m_offset = m - threshold;
    let gamut_offset = gamut_boundary_m - threshold;
    let reach_offset = reach_boundary_m - threshold;
    let scale = reach_offset / ((reach_offset / gamut_offset) - 1.0);
    let nd = m_offset / scale;
    threshold + reinhard_remap(scale, nd, invert)
}

fn compute_focus_j(cusp_j: f32, mid_j: f32, limit_j_max: f32) -> f32 {
    lerp(cusp_j, mid_j, 1f32.min(CUSP_MID_BLEND - (cusp_j / limit_j_max)))
}

fn any_below_zero(rgb: V3) -> bool {
    rgb[0] < 0.0 || rgb[1] < 0.0 || rgb[2] < 0.0
}

/// The six cube corners in the order red, yellow, green, cyan, blue, magenta.
fn unit_cube_cusp_corner(corner: usize) -> V3 {
    let on = |offset: usize| if (corner + offset) % CUSP_CORNER_COUNT < 3 { 1.0 } else { 0.0 };
    [on(1), on(5), on(3)]
}

const TEST_POSITIONS: [f32; 5] = [0.01, 0.1, 0.5, 0.8, 0.99];

struct GammaTest {
    jmh: V3,
    j_intersect_source: f32,
    slope: f32,
    j_intersect_cusp: f32,
}

impl OdtParams {
    fn new(peak_luminance: f32, limiting: &Chromaticities) -> Box<Self> {
        let input = JmhParams::new(&AP0);
        let reach = JmhParams::new(&AP1);
        let limit = JmhParams::new(limiting);
        let ts = TsParams::new(peak_luminance);
        let limit_j_max = input.y_to_j(peak_luminance);
        let model_gamma_inv = 1.0 / model_gamma();
        let lower_hull_gamma = 1.14 + 0.07 * ts.log_peak;
        let mut p = Box::new(Self {
            peak_luminance,
            input,
            reach,
            limit,
            ts,
            limit_j_max,
            model_gamma_inv,
            table_reach_m: [0.0; TOTAL_TABLE_SIZE],
            sat: (CHROMA_EXPAND - (CHROMA_EXPAND * CHROMA_EXPAND_FACT) * ts.log_peak).max(0.2),
            sat_thr: CHROMA_EXPAND_THR / peak_luminance,
            compr: CHROMA_COMPRESS + (CHROMA_COMPRESS * CHROMA_COMPRESS_FACT) * ts.log_peak,
            chroma_compress_scale: (0.03379 * peak_luminance).powf(0.30596) - 0.45135,
            mid_j: input.y_to_j(ts.c_t * REF_LUMINANCE),
            focus_dist: FOCUS_DISTANCE + FOCUS_DISTANCE * FOCUS_DISTANCE_SCALING * ts.log_peak,
            lower_hull_gamma_inv: 1.0 / lower_hull_gamma,
            table_hues: [0.0; TOTAL_TABLE_SIZE],
            table_gamut_cusps: [[0.0; 3]; TOTAL_TABLE_SIZE],
            table_upper_hull_gamma: [0.0; TOTAL_TABLE_SIZE],
            hue_linearity_search_range: [0, 1],
            ap0_to_ap1: mm(&rgb_to_xyz(&AP0, 1.0), &xyz_to_rgb(&AP1, 1.0)),
            ap1_to_ap0: ap1_to_ap0_matrix(),
        });
        p.table_reach_m = make_reach_m_table(&p.reach, p.limit_j_max);
        p.table_gamut_cusps = p.make_uniform_hue_gamut_table();
        for i in 0..TOTAL_TABLE_SIZE {
            p.table_hues[i] = p.table_gamut_cusps[i][2];
        }
        p.table_upper_hull_gamma = p.make_upper_hull_gamma_table();
        p.hue_linearity_search_range = determine_hue_linearity_search_range(&p.table_hues);
        p
    }

    // ------------------------------------------------------------ chroma compression

    fn chroma_compress_fwd(&self, jmh: V3, tonemapped_j: f32) -> V3 {
        let [j, m, h] = jmh;
        let mut m_compr = m;
        if m != 0.0 {
            let nj = tonemapped_j / self.limit_j_max;
            let snj = (1.0 - nj).max(0.0);
            let mnorm = chroma_compress_norm(h, self.chroma_compress_scale);
            let limit = nj.powf(self.model_gamma_inv) * reach_m_from_table(h, &self.table_reach_m) / mnorm;
            let toe_limit = limit - 0.001;
            let toe_snj_sat = snj * self.sat;
            let toe_sqrt_nj_sat_thr = (nj * nj + self.sat_thr).sqrt();
            let toe_nj_compr = nj * self.compr;
            m_compr = m * (tonemapped_j / j).powf(self.model_gamma_inv);
            m_compr /= mnorm;
            m_compr = limit - toe(limit - m_compr, toe_limit, toe_snj_sat, toe_sqrt_nj_sat_thr, false);
            m_compr = toe(m_compr, limit, toe_nj_compr, snj, false);
            m_compr *= mnorm;
        }
        [tonemapped_j, m_compr, h]
    }

    fn chroma_compress_inv(&self, jmh: V3, j: f32) -> V3 {
        let [tonemapped_j, m_compr, h] = jmh;
        let mut m = m_compr;
        if m_compr != 0.0 {
            let nj = tonemapped_j / self.limit_j_max;
            let snj = (1.0 - nj).max(0.0);
            let mnorm = chroma_compress_norm(h, self.chroma_compress_scale);
            let limit = nj.powf(self.model_gamma_inv) * reach_m_from_table(h, &self.table_reach_m) / mnorm;
            let toe_limit = limit - 0.001;
            let toe_snj_sat = snj * self.sat;
            let toe_sqrt_nj_sat_thr = (nj * nj + self.sat_thr).sqrt();
            let toe_nj_compr = nj * self.compr;
            m = m_compr / mnorm;
            m = toe(m, limit, toe_nj_compr, snj, true);
            m = limit - toe(limit - m, toe_limit, toe_snj_sat, toe_sqrt_nj_sat_thr, true);
            m *= mnorm;
            m *= (tonemapped_j / j).powf(-self.model_gamma_inv);
        }
        [j, m, h]
    }

    fn tonemap_and_compress_fwd(&self, jmh: V3) -> V3 {
        let linear = self.input.j_to_y(jmh[0]) / REF_LUMINANCE;
        let tonemapped_y = self.ts.forward(linear);
        let j_ts = self.input.y_to_j(tonemapped_y);
        self.chroma_compress_fwd(jmh, j_ts)
    }

    fn tonemap_and_compress_inv(&self, jmh_tc: V3) -> V3 {
        let luminance = self.input.j_to_y(jmh_tc[0]);
        let linear = self.ts.inverse(luminance / REF_LUMINANCE);
        let j = self.input.y_to_j(linear * REF_LUMINANCE);
        self.chroma_compress_inv(jmh_tc, j)
    }

    // ------------------------------------------------------------ gamut compression

    fn compress_gamut(&self, jmh: V3, jx: f32, hdp: &HueDependentGamutParams, invert: bool) -> V3 {
        let [j, m, h] = jmh;
        let slope_gain = get_focus_gain(jx, hdp.analytical_threshold, self.limit_j_max, self.focus_dist);
        let j_intersect_source = solve_j_intersect(j, m, hdp.focus_j, self.limit_j_max, slope_gain);
        let gamut_slope = compute_compression_vector_slope(j_intersect_source, hdp.focus_j, self.limit_j_max, slope_gain);
        let j_intersect_cusp = solve_j_intersect(hdp.jm_cusp[0], hdp.jm_cusp[1], hdp.focus_j, self.limit_j_max, slope_gain);
        let gamut_boundary_m = find_gamut_boundary_intersection(
            hdp.jm_cusp,
            self.limit_j_max,
            hdp.gamma_top_inv,
            hdp.gamma_bottom_inv,
            j_intersect_source,
            gamut_slope,
            j_intersect_cusp,
        );
        if gamut_boundary_m <= 0.0 {
            return [j, 0.0, h];
        }
        let reach_max_m = reach_m_from_table(h, &self.table_reach_m);
        let reach_boundary_m =
            estimate_line_and_boundary_intersection_m(j_intersect_source, gamut_slope, self.model_gamma_inv, self.limit_j_max, reach_max_m, self.limit_j_max);
        let remapped_m = remap_m(m, gamut_boundary_m, reach_boundary_m, invert);
        [j_intersect_source + remapped_m * gamut_slope, remapped_m, h]
    }

    fn cusp_from_table(&self, h: f32) -> [f32; 2] {
        let table = &self.table_gamut_cusps;
        let mut low_i = 0usize;
        let mut high_i = BASE_INDEX + TABLE_SIZE;
        let mut i = hue_position_in_uniform_table(h, TABLE_SIZE) + BASE_INDEX;
        while low_i + 1 < high_i {
            if h > table[i][2] {
                low_i = i;
            } else {
                high_i = i;
            }
            i = (low_i + high_i) / 2;
        }
        let lo = table[high_i - 1];
        let hi = table[high_i];
        let t = (h - lo[2]) / (hi[2] - lo[2]);
        [lerp(lo[0], hi[0], t), lerp(lo[1], hi[1], t)]
    }

    fn lookup_hue_interval(&self, h: f32) -> usize {
        let i = (BASE_INDEX + hue_position_in_uniform_table(h, TOTAL_TABLE_SIZE)) as i32;
        let [lo_pad, hi_pad] = self.hue_linearity_search_range;
        let mut i_lo = (BASE_INDEX as i32).max(i + lo_pad) as usize;
        let mut i_hi = ((BASE_INDEX + TABLE_SIZE) as i32).min(i + hi_pad) as usize;
        let mut i = (i as usize).min(TOTAL_TABLE_SIZE - 1);
        while i_lo + 1 < i_hi {
            if h > self.table_hues[i] {
                i_lo = i;
            } else {
                i_hi = i;
            }
            i = (i_lo + i_hi) / 2;
        }
        i_hi.max(1)
    }

    fn hue_dependent(&self, hue: f32) -> HueDependentGamutParams {
        let i_hi = self.lookup_hue_interval(hue);
        // The reference weights by the hue difference itself (the table is about a degree apart).
        let t = hue - self.table_hues[i_hi - 1];
        let jm_cusp = self.cusp_from_table(hue);
        HueDependentGamutParams {
            jm_cusp,
            gamma_bottom_inv: self.lower_hull_gamma_inv,
            gamma_top_inv: lerp(self.table_upper_hull_gamma[i_hi - 1], self.table_upper_hull_gamma[i_hi], t),
            focus_j: compute_focus_j(jm_cusp[0], self.mid_j, self.limit_j_max),
            analytical_threshold: lerp(jm_cusp[0], self.limit_j_max, FOCUS_GAIN_BLEND),
        }
    }

    fn gamut_compress_fwd(&self, jmh: V3) -> V3 {
        let [j, m, h] = jmh;
        if j <= 0.0 {
            return [0.0, 0.0, h];
        }
        if m < 0.0 || j > self.limit_j_max {
            return [j, 0.0, h];
        }
        let hdp = self.hue_dependent(h);
        self.compress_gamut(jmh, j, &hdp, false)
    }

    fn gamut_compress_inv(&self, jmh: V3) -> V3 {
        let [j, m, h] = jmh;
        if j <= 0.0 {
            return [0.0, 0.0, h];
        }
        if m < 0.0 || j > self.limit_j_max {
            return [j, 0.0, h];
        }
        let hdp = self.hue_dependent(h);
        let mut jx = j;
        if jx > hdp.analytical_threshold {
            jx = self.compress_gamut(jmh, jx, &hdp, true)[0];
        }
        self.compress_gamut(jmh, jx, &hdp, true)
    }

    // ------------------------------------------------------------ table building

    fn limiting_cusp_corners(&self) -> ([V3; TOTAL_CORNER_COUNT], [V3; TOTAL_CORNER_COUNT]) {
        let mut temp_rgb = [[0.0; 3]; CUSP_CORNER_COUNT];
        let mut temp_jmh = [[0.0; 3]; CUSP_CORNER_COUNT];
        let mut min_index = 0;
        for i in 0..CUSP_CORNER_COUNT {
            temp_rgb[i] = unit_cube_cusp_corner(i).map(|c| c * (self.peak_luminance / REF_LUMINANCE));
            temp_jmh[i] = self.limit.rgb_to_jmh(temp_rgb[i]);
            if temp_jmh[i][2] < temp_jmh[min_index][2] {
                min_index = i;
            }
        }
        let mut rgb = [[0.0; 3]; TOTAL_CORNER_COUNT];
        let mut jmh = [[0.0; 3]; TOTAL_CORNER_COUNT];
        for i in 0..CUSP_CORNER_COUNT {
            rgb[i + 1] = temp_rgb[(i + min_index) % CUSP_CORNER_COUNT];
            jmh[i + 1] = temp_jmh[(i + min_index) % CUSP_CORNER_COUNT];
        }
        rgb[0] = rgb[CUSP_CORNER_COUNT];
        rgb[CUSP_CORNER_COUNT + 1] = rgb[1];
        jmh[0] = jmh[CUSP_CORNER_COUNT];
        jmh[CUSP_CORNER_COUNT + 1] = jmh[1];
        jmh[0][2] -= HUE_LIMIT;
        jmh[CUSP_CORNER_COUNT + 1][2] += HUE_LIMIT;
        (rgb, jmh)
    }

    fn reach_corners(&self) -> [V3; TOTAL_CORNER_COUNT] {
        let mut temp_jmh = [[0.0; 3]; CUSP_CORNER_COUNT];
        let limit_a = j_to_achromatic_n(self.limit_j_max, self.reach.inv_cz);
        let mut min_index = 0;
        for (i, corner) in temp_jmh.iter_mut().enumerate() {
            let rgb_vector = unit_cube_cusp_corner(i);
            let mut lower = 0.0f32;
            let mut upper = self.ts.forward_limit;
            while (upper - lower) > REACH_CUSP_TOLERANCE {
                let test = (lower + upper) / 2.0;
                let a = self.reach.rgb_to_aab(rgb_vector.map(|c| c * test))[0];
                if a < limit_a {
                    lower = test;
                } else {
                    upper = test;
                }
            }
            *corner = self.reach.rgb_to_jmh(rgb_vector.map(|c| c * upper));
        }
        for i in 0..CUSP_CORNER_COUNT {
            if temp_jmh[i][2] < temp_jmh[min_index][2] {
                min_index = i;
            }
        }
        let mut jmh = [[0.0; 3]; TOTAL_CORNER_COUNT];
        for i in 0..CUSP_CORNER_COUNT {
            jmh[i + 1] = temp_jmh[(i + min_index) % CUSP_CORNER_COUNT];
        }
        jmh[0] = jmh[CUSP_CORNER_COUNT];
        jmh[CUSP_CORNER_COUNT + 1] = jmh[1];
        jmh[0][2] -= HUE_LIMIT;
        jmh[CUSP_CORNER_COUNT + 1][2] += HUE_LIMIT;
        jmh
    }

    fn find_display_cusp_for_hue(&self, hue: f32, rgb_corners: &[V3; TOTAL_CORNER_COUNT], jmh_corners: &[V3; TOTAL_CORNER_COUNT]) -> [f32; 2] {
        let mut upper_corner = 1;
        for (i, c) in jmh_corners.iter().enumerate().skip(1) {
            if c[2] > hue {
                upper_corner = i;
                break;
            }
        }
        let lower_corner = upper_corner - 1;
        if jmh_corners[lower_corner][2] == hue {
            return [jmh_corners[lower_corner][0], jmh_corners[lower_corner][1]];
        }
        let cusp_lower = rgb_corners[lower_corner];
        let cusp_upper = rgb_corners[upper_corner];
        let mut lower_t = 0.0f32;
        let mut upper_t = 1.0f32;
        while (upper_t - lower_t) > DISPLAY_CUSP_TOLERANCE {
            let sample_t = (lower_t + upper_t) / 2.0;
            let jmh = self.limit.rgb_to_jmh(lerp3(cusp_lower, cusp_upper, sample_t));
            if jmh[2] < jmh_corners[lower_corner][2] {
                upper_t = sample_t;
            } else if jmh[2] >= jmh_corners[upper_corner][2] {
                lower_t = sample_t;
            } else if jmh[2] > hue {
                upper_t = sample_t;
            } else {
                lower_t = sample_t;
            }
        }
        let sample_t = (lower_t + upper_t) / 2.0;
        let jmh = self.limit.rgb_to_jmh(lerp3(cusp_lower, cusp_upper, sample_t));
        [jmh[0], jmh[1]]
    }

    fn make_uniform_hue_gamut_table(&self) -> [V3; TOTAL_TABLE_SIZE] {
        let reach_jmh = self.reach_corners();
        let (limit_rgb, limit_jmh) = self.limiting_cusp_corners();
        let sorted_hues = extract_sorted_cube_hues(&reach_jmh, &limit_jmh);
        let hue_table = build_hue_table(&sorted_hues);
        let mut out = [[0.0; 3]; TOTAL_TABLE_SIZE];
        for i in BASE_INDEX..TOTAL_TABLE_SIZE {
            let hue = hue_table[i];
            let jm = self.find_display_cusp_for_hue(hue, &limit_rgb, &limit_jmh);
            out[i] = [jm[0], jm[1] * (1.0 + SMOOTH_M * SMOOTH_CUSPS), hue];
        }
        out[0] = [out[TABLE_SIZE][0], out[TABLE_SIZE][1], hue_table[0]];
        out[BASE_INDEX + TABLE_SIZE] = [out[BASE_INDEX][0], out[BASE_INDEX][1], hue_table[BASE_INDEX + TABLE_SIZE]];
        out
    }

    fn gamma_tests(&self, jm_cusp: [f32; 2], hue: f32) -> [GammaTest; 5] {
        let analytical_threshold = lerp(jm_cusp[0], self.limit_j_max, FOCUS_GAIN_BLEND);
        let focus_j = compute_focus_j(jm_cusp[0], self.mid_j, self.limit_j_max);
        TEST_POSITIONS.map(|pos| {
            let test_j = lerp(jm_cusp[0], self.limit_j_max, pos);
            let slope_gain = get_focus_gain(test_j, analytical_threshold, self.limit_j_max, self.focus_dist);
            let j_intersect = solve_j_intersect(test_j, jm_cusp[1], focus_j, self.limit_j_max, slope_gain);
            let slope = compute_compression_vector_slope(j_intersect, focus_j, self.limit_j_max, slope_gain);
            let j_cusp = solve_j_intersect(jm_cusp[0], jm_cusp[1], focus_j, self.limit_j_max, slope_gain);
            GammaTest { jmh: [test_j, jm_cusp[1], hue], j_intersect_source: j_intersect, slope, j_intersect_cusp: j_cusp }
        })
    }

    fn evaluate_gamma_fit(&self, jm_cusp: [f32; 2], tests: &[GammaTest; 5], top_gamma_inv: f32) -> bool {
        let luminance_limit = self.peak_luminance / REF_LUMINANCE;
        for t in tests {
            let approx_m = find_gamut_boundary_intersection(
                jm_cusp,
                self.limit_j_max,
                top_gamma_inv,
                self.lower_hull_gamma_inv,
                t.j_intersect_source,
                t.slope,
                t.j_intersect_cusp,
            );
            let approx_j = t.j_intersect_source + t.slope * approx_m;
            let rgb = self.limit.jmh_to_rgb([approx_j, approx_m, t.jmh[2]]);
            if !(rgb[0] > luminance_limit || rgb[1] > luminance_limit || rgb[2] > luminance_limit) {
                return false;
            }
        }
        true
    }

    fn make_upper_hull_gamma_table(&self) -> [f32; TOTAL_TABLE_SIZE] {
        let mut gamma = [0.0; TOTAL_TABLE_SIZE];
        for i in BASE_INDEX..BASE_INDEX + TABLE_SIZE {
            let cusp = self.table_gamut_cusps[i];
            let jm_cusp = [cusp[0], cusp[1]];
            let tests = self.gamma_tests(jm_cusp, cusp[2]);
            let mut low = GAMMA_MINIMUM;
            let mut high = low + GAMMA_SEARCH_STEP;
            let mut outside = false;
            while !outside && high < GAMMA_MAXIMUM {
                if self.evaluate_gamma_fit(jm_cusp, &tests, 1.0 / high) {
                    outside = true;
                } else {
                    low = high;
                    high += GAMMA_SEARCH_STEP;
                }
            }
            while (high - low) > GAMMA_ACCURACY {
                let test_gamma = (high + low) / 2.0;
                if self.evaluate_gamma_fit(jm_cusp, &tests, 1.0 / test_gamma) {
                    high = test_gamma;
                } else {
                    low = test_gamma;
                }
            }
            gamma[i] = 1.0 / high;
        }
        gamma[0] = gamma[TABLE_SIZE];
        gamma[TABLE_SIZE + BASE_INDEX] = gamma[BASE_INDEX];
        gamma
    }

    fn forward(&self, aces: V3) -> V3 {
        // Clamp to AP1's positive range so no colour starts outside the reach gamut.
        let ap1 = vm(aces, &self.ap0_to_ap1).map(|c| c.clamp(0.0, self.ts.forward_limit));
        let clamped = vm(ap1, &self.ap1_to_ap0);
        let jmh = self.input.rgb_to_jmh(clamped);
        let tonemapped = self.tonemap_and_compress_fwd(jmh);
        let compressed = self.gamut_compress_fwd(tonemapped);
        self.limit.jmh_to_rgb(compressed)
    }

    fn inverse(&self, rgb: V3) -> V3 {
        let compressed = self.limit.rgb_to_jmh(rgb);
        let tonemapped = self.gamut_compress_inv(compressed);
        let jmh = self.tonemap_and_compress_inv(tonemapped);
        self.input.jmh_to_rgb(jmh)
    }
}

fn make_reach_m_table(params: &JmhParams, limit_j_max: f32) -> [f32; TOTAL_TABLE_SIZE] {
    let mut table = [0.0; TOTAL_TABLE_SIZE];
    for i in 0..TABLE_SIZE {
        let hue = base_hue_for_position(i, TABLE_SIZE);
        let search_range = 50.0f32;
        let search_maximum = 1300.0f32;
        let mut low = 0.0f32;
        let mut high = low + search_range;
        let mut outside = false;
        while !outside && high < search_maximum {
            outside = any_below_zero(params.jmh_to_rgb([limit_j_max, high, hue]));
            if !outside {
                low = high;
                high += search_range;
            }
        }
        while high - low > 1e-2 {
            let sample_m = (high + low) / 2.0;
            if any_below_zero(params.jmh_to_rgb([limit_j_max, sample_m, hue])) {
                high = sample_m;
            } else {
                low = sample_m;
            }
        }
        table[i + BASE_INDEX] = high;
    }
    table[0] = table[TABLE_SIZE];
    table[BASE_INDEX + TABLE_SIZE] = table[BASE_INDEX];
    table
}

fn extract_sorted_cube_hues(reach: &[V3; TOTAL_CORNER_COUNT], limit: &[V3; TOTAL_CORNER_COUNT]) -> [f32; MAX_SORTED_CORNERS] {
    let mut sorted = [0.0; MAX_SORTED_CORNERS];
    let mut idx = 0;
    let mut reach_idx = 1;
    let mut limit_idx = 1;
    while (reach_idx < CUSP_CORNER_COUNT + 1 || limit_idx < CUSP_CORNER_COUNT + 1) && idx < MAX_SORTED_CORNERS {
        let reach_hue = reach[reach_idx][2];
        let limit_hue = limit[limit_idx][2];
        if reach_hue == limit_hue {
            sorted[idx] = reach_hue;
            reach_idx += 1;
            limit_idx += 1;
        } else if reach_hue < limit_hue {
            sorted[idx] = reach_hue;
            reach_idx += 1;
        } else {
            sorted[idx] = limit_hue;
            limit_idx += 1;
        }
        idx += 1;
    }
    sorted
}

fn build_hue_sample_interval(samples: i32, lower: f32, upper: f32, table: &mut [f32; TOTAL_TABLE_SIZE], base: i32) {
    let delta = (upper - lower) / samples as f32;
    for i in 0..samples.max(0) {
        if let Some(slot) = usize::try_from(base + i).ok().and_then(|k| table.get_mut(k)) {
            *slot = lower + i as f32 * delta;
        }
    }
}

fn build_hue_table(sorted_hues: &[f32; MAX_SORTED_CORNERS]) -> [f32; TOTAL_TABLE_SIZE] {
    let mut hue_table = [0.0; TOTAL_TABLE_SIZE];
    let ideal_spacing = TABLE_SIZE as f32 / HUE_LIMIT;
    let mut samples_count = [0i32; 2 * CUSP_CORNER_COUNT + 2];
    let mut last_idx = 0i32;
    let mut min_index: i32 = if sorted_hues[0] == 0.0 { 0 } else { 1 };
    for hue_idx in 0..MAX_SORTED_CORNERS {
        let mut nominal_idx = round_ctl(sorted_hues[hue_idx] * ideal_spacing).max(min_index as f32).min((TABLE_SIZE - 1) as f32) as i32;
        if last_idx == nominal_idx {
            if hue_idx > 1 && samples_count[hue_idx - 2] != (samples_count[hue_idx - 1] - 1) {
                samples_count[hue_idx - 1] -= 1;
            } else {
                nominal_idx += 1;
            }
        }
        samples_count[hue_idx] = nominal_idx.min(TABLE_SIZE as i32 - 1);
        min_index = nominal_idx;
        last_idx = min_index;
    }
    let mut total_samples = 0i32;
    build_hue_sample_interval(samples_count[0], 0.0, sorted_hues[0], &mut hue_table, total_samples + 1);
    total_samples += samples_count[0];
    for i in 1..MAX_SORTED_CORNERS {
        let samples = samples_count[i] - samples_count[i - 1];
        build_hue_sample_interval(samples, sorted_hues[i - 1], sorted_hues[i], &mut hue_table, total_samples + 1);
        total_samples += samples;
    }
    build_hue_sample_interval(TABLE_SIZE as i32 - total_samples, sorted_hues[MAX_SORTED_CORNERS - 1], HUE_LIMIT, &mut hue_table, total_samples + 1);
    hue_table[0] = hue_table[BASE_INDEX + TABLE_SIZE - 1] - HUE_LIMIT;
    hue_table[BASE_INDEX + TABLE_SIZE] = hue_table[BASE_INDEX] + HUE_LIMIT;
    hue_table
}

fn determine_hue_linearity_search_range(hue_table: &[f32; TOTAL_TABLE_SIZE]) -> [i32; 2] {
    let mut range = [0i32, 1i32];
    for (i, hue) in hue_table.iter().enumerate().take(BASE_INDEX + TABLE_SIZE).skip(BASE_INDEX) {
        let pos = hue_position_in_uniform_table(*hue, TOTAL_TABLE_SIZE) as i32;
        let delta = i as i32 - pos;
        range[0] = range[0].min(delta);
        range[1] = range[1].max(delta + 1);
    }
    range
}

// ---------------------------------------------------------------- display encoding

fn moncurve_inv(y: f32, gamma: f32, offs: f32) -> f32 {
    let yb = (offs * gamma / ((gamma - 1.0) * (1.0 + offs))).powf(gamma);
    let rs = ((gamma - 1.0) / offs).powf(gamma - 1.0) * ((1.0 + offs) / gamma).powf(gamma);
    if y >= yb { (1.0 + offs) * y.powf(1.0 / gamma) - offs } else { y * rs }
}

fn moncurve_fwd(x: f32, gamma: f32, offs: f32) -> f32 {
    let fs = ((gamma - 1.0) / offs) * (offs * gamma / ((gamma - 1.0) * (1.0 + offs))).powf(gamma);
    let xb = offs / (gamma - 1.0);
    if x >= xb { ((x + offs) / (1.0 + offs)).powf(gamma) } else { x * fs }
}

const PQ_M1: f32 = 2610.0 / 4096.0 / 4.0;
const PQ_M2: f32 = 78.843_75;
const PQ_C1: f32 = 0.835_937_5;
const PQ_C2: f32 = 2413.0 / 4096.0 * 32.0;
const PQ_C3: f32 = 18.6875;
const PQ_C: f32 = 10000.0;

fn y_to_st2084(c: f32) -> f32 {
    let lm = (c / PQ_C).powf(PQ_M1);
    ((PQ_C1 + PQ_C2 * lm) / (1.0 + PQ_C3 * lm)).powf(PQ_M2)
}

fn st2084_to_y(n: f32) -> f32 {
    let np = n.powf(1.0 / PQ_M2);
    let l = (np - PQ_C1).max(0.0) / (PQ_C2 - PQ_C3 * np);
    l.powf(1.0 / PQ_M1) * PQ_C
}

impl Eotf {
    /// Display-linear light (1.0 = 100 cd/m²) to code values.
    pub fn encode(self, v: f32) -> f32 {
        let v = v.max(0.0);
        match self {
            Eotf::Linear => v,
            Eotf::Pq => y_to_st2084(REF_LUMINANCE * v),
            Eotf::Gamma26 => v.powf(1.0 / 2.6),
            // BT.1886 with Lw = 1, Lb = 0 is a pure 2.4 power.
            Eotf::Bt1886 => v.powf(1.0 / 2.4),
            Eotf::Gamma22 => v.powf(1.0 / 2.2),
            Eotf::Srgb => moncurve_inv(v, 2.4, 0.055),
        }
    }

    /// Code values to display-linear light.
    pub fn decode(self, cv: f32) -> f32 {
        match self {
            Eotf::Linear => cv,
            Eotf::Pq => st2084_to_y(cv) / REF_LUMINANCE,
            Eotf::Gamma26 => cv.max(0.0).powf(2.6),
            Eotf::Bt1886 => cv.max(0.0).powf(2.4),
            Eotf::Gamma22 => cv.max(0.0).powf(2.2),
            Eotf::Srgb => moncurve_fwd(cv, 2.4, 0.055),
        }
    }
}

// ---------------------------------------------------------------- the public transform

/// One ACES 2.0 Output Transform: a rendering for a display of `peak_luminance` cd/m² limited to
/// the `limiting` gamut and white, encoded for a display with `encoding` primaries and `eotf`.
/// Building one computes its gamut tables (a few hundred thousand model evaluations); reuse it.
#[derive(Clone, Debug)]
pub struct OutputTransform {
    p: Box<OdtParams>,
    limit_to_display: M3,
    display_to_limit: M3,
    white_scale: Option<f32>,
    eotf: Eotf,
}

impl OutputTransform {
    pub fn new(peak_luminance: f32, limiting: Chromaticities, encoding: Chromaticities, eotf: Eotf) -> Self {
        let p = OdtParams::new(peak_luminance, &limiting);
        let limit_to_display = mm(&rgb_to_xyz(&limiting, 1.0), &xyz_to_rgb(&encoding, 1.0));
        // A creative white other than the display's: scale so the largest channel of white is 1.
        let white_scale = (limiting.white != encoding.white).then(|| {
            let w = vm([1.0; 3], &limit_to_display);
            1.0 / w[0].max(w[1]).max(w[2])
        });
        Self { p, display_to_limit: invert(&limit_to_display), limit_to_display, white_scale, eotf }
    }

    /// SDR video for an sRGB display: 100 cd/m², Rec.709 primaries, D65, piecewise sRGB curve.
    pub fn srgb_100() -> Self {
        Self::new(100.0, REC709, REC709, Eotf::Srgb)
    }

    /// SDR video for a BT.1886 (gamma 2.4) Rec.709 display: 100 cd/m², D65.
    pub fn rec709_100() -> Self {
        Self::new(100.0, REC709, REC709, Eotf::Bt1886)
    }

    /// SDR for a Display P3 screen: 100 cd/m², P3 primaries, D65, piecewise sRGB curve.
    pub fn display_p3_100() -> Self {
        Self::new(100.0, P3_D65, P3_D65, Eotf::Srgb)
    }

    /// The display's peak luminance in cd/m².
    pub fn peak_luminance(&self) -> f32 {
        self.p.peak_luminance
    }

    /// Linear ACES2065-1 (AP0) to display code values in `[0, 1]`.
    pub fn forward(&self, aces: [f32; 3]) -> [f32; 3] {
        if !aces.iter().all(|c| c.is_finite()) {
            return [0.0; 3];
        }
        let peak = self.p.peak_luminance / REF_LUMINANCE;
        let mut rgb = self.p.forward(aces).map(|c| c.clamp(0.0, peak));
        if let Some(s) = self.white_scale {
            rgb = rgb.map(|c| c * s);
        }
        vm(rgb, &self.limit_to_display).map(|c| self.eotf.encode(c))
    }

    /// Display code values back to linear ACES2065-1: the inverse of [`Self::forward`] for colours
    /// it can reach.
    pub fn inverse(&self, cv: [f32; 3]) -> [f32; 3] {
        let mut rgb = vm(cv.map(|c| self.eotf.decode(c)), &self.display_to_limit);
        if let Some(s) = self.white_scale {
            rgb = rgb.map(|c| (c / s).clamp(0.0, 1.0));
        }
        self.p.inverse(rgb)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The tonescale reaches the luminances the ACES documentation tabulates for 18% grey and
    /// diffuse white (docs.acescentral.com, Output Transforms › Tone Mapping › Values).
    #[test]
    fn the_tonescale_matches_the_documented_values() {
        for (peak, grey, white, two) in [(100.0, 10.000, 45.757, 63.988), (1000.0, 14.512, 106.564, 205.783), (4000.0, 16.824, 133.883, 284.433)] {
            let ts = TsParams::new(peak);
            for (x, want) in [(0.18, grey), (1.0, white), (2.0, two)] {
                let got = ts.forward(x);
                assert!((got - want).abs() < 0.02, "peak {peak}: tonescale({x}) = {got}, documented {want}");
            }
        }
    }

    /// Display code values survive a trip back to scene values and forward again, for colours
    /// across the gamut: the forward and inverse paths agree, which mistakes in either break.
    #[test]
    fn display_values_round_trip_through_the_inverse() {
        for t in [OutputTransform::srgb_100(), OutputTransform::display_p3_100()] {
            for r in [0.05f32, 0.3, 0.6, 0.9] {
                for g in [0.05f32, 0.3, 0.6, 0.9] {
                    for b in [0.05f32, 0.3, 0.6, 0.9] {
                        let cv = [r, g, b];
                        let back = t.forward(t.inverse(cv));
                        let err = (0..3).map(|i| (back[i] - cv[i]).abs()).fold(0.0, f32::max);
                        assert!(err < 2e-3, "{cv:?} came back as {back:?}");
                    }
                }
            }
        }
    }

    #[test]
    fn neutrals_stay_neutral_and_highlights_roll_off() {
        let t = OutputTransform::srgb_100();
        let mut last = -1.0;
        for x in [0.0f32, 0.01, 0.18, 1.0, 4.0, 16.0, 64.0, 1000.0] {
            let cv = t.forward([x; 3]);
            assert!((cv[0] - cv[1]).abs() < 1e-3 && (cv[1] - cv[2]).abs() < 1e-3, "grey {x} shows {cv:?}");
            assert!(cv[0] >= last && cv[0] <= 1.0, "grey {x} shows {cv:?} after {last}");
            last = cv[0];
        }
        // 18% grey sits near 10 cd/m² on a 100 cd/m² display, far below white.
        let grey = Eotf::Srgb.decode(t.forward([0.18; 3])[0]);
        assert!(grey > 0.08 && grey < 0.12, "18% grey shows {grey}");
        // A colour far outside the display gamut still lands inside it.
        let cv = t.forward([4.0, 0.0, 0.0]);
        assert!(cv.iter().all(|c| (0.0..=1.0).contains(c)), "{cv:?}");
    }
}

#[cfg(test)]
mod reference {
    /// ACEScg colours through the sRGB 100-nit transform agree with OpenColorIO 2.4's built-in
    /// config (`ocio://default`, display "sRGB - Display", view "ACES 2.0 - SDR 100 nits
    /// (Rec.709)"), as OpenImageIO 3.2.2's `ImageBufAlgo.ociodisplay` printed them to four
    /// decimals: an independent implementation of the same transform, run as a separate program.
    #[test]
    fn matches_an_independent_implementation() {
        let t = super::OutputTransform::srgb_100();
        let m = super::ap1_to_ap0_matrix();
        let cases: [([f32; 3], [f32; 3]); 6] = [
            ([0.18, 0.18, 0.18], [0.3492, 0.3492, 0.3492]),
            ([1.0, 1.0, 1.0], [0.7067, 0.7067, 0.7067]),
            ([2.0, 2.0, 2.0], [0.8209, 0.8209, 0.8209]),
            ([4.0, 0.5, 0.2], [1.0, 0.5727, 0.51]),
            ([0.05, 0.3, 0.02], [0.0113, 0.4513, 0.1577]),
            ([0.4, 0.1, 0.8], [0.6053, 0.1713, 0.752]),
        ];
        for (acescg, want) in cases {
            let got = t.forward(super::apply_matrix(acescg, &m));
            let err = (0..3).map(|i| (got[i] - want[i]).abs()).fold(0.0, f32::max);
            assert!(err < 2e-4, "{acescg:?}: {got:?}, OpenColorIO {want:?}");
        }
    }
}
